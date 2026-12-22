use std::ffi::{CStr, c_char, c_double, c_int};

#[repr(C)]
pub struct Json {
    pub next: *const Json,
    _previous: *const Json,
    pub child: *const Json,
    _kind: c_int,
    _text: *const c_char,
    pub integer: c_int,
    pub number: c_double,
    pub key: *const c_char,
}

unsafe extern "C" {
    pub fn cJSON_GetObjectItemCaseSensitive(object: *const Json, key: *const c_char)
    -> *const Json;
    pub fn cJSON_AddArrayToObject(object: *mut Json, key: *const c_char) -> *mut Json;
    pub fn cJSON_AddItemToArray(array: *mut Json, item: *mut Json) -> c_int;
    pub fn cJSON_CreateArray() -> *mut Json;
    pub fn cJSON_CreateNumber(value: c_double) -> *mut Json;
    pub fn cJSON_AddObjectToObject(object: *mut Json, key: *const c_char) -> *mut Json;
    pub fn cJSON_CreateObject() -> *mut Json;
    pub fn cJSON_AddBoolToObject(object: *mut Json, key: *const c_char, value: c_int) -> *mut Json;
    pub fn cJSON_AddNullToObject(object: *mut Json, key: *const c_char) -> *mut Json;
    pub fn cJSON_IsNull(item: *const Json) -> c_int;
    pub fn cJSON_IsObject(item: *const Json) -> c_int;
    pub fn cJSON_GetArraySize(array: *const Json) -> c_int;
    pub fn cJSON_IsArray(item: *const Json) -> c_int;
    pub fn cJSON_PrintUnformatted(item: *const Json) -> *mut c_char;
    pub fn cJSON_free(item: *mut std::ffi::c_void);
    pub fn cJSON_IsFalse(item: *const Json) -> c_int;
    pub fn cJSON_IsTrue(item: *const Json) -> c_int;
    pub fn cJSON_IsNumber(item: *const Json) -> c_int;
    pub fn cJSON_AddNumberToObject(
        object: *mut Json,
        key: *const c_char,
        number: c_double,
    ) -> *mut Json;
    pub fn cJSON_GetStringValue(item: *const Json) -> *const c_char;
    pub fn cJSON_AddStringToObject(
        object: *mut Json,
        key: *const c_char,
        value: *const c_char,
    ) -> *mut Json;
    pub fn cJSON_AddTrueToObject(object: *mut Json, key: *const c_char) -> *mut Json;
    pub fn cJSON_ParseWithLengthOpts(
        text: *const c_char,
        size: usize,
        end: *mut *const c_char,
        require_terminator: c_int,
    ) -> *mut Json;
    pub fn cJSON_ParseWithLength(text: *const c_char, size: usize) -> *mut Json;
    pub fn cJSON_DetachItemViaPointer(parent: *mut Json, item: *mut Json) -> *mut Json;
    pub fn cJSON_DetachItemFromObjectCaseSensitive(
        parent: *mut Json,
        key: *const c_char,
    ) -> *mut Json;
    pub fn cJSON_Delete(item: *mut Json);
    pub fn cJSON_DeleteItemFromObjectCaseSensitive(object: *mut Json, key: *const c_char);
    pub fn cJSON_SetNumberHelper(item: *mut Json, value: c_double) -> c_double;
    pub fn cJSON_SetValuestring(item: *mut Json, text: *const c_char) -> *mut c_char;
    pub fn cJSON_CreateString(value: *const c_char) -> *mut Json;
    pub fn cJSON_ReplaceItemInObjectCaseSensitive(
        object: *mut Json,
        key: *const c_char,
        item: *mut Json,
    ) -> c_int;
    pub fn cJSON_Duplicate(item: *const Json, recurse: c_int) -> *mut Json;
    pub fn cJSON_AddItemToObject(object: *mut Json, key: *const c_char, item: *mut Json) -> c_int;
}

/// The object must outlive the borrowed name and remain unchanged during the borrow.
pub unsafe fn text<'a>(object: *const Json, key: &CStr) -> &'a CStr {
    let value =
        unsafe { cJSON_GetStringValue(cJSON_GetObjectItemCaseSensitive(object, key.as_ptr())) };
    if value.is_null() {
        c""
    } else {
        unsafe { CStr::from_ptr(value) }
    }
}

pub unsafe fn add_text(object: *mut Json, key: &CStr, value: &CStr) {
    unsafe { cJSON_AddStringToObject(object, key.as_ptr(), value.as_ptr()) };
}

/// The caller keeps the parent document alive and unchanged during iteration.
pub(super) unsafe fn children(parent: *const Json) -> impl Iterator<Item = *const Json> {
    std::iter::successors(
        unsafe { parent.as_ref() }
            .map(|node| node.child)
            .filter(|child| !child.is_null()),
        |node| {
            let next = unsafe { (**node).next };
            (!next.is_null()).then_some(next)
        },
    )
}

/// Compare two normalized projections in order, without rendering either or
/// looking up each object key again. A different key order is a safe miss.
/// Both trees must remain readable and immutable during this call.
pub(super) unsafe fn same_projection(a: *const Json, b: *const Json) -> bool {
    unsafe fn same_text(a: *const c_char, b: *const c_char) -> bool {
        a == b
            || (!a.is_null() && !b.is_null() && unsafe { CStr::from_ptr(a) == CStr::from_ptr(b) })
    }
    unsafe fn same_rows(mut a: *const Json, mut b: *const Json, depth: u8) -> bool {
        while a != b {
            let (Some(left), Some(right)) = (unsafe { a.as_ref() }, unsafe { b.as_ref() }) else {
                return false;
            };
            if depth == 0
                || left._kind != right._kind
                || left.number != right.number
                || !unsafe { same_text(left.key, right.key) }
                || !unsafe { same_text(left._text, right._text) }
                || !unsafe { same_rows(left.child, right.child, depth - 1) }
            {
                return false;
            }
            (a, b) = (left.next, right.next);
        }
        true
    }
    unsafe { same_rows(a, b, 16) }
}

pub(super) fn integer(node: *const Json, min: i64, max: i64) -> Option<i64> {
    if unsafe { cJSON_IsNumber(node) } == 0 {
        return None;
    }
    let number = unsafe { (*node).number };
    ((min as f64..=max as f64).contains(&number) && number.trunc() == number)
        .then_some(number as i64)
}
