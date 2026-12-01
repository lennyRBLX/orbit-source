use std::ffi::{CStr, c_char, c_int};

use super::{
    json::{self, Json},
    release::{Release, text},
    remote_metadata::{
        self as cache, FileMetadata, Phase, REQUEST_LIMIT, Request, Status, archive_blocked,
    },
    remote_mirrors::size_bucket,
    remote_routes::{Delivery, LiveCatalog, torbox_rank},
    remote_saved::{remote_link_host, remote_metadata_option},
};

unsafe extern "C" {
    fn remote_metadata_status(status: Status) -> *const c_char;
    fn catalog_add_resolved_version(
        entry: *mut Json,
        release: *const Release,
        name: *const c_char,
    ) -> bool;
    fn catalog_archive_count_locked(addons: bool) -> usize;
    fn cJSON_CreateNumber(value: f64) -> *mut Json;
}

#[derive(Clone, Copy)]
struct Object(*mut Json);

impl Object {
    fn new() -> Option<Self> {
        let value = unsafe { json::cJSON_CreateObject() };
        (!value.is_null()).then_some(Self(value))
    }

    fn array(self, key: &CStr) -> Self {
        Self(unsafe { json::cJSON_AddArrayToObject(self.0, key.as_ptr()) })
    }

    fn text(self, key: &CStr, value: &CStr) {
        unsafe { json::add_text(self.0, key, value) };
    }

    fn number(self, key: &CStr, value: f64) {
        unsafe { json::cJSON_AddNumberToObject(self.0, key.as_ptr(), value) };
    }

    fn flag(self, key: &CStr, value: bool) {
        unsafe { json::cJSON_AddBoolToObject(self.0, key.as_ptr(), c_int::from(value)) };
    }

    fn append(self, item: Self) {
        if unsafe { json::cJSON_AddItemToArray(self.0, item.0) } == 0 {
            unsafe { json::cJSON_Delete(item.0) };
        }
    }

    fn drop(self) {
        unsafe { json::cJSON_Delete(self.0) };
    }
}

fn status(status: Status) -> &'static CStr {
    unsafe { CStr::from_ptr(remote_metadata_status(status)) }
}

#[unsafe(no_mangle)]
extern "C" fn remote_sources_diagnostics_locked() -> *mut Json {
    let Some(root) = Object::new() else {
        return std::ptr::null_mut();
    };
    root.number(c"count", 1.0);
    root.number(
        c"entryCount",
        unsafe { catalog_archive_count_locked(false) } as f64,
    );
    root.array(c"lastErrorCodes");
    root.0
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn remote_title_options_locked(selected: *const Release) -> *mut Json {
    let Some(selected) = (unsafe { selected.as_ref() }) else {
        return std::ptr::null_mut();
    };
    if selected.addon_id[0] != 0 {
        return std::ptr::null_mut();
    }
    let Some(root) = Object::new() else {
        return std::ptr::null_mut();
    };
    if root.array(c"releases").0.is_null() || root.array(c"pspkg").0.is_null() {
        root.drop();
        return std::ptr::null_mut();
    }
    root.flag(c"pspkgIndexed", false);
    root.flag(c"pspkgPending", false);
    root.0
}

fn snapshot(views: Object, route: &Release, request: &Request, group: &CStr, visible: bool) {
    let Some(row) = Object::new() else { return };
    let file = &request.file;
    let state = match request.phase {
        Phase::Done => status(file.status),
        Phase::Loading => c"fetching",
        _ => c"queued",
    };
    row.text(c"id", route.id());
    row.text(c"source", text(&route.remote_catalog_id));
    row.text(c"titleId", text(&route.title_id));
    row.text(c"label", text(&route.remote_label));
    row.text(c"mirrorGroup", group);
    row.flag(c"visible", visible);
    row.flag(c"metadataEligible", true);
    row.text(c"status", state);
    row.flag(
        c"getAttempted",
        file.attempted || request.phase == Phase::Loading,
    );
    if request.phase == Phase::Done {
        row.number(c"httpStatus", file.http_status as f64);
        row.text(c"effectiveHost", text(&file.effective_host));
        row.number(c"sizeBytes", file.size as f64);
        row.flag(c"exact", file.exact);
        row.number(c"sizeConfidence", f64::from(file.confidence));
        let sizes = row.array(c"sizeCandidates");
        if !sizes.0.is_null() {
            for &size in file.candidates.iter().take(file.candidate_count as usize) {
                sizes.append(Object(unsafe { cJSON_CreateNumber(size as f64) }));
            }
        }
    }
    views.append(row);
}

struct Options {
    number: usize,
    selectable: usize,
    available: usize,
    best_rank: u32,
    unsupported: bool,
    archive_login: bool,
    pending: bool,
    torbox_pending: bool,
    torbox_cached: bool,
    conflicting_size: bool,
    route: Option<Release>,
    file: FileMetadata,
}

impl Options {
    fn new() -> Self {
        Self {
            number: 0,
            selectable: 0,
            available: 0,
            best_rank: 0,
            unsupported: false,
            archive_login: false,
            pending: false,
            torbox_pending: false,
            torbox_cached: false,
            conflicting_size: false,
            route: None,
            file: FileMetadata::EMPTY,
        }
    }

    fn add(
        &mut self,
        route: &Release,
        selected: &Release,
        hosts: Object,
        views: Object,
        now: libc::time_t,
        visible: bool,
    ) {
        self.number += 1;
        let mut request = cache::cached(route.id(), now);
        if request.is_none() && unsafe { remote_metadata_option(route) } {
            request = cache::enqueue(route.id(), now);
            self.pending = true;
        }
        if let Some((_, request)) = &request {
            snapshot(views, route, request, text(&selected.remote_group), visible);
        }
        if archive_blocked(request.as_ref().map(|(_, request)| request), now) {
            self.archive_login = true;
            return;
        }
        let current = request
            .as_ref()
            .filter(|(_, request)| request.phase == Phase::Done)
            .map(|(_, request)| &request.file);
        let status = current.map_or(Status::None, |file| file.status);
        self.unsupported |= status == Status::Unsupported;
        let direct = !matches!(status, Status::Missing | Status::Unsupported);
        let revision = if current.is_some() && status != Status::Unsupported {
            cache::cache_revision(route)
        } else {
            0
        };
        let (pending, cached, undersized) = match request {
            Some((index, _)) if revision != 0 => cache::queue_torbox(index, revision),
            _ => (false, false, false),
        };
        self.torbox_pending |= pending;
        self.torbox_cached |= cached;
        if !direct && !cached {
            return;
        }
        self.selectable += 1;
        if !hosts.0.is_null()
            && !undersized
            && !request.is_some_and(|(_, request)| request.file.archive_requires_login)
        {
            let mut host = [0; 254];
            if unsafe { remote_link_host(route, host.as_mut_ptr(), host.len()) } {
                let host = unsafe { CStr::from_ptr(host.as_ptr()) };
                let already = unsafe { json::children(hosts.0) }.any(|item| {
                    let value = unsafe { json::cJSON_GetStringValue(item) };
                    !value.is_null() && unsafe { CStr::from_ptr(value) } == host
                });
                if !already {
                    hosts.append(Object(unsafe { json::cJSON_CreateString(host.as_ptr()) }));
                }
            }
        }
        if !direct {
            return;
        }
        self.available += 1;
        let rank = 1 + torbox_rank(route);
        if let Some(file) = current
            && self.file.size != 0
            && file.size != 0
            && self.file.confidence == file.confidence
        {
            self.conflicting_size |= if self.file.exact && file.exact {
                self.file.size != file.size
            } else {
                size_bucket(self.file.size) != size_bucket(file.size)
            };
        }
        if rank > self.best_rank {
            self.best_rank = rank;
            self.route = Some(*route);
            self.file = current.copied().unwrap_or(FileMetadata::EMPTY);
        }
    }

    fn write(&self, row: Object, selected: &Release, catalog: &LiveCatalog) {
        let state = if self.archive_login && self.available == 0 {
            c"archive-login-required"
        } else if self.pending {
            c"fetching"
        } else if self.available == 0 {
            if self.unsupported {
                c"unsupported-format"
            } else {
                c"missing"
            }
        } else {
            status(self.file.status)
        };
        row.text(c"status", state);
        if self.number > 1 {
            row.number(c"mirrorCount", self.selectable as f64);
        }
        if self.torbox_cached {
            row.flag(c"torboxCached", true);
            if let Some(size) = Delivery::Torbox
                .select(catalog, selected)
                .and_then(cache::torbox_size)
                .filter(|&size| size != 0)
            {
                row.number(c"torboxSizeBytes", size as f64);
            }
        }
        if self.torbox_pending {
            row.flag(c"torboxPending", true);
        }
        if self.conflicting_size {
            row.flag(c"mirrorSizeConflict", true);
        }
        let route = self.route.as_ref();
        if let Some(route) = route {
            row.text(c"provider", text(&route.remote_label));
            row.flag(c"browserAvailable", route.pending());
            row.flag(c"directAvailable", !route.pending());
            if route.remote_filename[0] != 0 {
                row.text(c"filenameHint", text(&route.remote_filename));
            }
            if route.display_size != 0 {
                row.number(c"sizeEstimateBytes", route.display_size as f64);
            }
        }
        row.number(
            c"sizeBytes",
            if self.conflicting_size {
                0.0
            } else {
                self.file.size as f64
            },
        );
        row.flag(c"exact", !self.conflicting_size && self.file.exact);
        let filename = if self.file.filename[0] != 0 {
            text(&self.file.filename)
        } else {
            route.map_or(c"", |route| text(&route.filename))
        };
        if !filename.is_empty() {
            row.text(c"filename", filename);
        }
        if let Some(route) = route {
            unsafe { catalog_add_resolved_version(row.0, route, filename.as_ptr()) };
        }
        let format = text(&self.file.format);
        if !format.is_empty() {
            row.text(c"format", format);
        } else if let Some(format) = route
            .map(|route| text(&route.format))
            .filter(|format| !matches!(format.to_bytes(), b"" | b"Unknown"))
        {
            row.text(c"format", format);
        }
        let compression = text(&self.file.compression);
        if !compression.is_empty() {
            row.text(c"compression", compression);
        } else if let Some(compression) = route
            .map(|route| text(&route.compression))
            .filter(|compression| !compression.is_empty())
        {
            row.text(c"compression", compression);
        }
        if self.file.size != 0 && self.file.filename[0] == 0 {
            row.flag(c"sizeOnly", true);
        }
    }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn remote_metadata_json_locked(ids: *const c_char) -> *mut Json {
    let Some(root) = Object::new() else {
        return std::ptr::null_mut();
    };
    let files = root.array(c"files");
    let views = root.array(c"options");
    if files.0.is_null() || views.0.is_null() {
        root.drop();
        return std::ptr::null_mut();
    }
    let mut remaining = if ids.is_null() {
        b"".as_slice()
    } else {
        unsafe { CStr::from_ptr(ids) }.to_bytes()
    };
    let mut pending = false;
    let catalog = LiveCatalog;
    let now = cache::now();
    for _ in 0..REQUEST_LIMIT {
        if !cache::running() || remaining.is_empty() {
            break;
        }
        let length = remaining
            .iter()
            .position(|&byte| byte == b',')
            .unwrap_or(remaining.len());
        let mut id = [0; 24];
        if !(1..id.len()).contains(&length) {
            break;
        }
        id[..length].copy_from_slice(&remaining[..length]);
        let id = CStr::from_bytes_until_nul(&id).expect("metadata ID buffer");
        remaining = &remaining[(length + 1).min(remaining.len())..];
        let mut release = Release::empty();
        if !cache::active_release(id, &mut release) {
            continue;
        }
        release = *catalog.canonical(&release);
        if !unsafe { remote_metadata_option(&release) } && release.remote_group[0] == 0 {
            continue;
        }
        let Some(row) = Object::new() else { continue };
        row.text(c"id", id);
        let hosts = row.array(c"torboxHosts");
        let mut options = Options::new();
        options.add(&release, &release, hosts, views, now, true);
        let mut after = Release::empty();
        while let Some(route) = catalog.next(&release, after.id(), true) {
            after = *route;
            options.add(&after, &release, hosts, views, now, false);
        }
        let row_pending = options.pending || options.torbox_pending;
        pending |= row_pending;
        row.flag(c"pending", row_pending);
        options.write(row, &release, &catalog);
        files.append(row);
    }
    root.flag(c"pending", pending);
    root.flag(c"truncated", !remaining.is_empty());
    root.0
}
