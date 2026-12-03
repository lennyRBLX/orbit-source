use std::ffi::{CStr, c_char, c_void};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicPtr, Ordering};

use sha2::{Digest, Sha256};

use crate::title_id::Platform;

use super::{
    catalog_wire::{self, Manifest, Wire},
    json::{self, Json},
};

#[path = "catalog_projection.rs"]
mod projection;

const FILES: usize = crate::catalog_wire::PART_NAMES.len() + 1;

#[repr(C)]
struct Game {
    metadata: *mut Json,
    ordinaries: [u32; 3],
    platforms: u32,
}

#[repr(C)]
struct Group {
    game: u32,
    next: u32,
    first: u32,
    count: u32,
    platform: u32,
    types: u32,
    addon_id: *mut c_char,
    addon_title: *mut c_char,
}

#[repr(C)]
struct OptionRow {
    wire: Wire,
    id: [c_char; 24],
    group: u32,
}

#[repr(C)]
struct Anchor {
    id: [c_char; 24],
    game: u32,
    group: u32,
    platform: u32,
}

#[repr(C)]
struct Browse {
    data: *mut c_char,
    size: usize,
    capacity: usize,
}

// Projection fills these fixed allocations during decode. After
// publication, pointers into the archive may be borrowed under orbit.mutex.
#[repr(C)]
pub(super) struct Archive {
    manifest: Manifest,
    messages: [*mut u8; 4],
    games: *mut Game,
    games_by_id: *mut *mut Game,
    games_by_title: *mut *mut Game,
    groups: *mut Group,
    options: *mut OptionRow,
    options_by_id: *mut *mut OptionRow,
    anchors: *mut Anchor,
    anchors_by_id: *mut *mut Anchor,
    browse: [Browse; 2],
    game_count: usize,
    group_count: usize,
    option_count: usize,
    anchor_count: usize,
    index_count: usize,
    link_count: [usize; 2],
}

unsafe extern "C" {
    fn orbit_catalog_set_revision(revision: u32);
}

static ACTIVE: AtomicPtr<Archive> = AtomicPtr::new(ptr::null_mut());

unsafe fn read_slice<'a, T>(data: *const T, count: usize) -> &'a [T] {
    if count == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(data, count) }
    }
}

fn array<T>(len: usize) -> *mut T {
    unsafe { libc::calloc(len.max(1), std::mem::size_of::<T>()).cast() }
}

unsafe fn release<T>(value: *mut T) {
    unsafe { libc::free(value.cast::<c_void>()) };
}

unsafe fn dispose(archive: NonNull<Archive>) {
    let archive = unsafe { &mut *archive.as_ptr() };
    for game in unsafe { read_slice(archive.games, archive.game_count) } {
        unsafe { json::cJSON_Delete(game.metadata) };
    }
    for group in unsafe { read_slice(archive.groups, archive.group_count) } {
        unsafe {
            release(group.addon_id);
            release(group.addon_title);
        }
    }
    unsafe {
        for message in archive.messages {
            release(message);
        }
        for browse in &archive.browse {
            release(browse.data);
        }
        release(archive.games);
        release(archive.games_by_id);
        release(archive.games_by_title);
        release(archive.groups);
        release(archive.options);
        release(archive.options_by_id);
        release(archive.anchors);
        release(archive.anchors_by_id);
        release(archive);
    }
}

struct Draft(NonNull<Archive>);
impl Drop for Draft {
    fn drop(&mut self) {
        unsafe { dispose(self.0) };
    }
}

impl Draft {
    fn new(manifest: &Manifest) -> Option<Self> {
        let draft = Self(NonNull::new(array::<Archive>(1))?);
        // All zeroed fields are raw pointers or integers (including Manifest).
        let archive = unsafe { &mut *draft.0.as_ptr() };
        archive.manifest = *manifest;
        let games = manifest.rows[0];
        let groups = manifest.rows[1] + manifest.rows[2];
        let links = manifest.links[0] + manifest.links[1];
        let anchors = 2 * games + manifest.rows[2];
        archive.games = array(games);
        archive.games_by_id = array(games);
        archive.games_by_title = array(games);
        archive.groups = array(groups);
        archive.options = array(links);
        archive.options_by_id = array(links);
        archive.anchors = array(anchors);
        archive.anchors_by_id = array(anchors);
        let allocated = !archive.games.is_null()
            && !archive.games_by_id.is_null()
            && !archive.games_by_title.is_null()
            && !archive.groups.is_null()
            && !archive.options.is_null()
            && !archive.options_by_id.is_null()
            && !archive.anchors.is_null()
            && !archive.anchors_by_id.is_null();
        allocated.then_some(draft)
    }

    fn publishable(self) -> *mut Archive {
        let raw = self.0.as_ptr();
        std::mem::forget(self);
        raw
    }
}

unsafe fn build_index<T>(
    records: *mut T,
    pointers: *mut *mut T,
    count: usize,
    key: impl Fn(*const T) -> *const c_char,
    unique: bool,
) -> bool {
    let index = unsafe { std::slice::from_raw_parts_mut(pointers, count) };
    for (offset, pointer) in index.iter_mut().enumerate() {
        *pointer = unsafe { records.add(offset) };
    }
    sort(index, &key);
    !unique || !duplicate(index, key)
}

fn duplicate<T>(sorted: &[*mut T], key: impl Fn(*const T) -> *const c_char) -> bool {
    sorted
        .windows(2)
        .any(|pair| unsafe { CStr::from_ptr(key(pair[0])) == CStr::from_ptr(key(pair[1])) })
}

fn lookup<T>(sorted: &[*mut T], id: &CStr, key: impl Fn(*const T) -> *const c_char) -> *const T {
    let at = sorted.partition_point(|&record| unsafe { CStr::from_ptr(key(record)) } < id);
    sorted
        .get(at)
        .filter(|&&record| unsafe { CStr::from_ptr(key(record)) } == id)
        .map_or(ptr::null(), |&record| record)
}

fn game_key(game: *const Game, key: &CStr) -> *const c_char {
    unsafe { json::text((*game).metadata, key).as_ptr() }
}

fn game_id(game: *const Game) -> *const c_char {
    game_key(game, c"id")
}
fn game_title(game: *const Game) -> *const c_char {
    game_key(game, c"title")
}
fn option_id(row: *const OptionRow) -> *const c_char {
    unsafe { (*row).id.as_ptr() }
}
fn anchor_id(row: *const Anchor) -> *const c_char {
    unsafe { (*row).id.as_ptr() }
}

fn sort<T>(index: &mut [*mut T], key: impl Fn(*const T) -> *const c_char) {
    index.sort_unstable_by(|&a, &b| {
        let (left, right) = unsafe { (CStr::from_ptr(key(a)), CStr::from_ptr(key(b))) };
        left.cmp(right).then_with(|| a.addr().cmp(&b.addr()))
    });
}

unsafe fn decode(files: &[Wire; FILES], manifest: &Manifest) -> Option<Draft> {
    if !unsafe { catalog_wire::orbit_catalog_digests(files, manifest) } {
        return None;
    }
    let draft = Draft::new(manifest)?;
    let archive = draft.0.as_ptr();
    if !unsafe { projection::project_part(archive, files[1], 0) }
        || unsafe { (*archive).index_count } != manifest.pspkg_indexes
    {
        return None;
    }

    unsafe {
        if !build_index(
            (*archive).games,
            (*archive).games_by_id,
            (*archive).game_count,
            game_id,
            true,
        ) {
            return None;
        }
        build_index(
            (*archive).games,
            (*archive).games_by_title,
            (*archive).game_count,
            game_title,
            false,
        );
    }

    for part in 1..=2 {
        if !unsafe { projection::project_part(archive, files[part + 1], part) }
            || unsafe { (*archive).link_count[part - 1] } != manifest.links[part - 1]
        {
            return None;
        }
    }
    if !unsafe { projection::project_part(archive, files[4], 3) } {
        return None;
    }

    unsafe {
        release(std::mem::replace(
            &mut (*archive).messages[0],
            ptr::null_mut(),
        ));
        release(std::mem::replace(
            &mut (*archive).messages[3],
            ptr::null_mut(),
        ));
        release(std::mem::replace(
            &mut (*archive).games_by_title,
            ptr::null_mut(),
        ));
        build_index(
            (*archive).options,
            (*archive).options_by_id,
            (*archive).option_count,
            option_id,
            false,
        );
    }

    for game in unsafe { read_slice((*archive).games, (*archive).game_count) } {
        let platforms = if game.platforms == 0 {
            1
        } else {
            game.platforms
        };
        for platform in 0..3 {
            if platforms & (1 << platform) != 0
                && !unsafe { projection::add_anchor(archive, game, ptr::null(), platform) }
            {
                return None;
            }
        }
    }
    let groups = unsafe { read_slice((*archive).groups, (*archive).group_count) };
    for group in &groups[manifest.rows[1]..] {
        let game = unsafe { (*archive).games.add(group.game as usize) };
        if !unsafe { projection::add_anchor(archive, game, group, group.platform) } {
            return None;
        }
    }

    if !unsafe {
        build_index(
            (*archive).anchors,
            (*archive).anchors_by_id,
            (*archive).anchor_count,
            anchor_id,
            true,
        )
    } {
        return None;
    }
    Some(draft)
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn catalog_archive_decode(
    files: *const [Wire; FILES],
    manifest: *const Manifest,
) -> *mut Archive {
    unsafe { decode(&*files, &*manifest) }.map_or(ptr::null_mut(), Draft::publishable)
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn catalog_archive_free(archive: *mut Archive) {
    if let Some(archive) = NonNull::new(archive) {
        unsafe { dispose(archive) };
    }
}

fn orbit_catalog_active_locked() -> *mut Archive {
    ACTIVE.load(Ordering::Relaxed)
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn catalog_archive_replace_locked(
    archive: *mut Archive,
) -> *mut Archive {
    let old = ACTIVE.swap(archive, Ordering::Relaxed);
    let revision = unsafe { archive.as_ref() }.map_or(0, |archive| archive.manifest.revision);
    unsafe { orbit_catalog_set_revision(revision) };
    old
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn catalog_archive_matches_locked(manifest: *const Manifest) -> bool {
    unsafe { orbit_catalog_active_locked().as_ref() }
        .is_some_and(|archive| archive.manifest == unsafe { *manifest })
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn catalog_archive_count_locked(addons: bool) -> usize {
    unsafe { orbit_catalog_active_locked().as_ref() }.map_or(0, |archive| {
        archive.manifest.rows[if addons { 2 } else { 0 }]
    })
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn catalog_archive_rows_locked(
    addons: bool,
    length: *mut usize,
) -> *const c_char {
    let archive = unsafe { orbit_catalog_active_locked().as_ref() };
    let browse = archive.map(|archive| &archive.browse[usize::from(addons)]);
    let size = browse.map_or(0, |browse| browse.size);
    unsafe { length.write(size) };
    browse
        .filter(|browse| browse.size != 0)
        .map_or(ptr::null(), |browse| browse.data)
}

unsafe fn orbit_catalog_game_by_id(archive: *const Archive, id: *const c_char) -> *const Game {
    let Some(archive) = (unsafe { archive.as_ref() }) else {
        return ptr::null();
    };
    lookup(
        unsafe { read_slice(archive.games_by_id, archive.game_count) },
        unsafe { CStr::from_ptr(id) },
        game_id,
    )
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn catalog_archive_game_locked(id: *const c_char) -> *const Json {
    let game = unsafe { orbit_catalog_game_by_id(orbit_catalog_active_locked(), id).as_ref() };
    game.map_or(ptr::null(), |game| game.metadata)
}

fn json_children(object: *const Json, key: &CStr) -> impl Iterator<Item = *const Json> {
    let list = unsafe { json::cJSON_GetObjectItemCaseSensitive(object, key.as_ptr()).as_ref() };
    let first = list.map_or(ptr::null(), |list| list.child);
    std::iter::successors((!first.is_null()).then_some(first), |node| {
        let next = unsafe { (**node).next };
        (!next.is_null()).then_some(next)
    })
}

pub(super) fn title_platform(title: &[u8]) -> Option<u32> {
    Some(match Platform::from_title_id(title)? {
        Platform::Ps4 => 1,
        Platform::Ps5 => 2,
    })
}

unsafe fn orbit_catalog_title_valid(title: *const c_char, platform: u32) -> bool {
    title_platform(unsafe { CStr::from_ptr(title) }.to_bytes())
        .is_some_and(|actual| platform == 0 || platform == actual)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn catalog_archive_game_for_title_locked(title: *const c_char) -> *const Json {
    if !unsafe { orbit_catalog_title_valid(title, 0) } {
        return ptr::null();
    }
    let Some(archive) = (unsafe { orbit_catalog_active_locked().as_ref() }) else {
        return ptr::null();
    };
    let id = unsafe { CStr::from_ptr(title) };
    let mut matches = unsafe { read_slice(archive.games, archive.game_count) }
        .iter()
        .filter(|game| {
            json_children(game.metadata, c"titleIds").any(|item| {
                let text = unsafe { json::cJSON_GetStringValue(item) };
                !text.is_null() && unsafe { CStr::from_ptr(text) } == id
            })
        });
    let first = matches.next().map_or(ptr::null(), |game| game.metadata);
    if matches.next().is_none() {
        first
    } else {
        ptr::null()
    }
}

unsafe fn orbit_catalog_game_by_index(
    archive: *const Archive,
    id: *const c_char,
    platform: *const c_char,
) -> *const Game {
    let archive = unsafe { &*archive };
    let (id, platform) = unsafe { (CStr::from_ptr(id), CStr::from_ptr(platform)) };
    unsafe { read_slice(archive.games, archive.game_count) }
        .iter()
        .find(|game| {
            json_children(game.metadata, c"packageIndexes").any(|item| unsafe {
                json::text(item, c"indexId") == id && json::text(item, c"platform") == platform
            })
        })
        .map_or(ptr::null(), |game| game)
}

unsafe fn orbit_catalog_option_by_id(
    archive: *const Archive,
    id: *const c_char,
) -> *const OptionRow {
    let archive = unsafe { &*archive };
    lookup(
        unsafe { read_slice(archive.options_by_id, archive.option_count) },
        unsafe { CStr::from_ptr(id) },
        option_id,
    )
}

unsafe fn orbit_catalog_anchor_by_id(archive: *const Archive, id: *const c_char) -> *const Anchor {
    let archive = unsafe { &*archive };
    lookup(
        unsafe { read_slice(archive.anchors_by_id, archive.anchor_count) },
        unsafe { CStr::from_ptr(id) },
        anchor_id,
    )
}

unsafe fn orbit_catalog_franchise_start(archive: *const Archive, title: *const c_char) -> usize {
    let archive = unsafe { &*archive };
    let title = unsafe { CStr::from_ptr(title) };
    unsafe { read_slice(archive.games_by_title, archive.game_count) }
        .partition_point(|&game| (unsafe { CStr::from_ptr(game_title(game)) }) < title)
}

fn anchor_identity(addon: bool, platform: &CStr, id: &CStr) -> [u8; 24] {
    let mut digest = Sha256::new();
    digest.update(if addon {
        b"addon\n".as_slice()
    } else {
        b"game\n"
    });
    digest.update(platform.to_bytes());
    digest.update(b"\n");
    digest.update(id.to_bytes());
    let hash = digest.finalize();
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut result = [0; 24];
    result[..3].copy_from_slice(b"pc-");
    for (index, byte) in hash[..10].iter().copied().enumerate() {
        result[3 + index * 2] = HEX[usize::from(byte >> 4)];
        result[4 + index * 2] = HEX[usize::from(byte & 15)];
    }
    result
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn catalog_archive_page_locked(ids: *const c_char) -> *mut Json {
    let root = unsafe { json::cJSON_CreateObject() };
    let games = unsafe { json::cJSON_AddArrayToObject(root, c"games".as_ptr()) };
    if games.is_null() {
        unsafe { json::cJSON_Delete(root) };
        return ptr::null_mut();
    }
    let archive = orbit_catalog_active_locked();
    if archive.is_null() || ids.is_null() {
        return root;
    }
    for segment in unsafe { CStr::from_ptr(ids) }
        .to_bytes()
        .split(|&byte| byte == b',')
    {
        if segment.len() != 23 {
            continue;
        }
        let mut id = [0; 24];
        id[..23].copy_from_slice(segment);
        let anchor = unsafe { orbit_catalog_anchor_by_id(archive, id.as_ptr().cast()) };
        if anchor.is_null() {
            continue;
        }
        let row = unsafe { projection::page_row(archive, anchor) };
        if row.is_null() || unsafe { json::cJSON_AddItemToArray(games, row) } == 0 {
            unsafe {
                json::cJSON_Delete(row);
                json::cJSON_Delete(root);
            }
            return ptr::null_mut();
        }
    }
    root
}

unsafe fn orbit_catalog_browse_row(output: *mut Browse, line: *const c_char) -> bool {
    const LIMIT: usize = 32 << 20;
    let output = unsafe { &mut *output };
    let line = unsafe { CStr::from_ptr(line) }.to_bytes();
    let comma = usize::from(output.size != 0);
    let end = output.size + comma + line.len();
    if end > LIMIT {
        return false;
    }
    if end >= output.capacity {
        let capacity = (output.capacity * 2).max(4096).max(end + 1).min(LIMIT + 1);
        let next = unsafe { libc::realloc(output.data.cast(), capacity).cast::<c_char>() };
        if next.is_null() {
            return false;
        }
        output.data = next;
        output.capacity = capacity;
    }
    unsafe {
        if comma != 0 {
            output.data.add(output.size).write(b',' as c_char);
        }
        let row = output.data.add(output.size + comma).cast::<u8>();
        row.copy_from_nonoverlapping(line.as_ptr(), line.len());
        output.data.add(end).write(0);
    }
    output.size = end;
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_keeps_persisted_anchor_ids_and_the_first_repeated_link() {
        // anchor ids match the persisted catalogue format
        {
            assert_eq!(
                &anchor_identity(false, c"ps5", c"package-fixture"),
                b"pc-7c4f52f67cc3c84dc122\0"
            );
            assert_eq!(
                &anchor_identity(true, c"ps5", c"package-fixture"),
                b"pc-fdef1956491c00e70dfb\0"
            );
        }
        // repeated links select the first wire record
        {
            let mut rows = [c"same", c"before", c"same"];
            let mut pointers = [ptr::null_mut(); 3];
            let key = |row: *const &CStr| unsafe { (*row).as_ptr() };
            unsafe {
                build_index(
                    rows.as_mut_ptr(),
                    pointers.as_mut_ptr(),
                    rows.len(),
                    key,
                    false,
                )
            };
            assert_eq!(lookup(&pointers, c"same", key), rows.as_ptr());
            assert!(duplicate(&pointers, key));
        }
    }
}
