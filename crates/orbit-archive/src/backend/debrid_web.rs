//! TorBox web-download metadata and verified file handoff.
use std::{
    collections::VecDeque,
    ffi::{CStr, CString, c_int, c_uint, c_void},
    ptr,
    sync::{Arc, Condvar, Mutex, OnceLock, PoisonError},
};

use libc::time_t;

use super::{
    debrid_account::{
        KEY_CAP, cache_backoff, debrid_cache_revision_locked, now, orbit_debrid_cache_retry_locked,
        orbit_debrid_copy_key_locked,
    },
    debrid_resolve::{Outcome, PAGE_SIZE, detail_for_metadata, item_failed, list_for_metadata},
    debrid_transport::{Api, halted, hash, size_allowed},
    http_response::Request,
    json::{self, Json},
    private_state::{Document, Secret},
    provider_network::debrid_transfer_url_allowed,
    queue_storage::job_assign_remote_file_locked,
    release::{Release, set, text},
    remote_file::set_file_format,
    remote_routes::remote_mirror_file,
    remote_saved::{filename_matches, provider_torbox_url},
    state_lock::OrbitLock,
    transfer_curl::Easy,
};

const CACHE_TTL: time_t = 60;
const SAFE_INTEGER: i64 = 9_007_199_254_740_991;

const FILE_MISMATCH: &CStr = /* i18n */
    c"TorBox's file does not match the selected single-file download. Nothing was transferred.";
const SAVE_FAILED: &CStr = /* i18n */ c"Could not save the TorBox file identity.";
const BAD_ADDRESS: &CStr = /* i18n */ c"TorBox returned an unsupported download address.";
const SMALL_FILE: &CStr = /* i18n */ c"TorBox reported a file under 0.5 GB.";

unsafe extern "C" {
    fn orbit_debrid_web_job_file(job: *const c_void) -> i64;
    fn orbit_debrid_web_set_job_file_locked(job: *mut c_void, file_id: i64);
    fn state_save_locked() -> c_int;
}

#[derive(Clone, Copy)]
pub(super) struct Node<'a>(pub(super) &'a Json);

impl<'a> Node<'a> {
    pub(super) fn document(document: &'a Request) -> Option<Self> {
        unsafe { document.0.as_ref() }.map(Self)
    }

    pub(super) fn member(self, key: &CStr) -> Option<Self> {
        unsafe { json::cJSON_GetObjectItemCaseSensitive(self.0, key.as_ptr()).as_ref() }.map(Self)
    }

    pub(super) fn string(self, key: &CStr) -> &'a CStr {
        unsafe { json::text(self.0, key) }
    }

    pub(super) fn number(self, key: &CStr) -> Option<i64> {
        json::integer(self.member(key)?.0, 0, SAFE_INTEGER)
    }

    pub(super) fn is_array(self) -> bool {
        unsafe { json::cJSON_IsArray(self.0) != 0 }
    }

    pub(super) fn len(self) -> usize {
        unsafe { json::cJSON_GetArraySize(self.0) as usize }
    }

    pub(super) fn truth(self, key: &CStr) -> bool {
        self.member(key)
            .is_some_and(|node| unsafe { json::cJSON_IsTrue(node.0) != 0 })
    }

    fn single_file(self) -> Option<WebFile<&'a CStr>> {
        let files = self.member(c"files")?;
        if !files.is_array() || files.len() != 1 {
            return None;
        }
        let file = Self(unsafe { files.0.child.as_ref() }?);
        if file.truth(c"infected") || file.truth(c"zipped") {
            return None;
        }
        let name = file.string(c"short_name");
        let name = if name.is_empty() {
            file.string(c"name")
        } else {
            name
        };
        file.web_file(name)
    }

    fn web_file(self, name: &'a CStr) -> Option<WebFile<&'a CStr>> {
        let size = self.number(c"size")?;
        (size > 0).then(|| WebFile {
            name,
            size,
            id: self.number(c"id"),
        })
    }

    pub(super) fn ready(self) -> bool {
        self.truth(c"download_present") && self.truth(c"download_finished")
    }
}

struct WebFile<Name> {
    name: Name,
    size: i64,
    id: Option<i64>,
}

impl<Name: AsRef<CStr>> WebFile<Name> {
    fn metadata_size(&self, release: &Release) -> Option<i64> {
        let name = self.name.as_ref();
        if (release.size > 0 && release.size != self.size)
            || (release.filename[0] != 0 && !filename_matches(release, name.to_bytes()))
        {
            return None;
        }
        let mut candidate = *release;
        set_file_format(&mut candidate, name, true, None, true).ok()?;
        Some(self.size)
    }
}

enum SummaryFile {
    Detail(i64),
    File(WebFile<CString>),
}

struct Summary {
    url: CString,
    file: SummaryFile,
}

impl Summary {
    fn parse(node: Node<'_>) -> Option<Self> {
        if !node.ready() || item_failed(node) {
            return None;
        }
        let file = if node.member(c"files").is_none_or(|files| files.len() == 0) {
            SummaryFile::Detail(node.number(c"id")?)
        } else {
            let file = node.single_file()?;
            SummaryFile::File(WebFile {
                name: file.name.to_owned(),
                size: file.size,
                id: file.id,
            })
        };
        Some(Self {
            url: node.string(c"original_url").to_owned(),
            file,
        })
    }
}

struct Page {
    rows: Vec<Summary>,
    count: usize,
}

impl Page {
    fn read(document: &Request) -> Option<Self> {
        let list = Node::document(document)?;
        Some(Self {
            rows: unsafe { json::children(list.0) }
                .filter_map(|entry| Summary::parse(Node(unsafe { &*entry })))
                .collect(),
            count: list.len(),
        })
    }
}

// Charge the owned strings as well as spare row capacity. Pages larger
// than the cache can still be read and handed to concurrent waiters.
const PAGE_BYTES: usize = 1024 * 1024;
const PAGE_LIMIT: usize = 16;

impl Page {
    fn retained(&self) -> usize {
        let mut bytes = size_of::<Self>() + self.rows.capacity() * size_of::<Summary>();
        for row in &self.rows {
            bytes += row.url.as_bytes_with_nul().len();
            if let SummaryFile::File(file) = &row.file {
                bytes += file.name.as_bytes_with_nul().len();
            }
        }
        bytes
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct PageKey {
    revision: c_uint,
    offset: usize,
}

struct CachedPage {
    key: PageKey,
    expires: time_t,
    bytes: usize,
    page: Arc<Page>,
}

type PageResult = (Option<Arc<Page>>, time_t);

struct Reading {
    // Detail reads share the request limit, never a page or a result.
    key: Option<PageKey>,
    result: OnceLock<PageResult>,
}

struct Pages {
    ready: VecDeque<CachedPage>,
    reading: Option<Arc<Reading>>,
}

struct PageCache {
    pages: Mutex<Pages>,
    changed: Condvar,
}

impl PageCache {
    const fn new() -> Self {
        Self {
            pages: Mutex::new(Pages {
                ready: VecDeque::new(),
                reading: None,
            }),
            changed: Condvar::new(),
        }
    }

    // None elects this caller to read. Only page misses and details wait,
    // so a first-page hit can proceed during a slow account scan.
    fn begin(&self, key: Option<PageKey>) -> Option<PageResult> {
        let mut pages = self.pages.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(key) = key
                && let Some(hit) = pages
                    .ready
                    .iter()
                    .find(|p| p.key == key && p.expires > now())
            {
                return Some((Some(Arc::clone(&hit.page)), 0));
            }
            let Some(active) = pages.reading.clone() else {
                pages.reading = Some(Arc::new(Reading {
                    key,
                    result: OnceLock::new(),
                }));
                return None;
            };
            while active.result.get().is_none() {
                pages = self
                    .changed
                    .wait(pages)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            if key.is_some() && active.key == key {
                return active.result.get().cloned();
            }
        }
    }

    fn finish(&self, page: Option<Arc<Page>>, retry: time_t) {
        let mut pages = self.pages.lock().unwrap_or_else(PoisonError::into_inner);
        let active = pages.reading.take().expect("account reader");
        if let (Some(key), Some(page)) = (active.key, &page) {
            let now = now();
            let bytes = page.retained();
            pages
                .ready
                .retain(|p| p.key.revision == key.revision && p.expires > now);
            if bytes <= PAGE_BYTES {
                let mut total = bytes + pages.ready.iter().map(|entry| entry.bytes).sum::<usize>();
                while pages.ready.len() >= PAGE_LIMIT || total > PAGE_BYTES {
                    total -= pages.ready.pop_front().expect("cached page").bytes;
                }
                pages.ready.push_back(CachedPage {
                    key,
                    expires: now.saturating_add(CACHE_TTL),
                    bytes,
                    page: Arc::clone(page),
                });
            }
        }
        let _ = active.result.set((page, retry));
        self.changed.notify_all();
    }
}

static CACHE: PageCache = PageCache::new();

pub(super) fn clear_cache() {
    CACHE
        .pages
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .ready
        .clear();
}

struct Lookup<'a> {
    curl: &'a Easy,
    key: &'a CStr,
    retry: time_t,
}

impl Lookup<'_> {
    fn cached(&mut self, release: &Release, hash: &CStr) -> Option<i64> {
        let mut error = [0; 256];
        let reply = Api {
            curl: self.curl.ptr(),
            key: self.key,
            job: ptr::null_mut(),
            retry: &mut self.retry,
            error: error.as_mut_ptr(),
            cap: error.len(),
        }
        .cached(hash)
        .ok()?;
        let entry = Node::document(&reply)?.member(c"data")?.member(hash)?;
        if unsafe { json::cJSON_IsObject(entry.0) } == 0
            || !entry
                .string(c"hash")
                .to_bytes()
                .eq_ignore_ascii_case(hash.to_bytes())
            || entry
                .member(c"cached")
                .is_some_and(|cached| unsafe { json::cJSON_IsFalse(cached.0) != 0 })
        {
            return None;
        }
        let file = if entry.member(c"files").is_some() {
            entry.single_file()?
        } else {
            entry.web_file(entry.string(c"name"))?
        };
        file.metadata_size(release)
    }

    fn page(&mut self, offset: usize) -> Option<Page> {
        let reply = list_for_metadata(self.curl, self.key, offset, &mut self.retry)?;
        Page::read(&reply)
    }

    fn detail(&mut self, release: &Release, url: &CStr, id: i64) -> Option<i64> {
        let reply = detail_for_metadata(self.curl, self.key, id, &mut self.retry)?;
        let item = Node::document(&reply)?;
        if item.number(c"id") == Some(id)
            && item.string(c"original_url") == url
            && item.ready()
            && !item_failed(item)
        {
            item.single_file()?.metadata_size(release)
        } else {
            None
        }
    }

    fn allowed(&mut self, release: &Release, revision: c_uint) -> bool {
        if halted(ptr::null_mut()) {
            return false;
        }
        let _lock = OrbitLock::acquire();
        if revision != debrid_cache_revision_locked(release) {
            return false;
        }
        self.retry = self.retry.max(cache_backoff());
        if self.retry <= now() {
            self.retry = 0;
            true
        } else {
            false
        }
    }

    fn finish_read(
        &mut self,
        release: &Release,
        revision: c_uint,
        page: Option<Arc<Page>>,
    ) -> bool {
        // Publish backoff and check the revision before waking the next reader.
        let _lock = OrbitLock::acquire();
        let current = revision == debrid_cache_revision_locked(release);
        if current {
            orbit_debrid_cache_retry_locked(self.retry);
            CACHE.finish(page, self.retry);
        } else {
            CACHE.finish(None, 0);
        }
        current
    }

    fn account_page(&mut self, release: &Release, key: PageKey) -> Option<Arc<Page>> {
        if let Some((page, retry)) = CACHE.begin(Some(key)) {
            self.retry = retry;
            return page;
        }
        let page = if self.allowed(release, key.revision) {
            self.page(key.offset).map(Arc::new)
        } else {
            None
        };
        if self.finish_read(release, key.revision, page.clone()) {
            page
        } else {
            None
        }
    }

    fn account_size(&mut self, release: &Release, url: &CStr, revision: c_uint) -> Option<i64> {
        let mut offset = 0;
        while self.allowed(release, revision) {
            let page = self.account_page(release, PageKey { revision, offset })?;
            for row in page.rows.iter().filter(|row| row.url == url) {
                let size = match &row.file {
                    SummaryFile::Detail(id) => {
                        let _ = CACHE.begin(None);
                        let size = if self.allowed(release, revision) {
                            self.detail(release, url, *id)
                        } else {
                            None
                        };
                        if !self.finish_read(release, revision, None) {
                            return None;
                        }
                        size
                    }
                    SummaryFile::File(file) => file.metadata_size(release),
                };
                if size.is_some() || self.retry != 0 {
                    return size;
                }
            }
            if self.retry != 0 || page.count < PAGE_SIZE {
                return None;
            }
            offset = offset.checked_add(page.count)?;
        }
        None
    }
}

pub(super) fn metadata(
    release: &Release,
    revision: c_uint,
    check_account: bool,
) -> (Option<i64>, time_t) {
    let mut canonical = [0; 2048];
    let url = unsafe { CStr::from_ptr(provider_torbox_url(release, canonical.as_mut_ptr())) };
    let Some(hash) = hash(url) else {
        return (None, 0);
    };
    let mut key = Secret::<KEY_CAP>::EMPTY;
    {
        let _lock = OrbitLock::acquire();
        if revision == 0 || revision != debrid_cache_revision_locked(release) {
            return (None, 0);
        }
        let backoff = cache_backoff();
        if now() < backoff {
            return (None, backoff);
        }
        if !unsafe { orbit_debrid_copy_key_locked(key.0.as_mut_ptr().cast()) } {
            return (None, 0);
        }
    }
    let Some(curl) = Easy::unconfigured() else {
        return (None, 0);
    };
    let mut lookup = Lookup {
        curl: &curl,
        key: key.text(),
        retry: 0,
    };
    let size = lookup.cached(release, text(&hash)).or_else(|| {
        if check_account && lookup.retry <= now() {
            lookup.account_size(release, url, revision)
        } else {
            None
        }
    });
    let _lock = OrbitLock::acquire();
    if debrid_cache_revision_locked(release) != revision {
        return (None, 0);
    }
    orbit_debrid_cache_retry_locked(lookup.retry);
    (size, lookup.retry)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn debrid_web_metadata(
    release: *const Release,
    revision: c_uint,
    check_account: bool,
    output_size: *mut i64,
    retry_at: *mut time_t,
) -> bool {
    let (size, retry) = metadata(unsafe { &*release }, revision, check_account);
    unsafe { output_size.write(size.unwrap_or(0)) };
    if !retry_at.is_null() {
        unsafe { retry_at.write(retry) };
    }
    size.is_some()
}

fn selected_file(
    release: &Release,
    mirror: Option<&Release>,
    file: &WebFile<&CStr>,
    previous: i64,
) -> Option<(Release, i64, bool)> {
    let id = file.id?;
    if previous >= 0 && previous != id {
        return None;
    }
    let needs_metadata = (text(&release.source) == c"remote"
        && (release.filename[0] == 0 || release.size == 0))
        || (text(&release.source) == c"link" && release.browser_url[0] != 0 && release.size == 0);
    let mut selected = *release;
    let mut name = file.name;
    if let Some(mirror) = mirror {
        let mut candidate = *mirror;
        candidate.size = file.size;
        if set_file_format(&mut candidate, name, true, None, true).is_err()
            || !unsafe { remote_mirror_file(release, &candidate) }
        {
            return None;
        }
        if release.filename[0] != 0 {
            name = text(&release.filename);
        }
    } else if (release.size != 0 && release.size != file.size)
        || (release.filename[0] != 0 && !filename_matches(release, name.to_bytes()))
    {
        return None;
    }
    if needs_metadata && text(&release.source) == c"remote" {
        set_file_format(&mut selected, name, true, None, true).ok()?;
    }
    selected.size = file.size;
    Some((selected, id, needs_metadata))
}

pub(super) struct Handoff {
    pub(super) item: *const Json,
    pub(super) route: *const Release,
    pub(super) resolved: *mut Release,
    pub(super) job_id: i64,
}

impl Handoff {
    fn deliver(&self, api: &mut Api<'_>, file_id: i64, resolved: &mut Release) -> Outcome {
        let reply = match api.cdn(self.job_id, file_id) {
            Ok(reply) => reply,
            Err(outcome) => return outcome,
        };
        let doc = Document::new(reply, &[c"data"]);
        let address = doc.input.text(c"data");
        if address.count_bytes() >= resolved.url.len()
            || !unsafe { debrid_transfer_url_allowed(address.as_ptr()) }
        {
            return api.failed(BAD_ADDRESS);
        }
        set(&mut resolved.url, address.to_bytes());
        Outcome::Ready
    }

    pub(super) fn execute(&self, api: &mut Api<'_>) -> Outcome {
        let resolved = unsafe { &mut *self.resolved };
        let previous = unsafe { orbit_debrid_web_job_file(api.job) };
        let file = Node(unsafe { &*self.item }).single_file();
        if !size_allowed(
            file.as_ref()
                .filter(|file| file.id.is_some())
                .map_or(0, |file| file.size),
        ) {
            return api.failed(SMALL_FILE);
        }
        let mirror = unsafe { self.route.as_ref() };
        let Some((selected, file_id, needs_metadata)) =
            file.and_then(|file| selected_file(resolved, mirror, &file, previous))
        else {
            return api.failed(FILE_MISMATCH);
        };
        let metadata = if needs_metadata {
            &raw const selected
        } else {
            ptr::null()
        };
        let saved = {
            let _lock = OrbitLock::acquire();
            let previous = unsafe { orbit_debrid_web_job_file(api.job) };
            unsafe {
                orbit_debrid_web_set_job_file_locked(api.job, file_id);
                let saved = if metadata.is_null() {
                    state_save_locked() == 0
                } else {
                    job_assign_remote_file_locked(api.job, metadata, api.error, api.cap)
                };
                if !saved {
                    orbit_debrid_web_set_job_file_locked(api.job, previous);
                }
                saved
            }
        };
        if !saved {
            if api.cap != 0 && unsafe { *api.error } == 0 {
                return api.failed(SAVE_FAILED);
            }
            return Outcome::Failed;
        }
        *resolved = selected;
        self.deliver(api, file_id, resolved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_file_must_match_the_selected_name_size_and_format() {
        let mut release = Release::empty();
        set(&mut release.filename, b"Game.pkg");
        release.size = 800_000_000;
        let file = |name, size| WebFile {
            name,
            size,
            id: Some(42),
        };
        assert_eq!(
            file(c"Game.pkg", release.size).metadata_size(&release),
            Some(release.size)
        );
        assert_eq!(
            file(c"Other.pkg", release.size).metadata_size(&release),
            None
        );
        assert_eq!(
            file(c"Game.pkg", release.size + 1).metadata_size(&release),
            None
        );
        release.filename[0] = 0;
        assert_eq!(
            file(c"Game.rar.001", release.size).metadata_size(&release),
            None
        );

        // A later page may load while an earlier hit is served. A failed
        // read releases its slot and a different account never sees the page.
        let cache = PageCache::new();
        let first = PageKey {
            revision: 1,
            offset: 0,
        };
        let second = PageKey {
            offset: PAGE_SIZE,
            ..first
        };
        let page = Arc::new(Page {
            rows: vec![Summary {
                url: c"https://example.org/Game.pkg".to_owned(),
                file: SummaryFile::Detail(42),
            }],
            count: PAGE_SIZE,
        });
        assert!(cache.begin(Some(first)).is_none());
        cache.finish(Some(page.clone()), 0);
        assert!(cache.begin(Some(second)).is_none());
        let hit = cache.begin(Some(first)).unwrap().0.unwrap();
        assert!(Arc::ptr_eq(&page, &hit));
        assert_eq!(hit.count, PAGE_SIZE);
        cache.finish(None, 0);
        assert!(cache.begin(Some(second)).is_none());
        cache.finish(Some(page.clone()), 0);
        assert!(cache.begin(Some(second)).is_some());
        assert!(
            cache
                .begin(Some(PageKey {
                    revision: 2,
                    ..first
                }))
                .is_none()
        );
        cache.finish(None, 0);
    }
}
