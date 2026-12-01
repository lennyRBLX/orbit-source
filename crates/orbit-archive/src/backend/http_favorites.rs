use std::ffi::c_int;

use super::{
    favorites,
    http_response::{Request, Response},
    state_lock::OrbitLock,
};

pub(super) fn endpoint(response: &Response, get: bool, input: &Request) -> c_int {
    let result = {
        let _state = OrbitLock::acquire();
        unsafe {
            if get {
                Ok(())
            } else {
                favorites::change(input.0)
            }
            .map(|()| favorites::favorites_json_locked())
        }
    };
    match result {
        Ok(body) if !body.is_null() => response.json(200, body),
        Ok(_) => response.error(503, c"Could not build the response."),
        Err((status, message)) => response.error(status, message),
    }
}
