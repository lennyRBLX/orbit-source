use std::ffi::{CStr, CString, c_char, c_int, c_ulong, c_void};
use std::io::{self, Write};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use flate2::{Compression, write::GzEncoder};

use super::{
    catalog::release_json,
    catalog_index::{catalog_archive_game_locked, catalog_archive_rows_locked},
    json::{self, Json},
    release::{Release, text},
    remote_metadata::remote_link_listed_locked,
    remote_saved::{remote_link_host, remote_metadata_option},
    state_lock::OrbitLock,
};

#[repr(C)]
struct ViewState {
    curated: *const Json,
    addons: *const Json,
    releases: *const Release,
    remote: *const Release,
    release_count: usize,
    remote_count: usize,
    firmware: u32,
}

unsafe extern "C" {
    fn orbit_catalog_view_state_locked() -> ViewState;
    fn orbit_catalog_view_firmware_locked() -> u32;
    fn source_enabled_locked(release: *const c_void) -> bool;
    fn remote_mirror_group_locked(release: *const c_void) -> *const c_char;
    fn remote_link_missing_locked(release: *const c_void) -> bool;
    fn remote_link_archive_requires_login_locked(release: *const Release) -> bool;
    fn provider_browser_supported(release: *const c_void) -> bool;
    fn provider_url_supported(release: *const c_void) -> bool;
    fn pspkg_display_version(
        value: *const c_char,
        filename: *const c_char,
        out: *mut c_char,
        capacity: usize,
    );
    fn firmware_describe(entry: *mut Json, raw: u32);
    fn catalog_archive_add_text_logo(entry: *mut Json, metadata: *const Json) -> bool;
    fn remote_patch_artwork_term(release: *const Release) -> *const c_char;
}

static GENERATION: AtomicUsize = AtomicUsize::new(0);
static VIEWS: [AtomicUsize; 2] = [AtomicUsize::new(0), AtomicUsize::new(0)];
static REPLACEMENTS: AtomicUsize = AtomicUsize::new(0);
static CACHE: Mutex<[Option<View>; 2]> = Mutex::new([None, None]);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Key {
    generation: usize,
    catalog: usize,
    firmware: u32,
}

impl Key {
    fn capture() -> [Self; 2] {
        let catalog = REPLACEMENTS.load(Ordering::Relaxed);
        let firmware = unsafe { orbit_catalog_view_firmware_locked() };
        VIEWS.each_ref().map(|view| Self {
            generation: view.load(Ordering::Relaxed),
            catalog,
            firmware,
        })
    }

    fn revision(self, slot: usize) -> Option<CString> {
        let instance = super::service::instance_id()?;
        let Self { generation, catalog, firmware } = self;
        CString::new(format!("{instance}.{catalog}.{firmware}.{slot}.{generation}"))
            .ok()
    }
}

pub(super) fn revisions_locked() -> Option<[CString; 2]> {
    let [games, addons] = Key::capture();
    Some([games.revision(0)?, addons.revision(1)?])
}

struct View {
    key: Key,
    plain: Arc<Body>,
    gzip: Option<Arc<Body>>,
}

struct Printed {
    pointer: NonNull<c_char>,
    length: usize,
    release: unsafe extern "C" fn(*mut c_void),
}

// The JSON library allocates this string. The contents stay immutable until
// the final reference releases them through the allocator that created them.
unsafe impl Send for Printed {}
unsafe impl Sync for Printed {}

impl Printed {
    fn new(json: *const Json) -> Option<Self> {
        let pointer = NonNull::new(unsafe { json::cJSON_PrintUnformatted(json) })?;
        let length = unsafe { CStr::from_ptr(pointer.as_ptr()) }.to_bytes().len();
        Some(Self {
            pointer,
            length,
            release: json::cJSON_free,
        })
    }

    fn bytes(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.pointer.as_ptr().cast::<u8>(), self.length) }
    }
}
impl Drop for Printed {
    fn drop(&mut self) {
        unsafe { (self.release)(self.pointer.as_ptr().cast()) };
    }
}

enum Body {
    Bytes(Vec<u8>),
    Printed(Printed),
}

impl Body {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Bytes(bytes) => bytes,
            Self::Printed(json) => json.bytes(),
        }
    }
}

struct Snapshot {
    archive: Vec<u8>,
    extras: NonNull<Json>,
}
impl Drop for Snapshot {
    fn drop(&mut self) {
        unsafe { json::cJSON_Delete(self.extras.as_ptr()) };
    }
}

impl Snapshot {
    fn capture(addons: bool) -> Option<Self> {
        // orbit.mutex pins these rows while the response takes its own copy.
        let mut length = 0;
        let published = unsafe { catalog_archive_rows_locked(addons, &mut length) };
        let mut archive = Vec::new();
        if length != 0 {
            archive.try_reserve_exact(length + 2).ok()?;
            archive.push(b'[');
            archive.extend_from_slice(unsafe {
                std::slice::from_raw_parts(published.cast::<u8>(), length)
            });
        }
        let extras = NonNull::new(snapshot_locked(addons))?;
        Some(Self { archive, extras })
    }

    fn render(mut self) -> Option<Body> {
        if self.archive.is_empty() {
            return Printed::new(self.extras.as_ptr()).map(Body::Printed);
        }
        if unsafe { json::cJSON_GetArraySize(self.extras.as_ptr()) } == 0 {
            self.archive.push(b']');
        } else {
            let other = Printed::new(self.extras.as_ptr())?;
            let entries = other.bytes().strip_prefix(b"[")?;
            self.archive.try_reserve(entries.len() + 1).ok()?;
            self.archive.push(b',');
            self.archive.extend_from_slice(entries);
        }
        Some(Body::Bytes(std::mem::take(&mut self.archive)))
    }
}

#[derive(Default)]
struct CompressionBytes(Vec<u8>);
impl Write for CompressionBytes {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.try_reserve(bytes.len()).map_err(io::Error::other)?;
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn compress(body: &Body) -> io::Result<Body> {
    let mut encoder = GzEncoder::new(CompressionBytes::default(), Compression::new(6));
    encoder.write_all(body.bytes())?;
    Ok(Body::Bytes(encoder.finish()?.0))
}

fn cache() -> MutexGuard<'static, [Option<View>; 2]> {
    CACHE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn detach_obsolete(views: &mut [Option<View>; 2], current: [Key; 2]) -> [Option<View>; 2] {
    std::array::from_fn(|slot| views[slot].take_if(|view| view.key != current[slot]))
}

fn response_body(addons: bool, gzip: &mut bool) -> Option<(Arc<Body>, Key)> {
    let slot = usize::from(addons);
    let (key, plain, snapshot) = loop {
        let orbit = OrbitLock::acquire();
        let current = Key::capture();
        let key = current[slot];
        let mut views = cache();
        let retired = detach_obsolete(&mut views, current);
        if retired.iter().any(Option::is_some) {
            // Release both locks before freeing the old bodies, then recheck
            // firmware, generation and both slots before allocating a snapshot.
            drop(views);
            drop(orbit);
            drop(retired);
            continue;
        }
        let cached = views[slot]
            .as_ref()
            .map(|view| (Arc::clone(&view.plain), view.gzip.clone()));
        drop(views);
        if let Some((plain, compressed)) = cached {
            if !*gzip {
                return Some((plain, key));
            }
            if let Some(compressed) = compressed {
                return Some((compressed, key));
            }
            break (key, Some(plain), None);
        }
        break (key, None, Some(Snapshot::capture(addons)?));
    };

    // JSON printing and compression must not hold the native state mutex.
    let plain = if let Some(plain) = plain {
        plain
    } else {
        let plain = Arc::new(snapshot?.render()?);
        let _orbit = OrbitLock::acquire();
        if Key::capture()[slot] == key {
            cache()[slot].get_or_insert_with(|| View {
                key,
                plain: Arc::clone(&plain),
                gzip: None,
            });
        }
        plain
    };
    if !*gzip {
        return Some((plain, key));
    }
    let Ok(packed) = compress(&plain) else {
        *gzip = false;
        return Some((plain, key));
    };
    let packed = Arc::new(packed);
    let _orbit = OrbitLock::acquire();
    let mut views = cache();
    if let Some(view) = &mut views[slot]
        && view.key == key
        && Key::capture()[slot] == key
        && Arc::ptr_eq(&view.plain, &plain)
        && view.gzip.is_none()
    {
        view.gzip = Some(Arc::clone(&packed));
    }
    Some((packed, key))
}

pub(super) fn generation() -> usize {
    GENERATION.load(Ordering::Relaxed)
}

// Remote mirror groups only appear in append_remote, which is games-only.
// An unknown provider, a shared setting, or a replacement invalidates both.
pub(super) fn provider_changed_locked(id: Option<&CStr>, provider: bool, mirrors: bool) {
    let affected = if provider {
        id.and_then(|id| unsafe { release_find(id.as_ptr()).as_ref() })
            .map(|release| release.addon_id[0] != 0 && text(&release.source) != c"remote")
    } else {
        Some(false)
    };
    invalidate_views(affected != Some(true) || mirrors, affected != Some(false));
}

fn invalidate_views(games: bool, addons: bool) {
    GENERATION.fetch_add(1, Ordering::Relaxed);
    for (view, dirty) in VIEWS.iter().zip([games, addons]) {
        if dirty {
            view.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn catalog_view_invalidate_locked() {
    invalidate_views(true, true);
}

#[unsafe(no_mangle)]
extern "C" fn catalog_replaced_locked() {
    REPLACEMENTS.fetch_add(1, Ordering::Relaxed);
    catalog_view_invalidate_locked();
}

#[unsafe(no_mangle)]
extern "C" fn catalog_generation_locked() -> c_ulong {
    REPLACEMENTS.load(Ordering::Relaxed) as c_ulong
}

#[unsafe(no_mangle)]
unsafe extern "C" fn catalog_view_get(addons: bool, gzip: *mut bool) -> *const Body {
    response_body(addons, unsafe { &mut *gzip }).map_or(ptr::null(), |(body, _)| Arc::into_raw(body))
}

// Use the key captured under the same lock as the snapshot, including when
// a later publication wins the cache race during printing or compression.
pub(super) fn http_body(addons: bool, gzip: &mut bool) -> Option<(*mut c_void, Option<CString>)> {
    let (body, key) = response_body(addons, gzip)?;
    let revision = key.revision(usize::from(addons));
    Some((Arc::into_raw(body).cast_mut().cast(), revision))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn catalog_body_data(body: *const Body) -> *const u8 {
    unsafe { &*body }.bytes().as_ptr()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn catalog_body_size(body: *const Body) -> usize {
    unsafe { &*body }.bytes().len()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn catalog_body_release(raw: *mut c_void) {
    if !raw.is_null() {
        drop(unsafe { Arc::from_raw(raw.cast::<Body>()) });
    }
}

#[unsafe(no_mangle)]
extern "C" fn catalog_view_clear() {
    let retired = std::mem::take(&mut *cache());
    drop(retired);
}

fn object_member(object: *const Json, key: &CStr) -> *const Json {
    unsafe { json::cJSON_GetObjectItemCaseSensitive(object, key.as_ptr()) }
}

fn drop_member(object: *mut Json, key: &CStr) {
    unsafe { json::cJSON_DeleteItemFromObjectCaseSensitive(object, key.as_ptr()) };
}

fn add_text(object: *mut Json, key: &CStr, value: &CStr) -> bool {
    !unsafe { json::cJSON_AddStringToObject(object, key.as_ptr(), value.as_ptr()) }.is_null()
}

fn add_flag(object: *mut Json, key: &CStr, value: bool) -> bool {
    !unsafe { json::cJSON_AddBoolToObject(object, key.as_ptr(), c_int::from(value)) }.is_null()
}

fn add_true(object: *mut Json, key: &CStr) -> bool {
    !unsafe { json::cJSON_AddTrueToObject(object, key.as_ptr()) }.is_null()
}

/// Adds an owned row, releasing it if the array cannot accept it.
fn push(array: *mut Json, item: *mut Json) -> bool {
    if item.is_null() || unsafe { json::cJSON_AddItemToArray(array, item) } == 0 {
        unsafe { json::cJSON_Delete(item) };
        false
    } else {
        true
    }
}

fn missing(release: &Release) -> bool {
    unsafe { remote_link_missing_locked(ptr::from_ref(release).cast()) }
}

fn listed(release: &Release) -> bool {
    unsafe { remote_link_listed_locked(release) }
}

fn limited(release: &Release) -> bool {
    unsafe { remote_link_archive_requires_login_locked(release) }
}

fn host(release: &Release, output: &mut [c_char]) -> bool {
    unsafe { remote_link_host(release, output.as_mut_ptr(), output.len()) }
}

fn describe_mirrors(entry: *mut Json, release: &Release, group: &[&Release]) -> bool {
    let mut name = [0; 254];
    let restricted = limited(release);
    if restricted
        && group.len() < 2
        && unsafe { json::cJSON_AddArrayToObject(entry, c"torboxHosts".as_ptr()) }.is_null()
    {
        return false;
    }
    if !restricted
        && listed(release)
        && host(release, &mut name)
        && !add_text(entry, c"torboxHost", text(&name))
    {
        return false;
    }
    let mut metadata = unsafe { remote_metadata_option(release) };
    let mut available = usize::from(!missing(release));
    if group.len() > 1 {
        let hosts = unsafe { json::cJSON_AddArrayToObject(entry, c"torboxHosts".as_ptr()) };
        if hosts.is_null() {
            return false;
        }
        available = 0;
        for &mirror in group {
            metadata |= unsafe { remote_metadata_option(mirror) };
            if !listed(mirror) {
                continue;
            }
            available += usize::from(!missing(mirror));
            if limited(mirror) || !host(mirror, &mut name) {
                continue;
            }
            let value = text(&name);
            let duplicate = unsafe { json::children(hosts) }.any(|item| {
                let entry = unsafe { json::cJSON_GetStringValue(item) };
                !entry.is_null() && (unsafe { CStr::from_ptr(entry) }) == value
            });
            if !duplicate && !push(hosts, unsafe { json::cJSON_CreateString(value.as_ptr()) }) {
                return false;
            }
        }
    }
    (available <= 1
        || !unsafe {
            json::cJSON_AddNumberToObject(entry, c"mirrorCount".as_ptr(), available as f64)
        }
        .is_null())
        && (available != 0 || add_true(entry, c"providerMissing"))
        && (!metadata || add_true(entry, c"providerMetadata"))
}

fn resolved_version(entry: *mut Json, release: &Release, filename: &CStr) -> bool {
    let mut version = text(&release.remote_version);
    let mut inferred = [0; 32];
    if version.is_empty() {
        let file = if filename.is_empty() && !release.remote_filename_synthetic {
            text(&release.remote_filename)
        } else {
            filename
        };
        unsafe {
            pspkg_display_version(
                c"".as_ptr(),
                file.as_ptr(),
                inferred.as_mut_ptr(),
                inferred.len(),
            )
        };
        version = text(&inferred);
    }
    version.is_empty() || add_text(entry, c"resolvedVersion", version)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn catalog_add_resolved_version(
    entry: *mut Json,
    release: *const Release,
    filename: *const c_char,
) -> bool {
    resolved_version(entry, unsafe { &*release }, unsafe {
        CStr::from_ptr(filename)
    })
}

fn remote_choice(release: &Release, group: &[&Release]) -> *mut Json {
    let entry = unsafe { release_json(release) };
    if entry.is_null() {
        return ptr::null_mut();
    }
    for key in [
        c"url",
        c"browserUrl",
        c"remoteCatalogId",
        c"remoteLabel",
        c"sourcePage",
        c"providerPage",
        c"pspkgMirrors",
        c"sourceChoice",
        c"syntheticFilename",
        c"mirrorKey",
        c"remotePage",
        c"sha256",
    ] {
        drop_member(entry, key);
    }
    if release.archive_password[0] != 0 {
        add_true(entry, c"hasArchivePassword");
    }
    drop_member(entry, c"archivePassword");

    let label = text(&release.remote_label);
    let label = if label.is_empty() {
        /* i18n */
        c"Community catalogues"
    } else {
        label
    };
    let ok = add_text(entry, c"provider", label)
        && add_flag(entry, c"browserAvailable", release.pending())
        && add_flag(entry, c"directAvailable", !release.pending())
        && describe_mirrors(entry, release, group)
        && (release.remote_version[0] != 0
            || resolved_version(entry, release, text(&release.filename)));
    unsafe { firmware_describe(entry, orbit_catalog_view_firmware_locked()) };
    if !ok {
        unsafe { json::cJSON_Delete(entry) };
        return ptr::null_mut();
    }
    entry
}

#[unsafe(no_mangle)]
unsafe extern "C" fn catalog_remote_choice_locked(
    release: *const Release,
    group: *const *const Release,
    count: usize,
) -> *mut Json {
    // Current C ABI consumers pass a single resolved choice without a mirror group.
    let mut mirrors = Vec::new();
    if count != 0 {
        let native = unsafe { std::slice::from_raw_parts(group, count) };
        if mirrors.try_reserve_exact(count).is_err() {
            return ptr::null_mut();
        }
        mirrors.extend(native.iter().map(|&item| unsafe { &*item }));
    }
    remote_choice(unsafe { &*release }, &mirrors)
}

fn game_artwork(entry: *mut Json, release: &Release) -> bool {
    let game = unsafe { json::text(entry, c"gameId") };
    let meta = unsafe { catalog_archive_game_locked(game.as_ptr()) };
    if !unsafe { catalog_archive_add_text_logo(entry, meta) } {
        return false;
    }
    let term = unsafe { CStr::from_ptr(remote_patch_artwork_term(release)) };
    if term.is_empty() {
        return true;
    }
    for key in [c"cover", c"thumbnail"] {
        if !unsafe { json::text(entry, key) }.is_empty() {
            continue;
        }
        let route = [
            b"/api/v1/art/".as_slice(),
            text(&release.game_id).to_bytes(),
            b"/",
            key.to_bytes(),
        ]
        .concat();
        let route = CString::new(route).expect("artwork route contains no NUL");
        drop_member(entry, key);
        if !add_text(entry, key, &route) {
            return false;
        }
    }
    true
}

fn decorate_remote(entry: *mut Json, curated: *const Json) -> bool {
    if curated.is_null() {
        return add_flag(entry, c"homebrew", true)
            && add_text(entry, c"cover", c"")
            && add_text(entry, c"hero", c"")
            && add_text(entry, c"artworkLayout", c"ambient");
    }
    for key in [
        c"gameId",
        c"title",
        c"genre",
        c"tagline",
        c"description",
        c"cover",
        c"hero",
        c"coverFallback",
        c"heroFallback",
        c"thumbnail",
        c"artworkLayout",
        c"publisher",
        c"releaseDate",
        c"addedAt",
        c"newOnOrbitRank",
        c"insights",
        c"tags",
    ] {
        let value = object_member(curated, key);
        if value.is_null() {
            continue;
        }
        let copy = unsafe { json::cJSON_Duplicate(value, 1) };
        drop_member(entry, key);
        if copy.is_null() || unsafe { json::cJSON_AddItemToObject(entry, key.as_ptr(), copy) } == 0
        {
            unsafe { json::cJSON_Delete(copy) };
            return false;
        }
    }
    true
}

fn append_remote(output: *mut Json, releases: &[Release], curated: *const Json) -> bool {
    if releases.is_empty() {
        return true;
    }
    let title_count = unsafe { json::cJSON_GetArraySize(curated) } as usize;
    let mut titles = Vec::new();
    let mut mirrors = Vec::new();
    if titles.try_reserve_exact(title_count).is_err()
        || mirrors.try_reserve_exact(releases.len()).is_err()
    {
        return false;
    }
    for row in unsafe { json::children(curated) } {
        titles.push((unsafe { json::text(row, c"titleId") }, titles.len(), row));
    }
    titles.sort_unstable_by(|(left, left_order, _), (right, right_order, _)| {
        left.cmp(right).then(left_order.cmp(right_order))
    });

    fn visible(release: &&Release) -> bool {
        release.remote_alias[0] == 0
            && unsafe { source_enabled_locked(ptr::from_ref(*release).cast()) }
    }
    fn group(release: &Release) -> &CStr {
        unsafe { CStr::from_ptr(remote_mirror_group_locked(ptr::from_ref(release).cast())) }
    }

    mirrors.extend(
        releases
            .iter()
            .filter(visible)
            .filter(|release| !group(release).is_empty()),
    );
    mirrors.sort_unstable_by(|&a, &b| {
        group(a)
            .cmp(group(b))
            .then_with(|| missing(a).cmp(&missing(b)))
            .then_with(|| a.id().cmp(b.id()))
    });

    for current in releases.iter().filter(visible) {
        let key = group(current);
        let relevant = if key.is_empty() {
            &[][..]
        } else {
            let begin = mirrors.partition_point(|&release| group(release) < key);
            if !mirrors
                .get(begin)
                .is_some_and(|&lead| ptr::eq(lead, current))
            {
                continue;
            }
            let end = mirrors[begin..].partition_point(|&release| group(release) == key);
            &mirrors[begin..begin + end]
        };
        let pspkg = matches!(
            text(&current.remote_catalog_id).to_bytes(),
            b"pspkg-ps5" | b"pspkg-ps4"
        );
        if !pspkg && !listed(current) && !relevant.iter().any(|release| listed(release)) {
            continue;
        }
        let id = text(&current.title_id);
        let offset = titles.partition_point(|(title, _, _)| *title < id);
        let curated = titles
            .get(offset)
            .filter(|(title, _, _)| *title == id)
            .map_or(ptr::null(), |(_, _, row)| *row);
        let entry = remote_choice(current, relevant);
        if entry.is_null() || !decorate_remote(entry, curated) || !game_artwork(entry, current) {
            unsafe { json::cJSON_Delete(entry) };
            return false;
        }
        if !push(output, entry) {
            return false;
        }
    }
    true
}

unsafe fn release_slice<'a>(releases: *const Release, count: usize) -> &'a [Release] {
    if count == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(releases, count) }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn release_find(id: *const c_char) -> *mut Release {
    if id.is_null() {
        return ptr::null_mut();
    }
    let id = unsafe { CStr::from_ptr(id) };
    let state = unsafe { orbit_catalog_view_state_locked() };
    if id.to_bytes().starts_with(b"rs-") {
        let remote = unsafe { release_slice(state.remote, state.remote_count) };
        if let Some(index) = remote.iter().position(|release| release.id() == id) {
            return unsafe { state.remote.add(index).cast_mut() };
        }
    }
    let local = unsafe { release_slice(state.releases, state.release_count) };
    local
        .iter()
        .position(|release| release.id() == id)
        .map_or(ptr::null_mut(), |index| unsafe {
            state.releases.add(index).cast_mut()
        })
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn orbit_favorite_game_known(id: *const c_char) -> bool {
    if id.is_null() {
        return false;
    }
    if !unsafe { catalog_archive_game_locked(id) }.is_null() {
        return true;
    }
    let id = unsafe { CStr::from_ptr(id) };
    let state = unsafe { orbit_catalog_view_state_locked() };
    let local = unsafe { release_slice(state.releases, state.release_count) };
    let remote = unsafe { release_slice(state.remote, state.remote_count) };
    local.iter().any(|release| text(&release.game_id) == id)
        || remote.iter().any(|release| {
            text(&release.game_id) == id
                && unsafe { source_enabled_locked(ptr::from_ref(release).cast()) }
        })
}

fn add_curated(output: *mut Json, rows: *const Json, state: &ViewState, addons: bool) -> bool {
    let releases = unsafe { release_slice(state.releases, state.release_count) };
    let first = if addons {
        (unsafe { json::cJSON_GetArraySize(state.curated) }) as usize
    } else {
        0
    };
    for (slot, row) in (first..).zip(unsafe { json::children(rows) }) {
        let id = unsafe { json::text(row, c"id") };
        let release = releases
            .get(slot)
            .filter(|release| release.id() == id)
            .or_else(|| unsafe { release_find(id.as_ptr()).as_ref() });
        let Some(release) = release else { continue };
        let raw = ptr::from_ref(release).cast();
        if !unsafe { source_enabled_locked(raw) } || !listed(release) {
            continue;
        }
        let entry = unsafe { json::cJSON_Duplicate(row, 1) };
        if entry.is_null() || (!addons && !game_artwork(entry, release)) {
            unsafe { json::cJSON_Delete(entry) };
            return false;
        }
        drop_member(entry, c"url");
        drop_member(entry, c"browserUrl");
        add_flag(entry, c"browserAvailable", unsafe {
            provider_browser_supported(raw)
        });
        add_flag(entry, c"directAvailable", unsafe {
            provider_url_supported(raw)
        });
        if unsafe { remote_metadata_option(release) } {
            add_true(entry, c"providerMetadata");
        }
        if missing(release) {
            add_true(entry, c"providerMissing");
        }
        let mut name = [0; 254];
        if limited(release) {
            unsafe { json::cJSON_AddArrayToObject(entry, c"torboxHosts".as_ptr()) };
        } else if host(release, &mut name) {
            add_text(entry, c"torboxHost", text(&name));
        }
        unsafe { firmware_describe(entry, state.firmware) };
        if !push(output, entry) {
            return false;
        }
    }
    true
}

fn snapshot_locked(addons: bool) -> *mut Json {
    let state = unsafe { orbit_catalog_view_state_locked() };
    let output = unsafe { json::cJSON_CreateArray() };
    if output.is_null() {
        return ptr::null_mut();
    }
    let rows = if addons { state.addons } else { state.curated };
    let complete = add_curated(output, rows, &state, addons)
        && (addons
            || append_remote(
                output,
                unsafe { release_slice(state.remote, state.remote_count) },
                state.curated,
            ));
    if !complete {
        unsafe { json::cJSON_Delete(output) };
        return ptr::null_mut();
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn snapshot_decodes_gzip_and_outlives_its_cache_entry() {
        // gzip body decodes to the plain snapshot
        {
            let plain = Body::Bytes(br#"[{"id":"fixture"}]"#.to_vec());
            let zipped = compress(&plain).unwrap();
            let mut uncompressed = Vec::new();
            flate2::read::GzDecoder::new(zipped.bytes())
                .read_to_end(&mut uncompressed)
                .unwrap();
            assert_eq!(uncompressed, plain.bytes());
        }
        // Retire both lists before a new capture, even when it fails. An
        // active response stays valid and a current slot survives a recheck.
        {
            let key = Key {
                generation: 1,
                catalog: 1,
                firmware: 1,
            };
            let view = |key| {
                let plain = Arc::new(Body::Bytes(b"[]".to_vec()));
                let gzip = Some(Arc::new(compress(&plain).unwrap()));
                Some(View { key, plain, gzip })
            };
            let mut views = [view(key), view(key)];
            let reader = views[0].as_ref().unwrap().plain.clone();
            let gzip = Arc::downgrade(views[1].as_ref().unwrap().gzip.as_ref().unwrap());
            let next = Key {
                generation: 2,
                ..key
            };
            // A scoped change retires only the affected projection. A full
            // replacement must then retire the other one as well.
            drop(detach_obsolete(&mut views, [next, key]));
            assert!(views[0].is_none() && views[1].is_some());
            assert!(gzip.upgrade().is_some());
            drop(detach_obsolete(&mut views, [next; 2]));
            assert!(views.iter().all(Option::is_none));
            assert!(gzip.upgrade().is_none());
            assert_eq!(reader.bytes(), b"[]");
            views = [
                view(next),
                view(Key {
                    firmware: 2,
                    ..next
                }),
            ];
            drop(detach_obsolete(&mut views, [next; 2]));
            assert!(views[0].is_some() && views[1].is_none());
        }
        // response handle retains its bytes after the cache releases its copy
        {
            let resident = Arc::new(Body::Bytes(br#"[{"id":"fixture"}]"#.to_vec()));
            let response = Arc::into_raw(Arc::clone(&resident));
            drop(resident);

            let data = unsafe { catalog_body_data(response) };
            let count = unsafe { catalog_body_size(response) };
            assert_eq!(
                unsafe { std::slice::from_raw_parts(data, count) },
                br#"[{"id":"fixture"}]"#
            );
            unsafe { catalog_body_release(response.cast_mut().cast()) };
        }
    }
}
