use std::ffi::c_int;

use super::{
    favorites,
    http_response::{Request, Response},
    json,
    state_lock::OrbitLock,
};

pub(super) fn endpoint(response: &Response, get: bool, input: &Request) -> c_int {
    let snapshot = response.query_text(c"snapshot") == Some(c"1")
        || (!get && !input.field(c"gameIds").is_null());
    let result = {
        let _state = OrbitLock::acquire();
        unsafe {
            if get {
                Ok(())
            } else {
                favorites::change(input.0)
            }
            .map(|()| {
                // Existing GETs and single-ID clients still receive a bare array.
                if !snapshot {
                    return favorites::favorites_json_locked();
                }
                let body = json::cJSON_CreateObject();
                if body.is_null() || !favorites::append_locked(body, None) {
                    json::cJSON_Delete(body);
                    return std::ptr::null_mut();
                }
                body
            })
        }
    };
    match result {
        Ok(body) if !body.is_null() => response.json(200, body),
        Ok(_) => response.error(503, c"Could not build the response."),
        Err((status, message)) => response.error(status, message),
    }
}
