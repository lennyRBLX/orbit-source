use std::ffi::{CStr, c_char, c_int};

use super::json::{self, Json};

use super::catalog_view::orbit_favorite_game_known;

unsafe extern "C" {
    fn orbit_favorites_count() -> *mut usize;
    fn orbit_favorites_ids() -> *mut c_char;
    fn orbit_favorites_capacity() -> usize;
    fn orbit_state_game_id_capacity() -> usize;
    fn orbit_state_stopping_locked() -> bool;
    fn catalog_archive_game_for_title_locked(id: *const c_char) -> *const Json;
    fn state_save_locked() -> c_int;
    fn copy_text(output: *mut c_char, capacity: usize, text: *const c_char);
}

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
        unsafe { copy_text(self.row(index), self.stride, id.as_ptr()) };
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
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_state_add_favorite(id: *const c_char) -> bool {
    let id = unsafe { CStr::from_ptr(id) };
    let mut favorites = unsafe { Favorites::current() };
    if favorites.len() >= favorites.capacity {
        return false;
    }
    if favorites.find(id).is_none() {
        favorites.push(id);
    }
    true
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
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn favorites_json_locked() -> *mut Json {
    let favorites = unsafe { Favorites::current() };
    let list = unsafe { json::cJSON_CreateArray() };
    for index in 0..favorites.len() {
        let item = unsafe { json::cJSON_CreateString(favorites.id(index).as_ptr()) };
        if unsafe { json::cJSON_AddItemToArray(list, item) } == 0 {
            unsafe { json::cJSON_Delete(item) };
        }
    }
    list
}

pub(super) unsafe fn change(input: *const Json) -> Result<(), (c_int, &'static CStr)> {
    let mut favorites = unsafe { Favorites::current() };
    let id = unsafe { json::text(input, c"gameId") };
    let value = unsafe { json::cJSON_GetObjectItemCaseSensitive(input, c"favorite".as_ptr()) };
    let add = unsafe { json::cJSON_IsTrue(value) } != 0;
    if id.is_empty()
        || id.count_bytes() >= favorites.stride
        || (!add && unsafe { json::cJSON_IsFalse(value) } == 0)
    {
        return Err((400, c"Expected a game and favourite choice."));
    }
    if unsafe { orbit_state_stopping_locked() } {
        return Err((503, c"Orbit is stopping."));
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
        return Ok(());
    }
    if let Some(index) = index {
        favorites.undo_removal(index, id);
    } else {
        favorites.remove(favorites.len() - 1);
    }
    Err((503, c"Could not save favourites."))
}
