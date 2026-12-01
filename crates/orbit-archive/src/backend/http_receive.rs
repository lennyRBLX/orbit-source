use std::ffi::{CStr, c_int, c_void};

use sha2::{Digest, Sha256};

use super::{
    http_response::{Request, Response},
    json,
    receive_disk::hex_digest,
    receive_state, receive_worker,
    text::lower_hex,
};

unsafe extern "C" {
    fn orbit_http_authorized(connection: *mut c_void) -> bool;

}

fn owner(
    authorization: &CStr,
    previous: Option<&CStr>,
) -> Result<[u8; 65], (c_int, &'static CStr)> {
    // The current pairing has already been authenticated. A client can retain
    // its former receiver identity by presenting its old pairing secret too.
    let token = if let Some(previous) = previous {
        let proof = previous.to_bytes();
        if !lower_hex(proof, 64) {
            return Err((400, c"Invalid previous pairing proof."));
        }
        proof
    } else {
        authorization
            .to_bytes()
            .strip_prefix(b"Bearer ")
            .filter(|token| token.len() == 64)
            .ok_or((503, c"Could not identify the paired client."))?
    };
    Ok(hex_digest(Sha256::digest(token).into()))
}

pub(super) unsafe fn endpoint(
    response: &Response,
    path: &[u8],
    get: bool,
    body: *mut *mut u8,
    size: usize,
) -> c_int {
    if !unsafe { orbit_http_authorized(response.0) } {
        return response.error(401, c"Pair this device first.");
    }
    let authorization = unsafe { CStr::from_ptr(response.header(c"Authorization")) };
    let previous = response.header(c"X-Orbit-Previous-Pairing");
    let previous = (!previous.is_null()).then(|| unsafe { CStr::from_ptr(previous) });
    let owner_bytes = match owner(authorization, previous) {
        Ok(owner) => owner,
        Err((code, message)) => return response.error(code, message),
    };
    let owner = CStr::from_bytes_with_nul(&owner_bytes).expect("hex receiver identity");
    if get {
        return if path.is_empty() {
            response.json(200, receive_state::status(owner))
        } else {
            response.error(405, c"Method not supported.")
        };
    }

    let code = if path == b"/chunk" {
        match unsafe {
            receive_worker::submit(
                response.header(c"X-Orbit-Transfer"),
                response.header(c"X-Orbit-Offset"),
                response.header(c"X-Orbit-SHA256"),
                body,
                size,
                owner,
            )
        } {
            Ok(()) => 202,
            Err((code, message)) => return response.error(code, message),
        }
    } else {
        let request = Request::parse(unsafe { CStr::from_ptr((*body).cast()) });
        if unsafe { json::cJSON_IsObject(request.0) } == 0 {
            return response.error(400, c"Invalid receiver request.");
        }
        match path {
            b"/recover" => match receive_state::recover(&request, owner) {
                Ok(Some(reply)) => return response.json(200, reply),
                Ok(None) => 200,
                Err((code, message)) => return response.error(code, message),
            },
            b"/bundle" => match receive_state::actions::bundle(&request, owner) {
                Ok(code) => code,
                Err((code, message)) => return response.error(code, message),
            },
            b"" | b"/resume" | b"/finish" | b"/cancel" | b"/abandon" => {
                match receive_state::actions::command(path, &request, owner) {
                    Ok(code) => code,
                    Err((code, message)) => return response.error(code, message),
                }
            }
            _ => return response.error(400, c"Invalid receiver request."),
        }
    };
    response.json(code, receive_state::status(owner))
}
