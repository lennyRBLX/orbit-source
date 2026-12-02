use std::ffi::{CStr, c_char, c_uint, c_void};

use super::{
    json::{self, Json},
    release::{Release, set, text},
    remote_file::set_file_format,
    remote_saved::same_file_name,
    remote_metadata::{
        allowed_size, cached, exact_mirror, mirror_size, missing, now, torbox_size, unsupported,
    },
    state_lock::OrbitLock,
};

unsafe extern "C" {
    fn catalog_archive_game_locked(id: *const c_char) -> *const Json;
    fn catalog_pspkg_indices_locked(release: *const Release) -> *const Json;
    fn release_find_into_locked(id: *const c_char, storage: *mut Release) -> *const Release;
    fn release_find(id: *const c_char) -> *const Release;
    fn orbit_remote_rows_locked(count: *mut usize) -> *mut Release;
    fn provider_supported(release: *const c_void) -> bool;
    fn provider_browser_supported(release: *const c_void) -> bool;
    fn debrid_link_covered_locked(release: *const Release) -> bool;
}

pub(super) fn enabled(release: &Release) -> bool {
    // Older queues may still refer to sources now bundled into the archive.
    matches!(
        text(&release.remote_catalog_id).to_bytes(),
        b"protobuf"
            | b"dlps"
            | b"pippo-exfat"
            | b"pfs"
            | b"evox-coreos"
            | b"zer0"
            | b"padrino"
            | b"pspkg-ps5"
            | b"pspkg-ps4"
    )
}

#[unsafe(no_mangle)]
unsafe extern "C" fn remote_source_enabled_locked(release: *const Release) -> bool {
    enabled(unsafe { &*release })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn remote_mirror_group_locked(release: *const c_void) -> *const c_char {
    unsafe { (*release.cast::<Release>()).remote_group.as_ptr() }
}

/// Access to the live catalog while the caller holds orbit.mutex.
pub(super) struct LiveCatalog;

impl LiveCatalog {
    pub(super) fn storage(&self) -> (*mut Release, usize) {
        let mut count = 0;
        let rows = unsafe { orbit_remote_rows_locked(&mut count) };
        (rows, count)
    }

    pub(super) fn rows(&self) -> &[Release] {
        let (data, count) = self.storage();
        if count == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(data, count) }
        }
    }

    pub(super) fn find(&self, id: &CStr) -> Option<&Release> {
        unsafe { release_find(id.as_ptr()).as_ref() }
    }

    pub(super) fn canonical<'a>(&'a self, release: &'a Release) -> &'a Release {
        if release.remote_alias[0] != 0
            && let Some(canonical) = self.find(text(&release.remote_alias))
        {
            return canonical;
        }
        release
    }

    fn allows(&self, selected: &Release, live: Option<&Release>, candidate: &Release) -> bool {
        if !enabled(candidate) {
            return false;
        }
        if let Some(live) = live {
            let group = text(&live.remote_group);
            return !group.is_empty()
                && group == text(&candidate.remote_group)
                && !std::ptr::eq(self.canonical(live), self.canonical(candidate));
        }
        let key = text(&selected.mirror_key);
        if key.is_empty() || key != text(&candidate.mirror_key) || selected.id() == candidate.id() {
            return false;
        }
        let size = mirror_size(selected);
        let alternate = mirror_size(self.canonical(candidate));
        size == 0 || alternate == 0 || size == alternate
    }

    pub(super) fn next(
        &self,
        selected: &Release,
        after: &CStr,
        include_missing: bool,
    ) -> Option<&Release> {
        if text(&selected.source) != c"remote" {
            return None;
        }
        let live = self.find(selected.id());
        let has_group = live.map_or(selected.mirror_key[0] != 0, |row| row.remote_group[0] != 0);
        if !has_group {
            return None;
        }
        self.rows()
            .iter()
            .filter(|candidate| {
                candidate.remote_alias[0] == 0
                    && candidate.id() > after
                    && self.allows(selected, live, candidate)
                    && (include_missing || !missing(candidate))
            })
            .min_by(|a, b| a.id().cmp(b.id()))
    }
}

fn accepts_file(selected: &Release, file: &Release) -> bool {
    if (selected.size != 0 && selected.size != file.size)
        || (selected.compression[0] != 0 && text(&selected.compression) != text(&file.compression))
    {
        return false;
    }
    let format = text(&selected.format);
    if !format.is_empty() && format != c"Unknown" && format != text(&file.format) {
        if selected.id() != file.id() || selected.filename[0] != 0 || !selected.remote_page {
            return false;
        }
        let mut expected = *selected;
        if set_file_format(&mut expected, text(&file.filename), true, None, true).is_err()
            || text(&expected.format) != text(&file.format)
        {
            return false;
        }
    }
    let _lock = OrbitLock::acquire();
    let catalog = LiveCatalog;
    let mut selected_storage = Release::empty();
    let mut file_storage = Release::empty();
    let live =
        unsafe { release_find_into_locked(selected.id.as_ptr(), &mut selected_storage).as_ref() };
    let other = unsafe { release_find_into_locked(file.id.as_ptr(), &mut file_storage).as_ref() };
    let same_route = live.zip(other).is_some_and(|(live, other)| {
        std::ptr::eq(catalog.canonical(live), catalog.canonical(other))
    });
    if let Some(other) = other
        && selected.id() != file.id()
        && !same_route
        && !catalog.allows(selected, live, other)
    {
        return false;
    }
    if selected.sha256[0] != 0
        || (selected.mirror_key[0] != 0 && text(&selected.mirror_key) == text(&file.mirror_key))
    {
        return true;
    }
    let file_name = text(&file.filename);
    if selected.size != 0
        && selected.filename[0] != 0
        && !same_file_name(text(&selected.filename).to_bytes(), file_name.to_bytes())
    {
        return false;
    }
    let Some(known) = exact_mirror(selected.id()) else {
        return true;
    };
    if known.size != file.size {
        return false;
    }
    same_file_name(text(&known.filename).to_bytes(), file_name.to_bytes())
        || other.filter(|_| !same_route).is_some_and(|other| {
            cached(other.id(), now())
                .is_some_and(|(_, alternate)| {
                    same_file_name(text(&alternate.file.filename).to_bytes(), file_name.to_bytes())
                })
        })
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn remote_mirror_file(
    selected: *const Release,
    file: *const Release,
) -> bool {
    unsafe { accepts_file(&*selected, &*file) }
}

fn available(release: &Release) -> bool {
    !missing(release) && !unsupported(release)
}

fn direct(release: &Release) -> bool {
    let raw = std::ptr::from_ref(release).cast();
    available(release)
        && (release.pending()
            || unsafe { provider_supported(raw) || provider_browser_supported(raw) })
}

pub(super) fn torbox_rank(release: &Release) -> c_uint {
    if let Some(size) = torbox_size(release) {
        return if allowed_size(size) { 2 } else { 0 };
    }
    c_uint::from(available(release) && unsafe { debrid_link_covered_locked(release) })
}

unsafe fn write_route(output: *mut Release, route: Option<&Release>) -> bool {
    if let Some(release) = route.copied() {
        unsafe { output.write(release) };
        true
    } else {
        false
    }
}

unsafe fn orbit_remote_next_locked(
    release: *const Release,
    after: *const c_char,
    output: *mut Release,
    include_missing: bool,
) -> bool {
    let release = unsafe { &*release };
    let after = unsafe { CStr::from_ptr(after) };
    if release.pspkg_mirrors[0] != 0 {
        let next = super::pspkg_mirrors::routes(release, after)
            .find(|route| include_missing || !missing(route));
        return unsafe { write_route(output, next.as_ref()) };
    }
    unsafe { write_route(output, LiveCatalog.next(release, after, include_missing)) }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn remote_next_mirror_locked(
    release: *const Release,
    after: *const c_char,
    output: *mut Release,
) -> bool {
    unsafe { orbit_remote_next_locked(release, after, output, false) }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn remote_mirror_locked(
    release: *const Release,
    id: *const c_char,
    output: *mut Release,
    torbox: bool,
) -> bool {
    let catalog = LiveCatalog;
    let release = unsafe { &*release };
    if text(&release.source) != c"remote" {
        return false;
    }
    let id = unsafe { CStr::from_ptr(id) };
    if release.pspkg_mirrors[0] != 0 {
        let mirror =
            super::pspkg_mirrors::route(release, id).filter(|route| torbox || !missing(route));
        return unsafe { write_route(output, mirror.as_ref()) };
    }
    let Some(candidate) = catalog.find(id) else {
        return false;
    };
    if !catalog.allows(release, catalog.find(release.id()), candidate) {
        return false;
    }
    let route = catalog.canonical(candidate);
    unsafe { write_route(output, (torbox || !missing(route)).then_some(route)) }
}

pub(super) enum Delivery {
    Direct,
    Torbox,
}

impl Delivery {
    fn rank(&self, route: &Release) -> c_uint {
        match self {
            Self::Direct if direct(route) => 1 + torbox_rank(route),
            Self::Direct => 0,
            Self::Torbox => torbox_rank(route),
        }
    }

    pub(super) fn select<'a>(
        &self,
        catalog: &'a LiveCatalog,
        release: &'a Release,
    ) -> Option<&'a Release> {
        let (primary, max_rank, include_missing) = match self {
            Self::Direct => (catalog.canonical(release), 3, false),
            Self::Torbox => (release, 2, true),
        };
        let mut best = self.rank(primary);
        let mut selected = (best != 0).then_some(primary);
        let mut after = c"";
        while best < max_rank {
            let Some(candidate) = catalog.next(release, after, include_missing) else {
                break;
            };
            let rank = self.rank(candidate);
            if rank > best {
                best = rank;
                selected = Some(candidate);
            }
            after = candidate.id();
        }
        selected
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn remote_direct_route_locked(
    release: *const Release,
    output: *mut Release,
) -> bool {
    unsafe { write_route(output, Delivery::Direct.select(&LiveCatalog, &*release)) }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn remote_torbox_route_locked(
    release: *const Release,
    output: *mut Release,
) -> bool {
    let release = unsafe { &*release };
    // PSPKG choices and merged PSPKG sources carry their fallback hosts inline.
    if release.remote_choice[0] != 0 || release.pspkg_mirrors[0] != 0 {
        if torbox_rank(release) != 0 {
            return unsafe { write_route(output, Some(release)) };
        }
        let mirror =
            super::pspkg_mirrors::routes(release, c"").find(|route| torbox_rank(route) != 0);
        return unsafe { write_route(output, mirror.as_ref()) };
    }
    unsafe { write_route(output, Delivery::Torbox.select(&LiveCatalog, release)) }
}

fn pspkg_discovery(game: &CStr, listing: &CStr) -> Option<Release> {
    let mut selected = Release::empty();
    if game.is_empty() || game.count_bytes() >= selected.game_id.len() || listing.is_empty() {
        return None;
    }
    let record = unsafe { catalog_archive_game_locked(game.as_ptr()) };
    if record.is_null() {
        return None;
    }
    set(&mut selected.game_id, game.to_bytes());
    let indices = unsafe { catalog_pspkg_indices_locked(&selected) };
    for index in unsafe { json::children(indices) } {
        let platform = unsafe { json::text(index, c"platform") }.to_bytes();
        let id = unsafe { json::text(index, c"indexId") }.to_bytes();
        if !matches!(platform, b"ps4" | b"ps5")
            || !(1..=12).contains(&id.len())
            || !id.iter().all(u8::is_ascii_digit)
        {
            continue;
        }
        let token = [b"pspkg-".as_slice(), platform, b"-", id].concat();
        if listing.to_bytes() != token {
            continue;
        }
        let page = unsafe { json::text(index, c"pageUrl") }.to_str().ok()?;
        if !page.starts_with("https://pspkg.com/") {
            return None;
        }
        let page = crate::pspkg::download_page(page)?;
        let identity = crate::pspkg::page_identity(&page)?;
        if platform != identity.platform.as_bytes()
            || id != identity.game_id.as_bytes()
            || page.len() >= selected.browser_url.len()
        {
            return None;
        }
        set(&mut selected.browser_url, page.as_bytes());
        set(&mut selected.id, listing.to_bytes());
        set(&mut selected.source, b"remote");
        set(
            &mut selected.remote_catalog_id,
            if platform == b"ps5" {
                b"pspkg-ps5"
            } else {
                b"pspkg-ps4"
            },
        );
        let title = unsafe { json::text(record, c"title") };
        set(&mut selected.title, title.to_bytes());
        set(&mut selected.platform, platform);
        let synthetic_title = [b"P".as_slice(), &platform[2..], id].concat();
        set(&mut selected.title_id, &synthetic_title);
        set(&mut selected.format, b"Unknown");
        selected.remote_page = true;
        return Some(selected);
    }
    None
}

/// The provider page comes from the selected game's archive record.
#[unsafe(no_mangle)]
unsafe extern "C" fn remote_pspkg_discovery_locked(
    game: *const c_char,
    listing: *const c_char,
    output: *mut Release,
) -> bool {
    if game.is_null() || listing.is_null() {
        return false;
    }
    let Some(selected) =
        (unsafe { pspkg_discovery(CStr::from_ptr(game), CStr::from_ptr(listing)) })
    else {
        return false;
    };
    unsafe { output.write(selected) };
    true
}
