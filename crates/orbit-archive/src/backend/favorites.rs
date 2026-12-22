use std::collections::HashSet;
use std::ffi::{CStr, c_char, c_int};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use super::{
    catalog_view::orbit_favorite_game_known,
    http_response::Revision,
    json::{self, Json},
};

unsafe extern "C" {
    fn orbit_favorites_count() -> *mut usize;
    fn orbit_favorites_ids() -> *mut c_char;
    fn orbit_favorites_capacity() -> usize;
    fn orbit_state_game_id_capacity() -> usize;
    fn orbit_state_stopping_locked() -> bool;
    fn catalog_archive_game_for_title_locked(id: *const c_char) -> *const Json;
    fn state_save_locked() -> c_int;
}

// Readers and writers hold OrbitLock. Never tie this counter to unrelated
// queue progress or the generation of the entire saved state.
static REVISION: AtomicU64 = AtomicU64::new(0);
const MAX_REMOVALS: usize = 128;
const INVALID: (c_int, &CStr) = (400, c"Expected a game and favourite choice.");
const SAVE_FAILED: (c_int, &CStr) = (503, c"Could not save favourites.");

/// Access to the fixed-size state table. All calls hold the native state mutex.
struct Favorites {
    count: *mut usize,
    ids: *mut c_char,
    capacity: usize,
    stride: usize,
}

impl Favorites {
    unsafe fn current() -> Self {
        unsafe {
            Self {
                count: orbit_favorites_count(),
                ids: orbit_favorites_ids(),
                capacity: orbit_favorites_capacity(),
                stride: orbit_state_game_id_capacity(),
            }
        }
    }

    fn len(&self) -> usize {
        unsafe { *self.count }
    }

    fn row(&self, index: usize) -> *mut c_char {
        unsafe { self.ids.add(index * self.stride) }
    }

    fn id(&self, index: usize) -> &CStr {
        unsafe { CStr::from_ptr(self.row(index)) }
    }

    fn find(&self, id: &CStr) -> Option<usize> {
        (0..self.len()).rfind(|&index| self.id(index) == id)
    }

    fn write(&mut self, index: usize, id: &CStr) {
        let row = unsafe { std::slice::from_raw_parts_mut(self.row(index), self.stride) };
        super::release::set(row, id.to_bytes());
    }

    fn copy(&mut self, from: usize, to: usize) {
        unsafe { std::ptr::copy_nonoverlapping(self.row(from), self.row(to), self.stride) };
    }

    fn push(&mut self, id: &CStr) {
        self.write(self.len(), id);
        unsafe { *self.count += 1 };
    }

    fn remove(&mut self, index: usize) {
        unsafe { *self.count -= 1 };
        if index != self.len() {
            self.copy(self.len(), index);
        }
    }

    fn undo_removal(&mut self, index: usize, id: &CStr) {
        if index != self.len() {
            self.copy(index, self.len());
        }
        unsafe { *self.count += 1 };
        self.write(index, id);
    }

    // Borrow IDs from the immutable input, never the table being rearranged.
    // Reverse traversal ensures a swapped-in tail was already inspected.
    fn remove_group<'a>(
        &mut self,
        ids: impl Iterator<Item = &'a CStr>,
        save: impl FnOnce(&Self) -> bool,
    ) -> Result<bool, (c_int, &'static CStr)> {
        let mut requested = HashSet::new();
        for (i, id) in ids.enumerate() {
            if i >= MAX_REMOVALS || id.is_empty() || id.count_bytes() >= self.stride {
                return Err(INVALID);
            }
            requested.insert(id);
        }
        if requested.is_empty() {
            return Err(INVALID);
        }
        let mut removed = Vec::with_capacity(requested.len());
        for index in (0..self.len()).rev() {
            if let Some(id) = requested.take(self.id(index)) {
                self.remove(index);
                removed.push((index, id));
                if requested.is_empty() {
                    break;
                }
            }
        }
        if removed.is_empty() {
            return Ok(false);
        }
        if save(self) {
            return Ok(true);
        }
        for (index, id) in removed.into_iter().rev() {
            self.undo_removal(index, id);
        }
        Err(SAVE_FAILED)
    }
}

/// The caller holds the state lock and owns the input strings for this pass.
pub(super) unsafe fn restore<'a>(ids: impl Iterator<Item = &'a CStr>) {
    let mut favorites = unsafe { Favorites::current() };
    let mut seen = None;
    for id in ids {
        let len = favorites.len();
        if len >= favorites.capacity {
            break;
        }
        if id.is_empty() || id.to_bytes().len() >= favorites.stride {
            continue;
        }
        // Avoid allocating a set for small libraries. Once built, the set only
        // borrows from the fixed, append-only prefix and the input document.
        let fresh = if len < 32 {
            favorites.find(id).is_none()
        } else {
            let index = seen.get_or_insert_with(|| {
                (0..len)
                    .map(|i| unsafe { CStr::from_ptr(favorites.row(i)) })
                    .collect::<std::collections::HashSet<_>>()
            });
            index.insert(id)
        };
        if fresh {
            favorites.push(id);
        }
    }
    REVISION.fetch_add(1, Relaxed);
}

#[unsafe(no_mangle)]
unsafe extern "C" fn favorites_reconcile_catalogue_locked() {
    let mut favorites = unsafe { Favorites::current() };
    let Some(index) = favorites.find(c"cyberpunk-2077-phantom-liberty") else {
        return;
    };
    let merged_id = c"cyberpunk-2077";
    let game = unsafe { catalog_archive_game_for_title_locked(c"PPSA04027".as_ptr()) };
    if unsafe { json::text(game, c"id") } != merged_id {
        return;
    }
    if favorites.find(merged_id).is_some() {
        favorites.remove(index);
    } else {
        favorites.write(index, merged_id);
    }
    REVISION.fetch_add(1, Relaxed);
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn favorites_json_locked() -> *mut Json {
    let favorites = unsafe { Favorites::current() };
    let list = unsafe { json::cJSON_CreateArray() };
    if list.is_null() {
        return list;
    }
    for index in 0..favorites.len() {
        let item = unsafe { json::cJSON_CreateString(favorites.id(index).as_ptr()) };
        if unsafe { json::cJSON_AddItemToArray(list, item) } == 0 {
            unsafe {
                json::cJSON_Delete(item);
                json::cJSON_Delete(list);
            }
            return std::ptr::null_mut();
        }
    }
    list
}

pub(super) fn append_locked(body: *mut Json, requested: Option<&CStr>) -> bool {
    match Revision::Favorites(REVISION.load(Relaxed)).include(body, requested) {
        None => false,
        Some(false) => true,
        Some(true) => unsafe {
            let list = favorites_json_locked();
            if json::cJSON_AddItemToObject(body, c"favorites".as_ptr(), list) == 0 {
                json::cJSON_Delete(list);
                return false;
            }
            true
        },
    }
}

pub(super) unsafe fn change(input: *const Json) -> Result<(), (c_int, &'static CStr)> {
    let mut favorites = unsafe { Favorites::current() };
    let group = unsafe { json::cJSON_GetObjectItemCaseSensitive(input, c"gameIds".as_ptr()) };
    let id = unsafe { json::text(input, c"gameId") };
    let value = unsafe { json::cJSON_GetObjectItemCaseSensitive(input, c"favorite".as_ptr()) };
    if unsafe { orbit_state_stopping_locked() } {
        return Err((503, c"Orbit is stopping."));
    }
    if !group.is_null() {
        if unsafe { json::cJSON_IsArray(group) } == 0
            || unsafe { json::cJSON_IsFalse(value) } == 0
            || !unsafe { json::cJSON_GetObjectItemCaseSensitive(input, c"gameId".as_ptr()) }
                .is_null()
        {
            return Err(INVALID);
        }
        let ids = unsafe { json::children(group) }.map(|item| {
            let text = unsafe { json::cJSON_GetStringValue(item) };
            if text.is_null() {
                c""
            } else {
                unsafe { CStr::from_ptr(text) }
            }
        });
        if favorites.remove_group(ids, |_| unsafe { state_save_locked() == 0 })? {
            REVISION.fetch_add(1, Relaxed);
        }
        return Ok(());
    }
    let add = unsafe { json::cJSON_IsTrue(value) } != 0;
    if id.is_empty()
        || id.count_bytes() >= favorites.stride
        || (!add && unsafe { json::cJSON_IsFalse(value) } == 0)
    {
        return Err(INVALID);
    }
    let index = favorites.find(id);
    if add == index.is_some() {
        return Ok(());
    }
    if let Some(index) = index {
        favorites.remove(index);
    } else {
        if !unsafe { orbit_favorite_game_known(id.as_ptr()) } {
            return Err((404, c"Game is not in this catalogue."));
        }
        if favorites.len() == favorites.capacity {
            return Err((409, c"Favourites are full."));
        }
        favorites.push(id);
    }
    if unsafe { state_save_locked() } == 0 {
        REVISION.fetch_add(1, Relaxed);
        return Ok(());
    }
    if let Some(index) = index {
        favorites.undo_removal(index, id);
    } else {
        favorites.remove(favorites.len() - 1);
    }
    Err(SAVE_FAILED)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::fd::AsRawFd};

    #[test]
    fn grouped_favorite_cache_saves_once_and_rolls_back_on_failure() {
        let directory = tempfile::tempdir().unwrap();
        let dir = fs::File::open(directory.path()).unwrap();
        let mut rows = [[0 as c_char; 96]; 6];
        let mut len = 0;
        let mut favorites = Favorites {
            count: &mut len,
            ids: rows.as_mut_ptr().cast(),
            capacity: rows.len(),
            stride: rows[0].len(),
        };
        for id in [c"alias-a", c"other", c"alias-b", c"saved", c"alias-c"] {
            favorites.push(id);
        }
        let ids = |list: &Favorites| {
            (0..list.len())
                .map(|i| list.id(i).to_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        let original = ids(&favorites);
        let aliases = [
            c"alias-a",
            c"alias-b",
            c"alias-a",
            c"already-gone",
            c"alias-c",
        ];
        let mut saves = 0;
        let mut save = |list: &Favorites| {
            saves += 1;
            let json = format!(r#"{{"favorites":{:?}}}"#, ids(list));
            crate::backend::state_file::replace_and_sync(
                dir.as_raw_fd(),
                c"state.json",
                c"state.tmp",
                json.as_bytes(),
            )
            .is_ok()
        };

        // Validate all IDs before touching any saved rows.
        for invalid in [vec![c"alias-b", c""], vec![c"alias-b"; MAX_REMOVALS + 1]] {
            assert_eq!(
                favorites.remove_group(invalid.into_iter(), &mut save),
                Err(INVALID)
            );
            assert_eq!(ids(&favorites), original);
        }
        // A blocked staging file must restore swapped rows in the original order.
        let temporary = directory.path().join("state.tmp");
        fs::create_dir(&temporary).unwrap();
        assert_eq!(
            favorites.remove_group(aliases.into_iter(), &mut save),
            Err(SAVE_FAILED)
        );
        assert_eq!(ids(&favorites), original);
        fs::remove_dir(&temporary).unwrap();

        assert_eq!(
            favorites.remove_group(aliases.into_iter(), &mut save),
            Ok(true)
        );
        assert_eq!(
            favorites.remove_group(aliases.into_iter(), &mut save),
            Ok(false)
        );
        assert_eq!(saves, 2);
        assert_eq!(ids(&favorites), ["saved", "other"]);
        let written = fs::read_to_string(directory.path().join("state.json")).unwrap();
        assert_eq!(written, r#"{"favorites":["saved", "other"]}"#);
    }
}
