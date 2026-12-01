use std::ffi::{CStr, c_char, c_int, c_uint, c_void};

use super::json::{self, Json};

pub(super) struct Request(pub(super) *mut Json);
impl Request {
    pub(super) fn parse(body: &CStr) -> Self {
        Self(unsafe { json::cJSON_ParseWithLength(body.as_ptr(), body.to_bytes_with_nul().len()) })
    }

    pub(super) fn scrub(&mut self, key: &CStr) {
        let value = unsafe { json::cJSON_GetStringValue(self.field(key)) };
        if !value.is_null() {
            let len = unsafe { CStr::from_ptr(value) }.count_bytes();
            unsafe { OPENSSL_cleanse(value.cast_mut().cast(), len) };
        }
    }

    pub(super) fn field(&self, key: &CStr) -> *const Json {
        unsafe { json::cJSON_GetObjectItemCaseSensitive(self.0, key.as_ptr()) }
    }

    pub(super) fn text(&self, key: &CStr) -> &CStr {
        unsafe { json::text(self.0, key) }
    }
}
impl Drop for Request {
    fn drop(&mut self) {
        unsafe { json::cJSON_Delete(self.0) };
    }
}

pub(super) struct Response(pub(super) *mut c_void);
impl Response {
    pub(super) fn query(&self, name: &CStr) -> *const c_char {
        unsafe { orbit_http_value(self.0, true, name.as_ptr()) }
    }

    pub(super) fn header(&self, name: &CStr) -> *const c_char {
        unsafe { orbit_http_value(self.0, false, name.as_ptr()) }
    }

    pub(super) fn error(&self, status: c_int, message: &CStr) -> c_int {
        unsafe { orbit_http_error(self.0, status as c_uint, message.as_ptr()) }
    }

    /// The response takes ownership of the artwork through the native cache's release callback.
    pub(super) unsafe fn artwork(&self, data: *mut u8, size: usize, mime: &CStr) -> c_int {
        Body {
            data,
            size,
            owner: data.cast(),
            release: Some(art_response_free),
        }
        .send(self.0, 200, mime, c"no-store", false, false)
    }

    pub(super) fn json(&self, status: c_int, body: *mut Json) -> c_int {
        unsafe { orbit_http_json(self.0, status as c_uint, body) }
    }
}

pub(super) struct Message(pub(super) [c_char; 256]);
impl Message {
    pub(super) fn new() -> Self {
        Self([0; 256])
    }
    pub(super) fn text(&self) -> &CStr {
        unsafe { CStr::from_ptr(self.0.as_ptr()) }
    }
}

unsafe extern "C" {
    fn OPENSSL_cleanse(data: *mut c_void, len: usize);
    fn art_response_free(data: *mut c_void);
    fn orbit_http_value(connection: *mut c_void, query: bool, name: *const c_char)
    -> *const c_char;
    fn orbit_http_buffer(
        connection: *mut c_void,
        status: c_uint,
        data: *const u8,
        size: usize,
        mime: *const c_char,
        cache: *const c_char,
        vary: bool,
        gzip: bool,
        release: Option<unsafe extern "C" fn(*mut c_void)>,
        owner: *mut c_void,
    ) -> c_int;
    fn catalog_view_get(addons: bool, gzip: *mut bool) -> *mut c_void;
    fn catalog_body_size(owner: *const c_void) -> usize;
    fn catalog_body_data(owner: *const c_void) -> *const u8;
    fn catalog_body_release(owner: *mut c_void);
}

struct Body {
    data: *const u8,
    size: usize,
    owner: *mut c_void,
    release: Option<unsafe extern "C" fn(*mut c_void)>,
}

impl Body {
    fn static_bytes(data: *const u8, size: usize) -> Self {
        Self {
            data,
            size,
            owner: std::ptr::null_mut(),
            release: None,
        }
    }

    fn owned_bytes(bytes: Vec<u8>) -> Self {
        unsafe extern "C" fn release(owner: *mut c_void) {
            drop(unsafe { Box::from_raw(owner.cast::<Vec<u8>>()) });
        }
        let (data, size) = (bytes.as_ptr(), bytes.len());
        Self {
            data,
            size,
            owner: Box::into_raw(Box::new(bytes)).cast(),
            release: Some(release),
        }
    }

    fn send(
        self,
        connection: *mut c_void,
        status: c_uint,
        mime: &CStr,
        cache: &CStr,
        vary: bool,
        gzip: bool,
    ) -> c_int {
        // The native response releases an owned body on send or allocation failure.
        unsafe {
            orbit_http_buffer(
                connection,
                status,
                self.data,
                self.size,
                mime.as_ptr(),
                cache.as_ptr(),
                vary,
                gzip,
                self.release,
                self.owner,
            )
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_http_json(
    connection: *mut c_void,
    status: c_uint,
    json: *mut Json,
) -> c_int {
    unsafe extern "C" fn release(owner: *mut c_void) {
        unsafe { json::cJSON_free(owner) };
    }
    let encoded = unsafe { json::cJSON_PrintUnformatted(json) };
    unsafe { json::cJSON_Delete(json) };
    if encoded.is_null() {
        return 0;
    }
    let size = unsafe { CStr::from_ptr(encoded) }.to_bytes().len();
    let body = Body {
        data: encoded.cast(),
        size,
        owner: encoded.cast(),
        release: Some(release),
    };
    body.send(
        connection,
        status,
        c"application/json",
        c"no-store",
        false,
        false,
    )
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_http_error(
    connection: *mut c_void,
    status: c_uint,
    message: *const c_char,
) -> c_int {
    let object = unsafe { json::cJSON_CreateObject() };
    unsafe {
        json::cJSON_AddStringToObject(object, c"error".as_ptr(), message);
        orbit_http_json(connection, status, object)
    }
}

pub(super) const NO_MEMORY: &CStr = c"Orbit is short of memory. Try again shortly.";

unsafe fn accepts_gzip(header: *const c_char) -> bool {
    !header.is_null()
        && super::http::encoding_accepts_gzip(unsafe { CStr::from_ptr(header) }.to_bytes())
}

pub(super) unsafe fn catalog_body(
    connection: *mut c_void,
    header: *const c_char,
    addons: bool,
) -> c_int {
    let mut gzip = unsafe { accepts_gzip(header) };
    let owner = unsafe { catalog_view_get(addons, &mut gzip) };
    if owner.is_null() {
        return Response(connection).error(503, NO_MEMORY);
    }
    let body = Body {
        data: unsafe { catalog_body_data(owner) },
        size: unsafe { catalog_body_size(owner) },
        owner,
        release: Some(catalog_body_release),
    };
    body.send(
        connection,
        200,
        c"application/json",
        c"no-store",
        true,
        gzip,
    )
}

#[repr(C)]
pub(super) struct Asset {
    path: *const c_char,
    mime: *const c_char,
    data: *const u8,
    size: usize,
    gzip: *const u8,
    gzip_size: usize,
    immutable: c_int,
}

fn unpack(asset: &Asset) -> Option<Vec<u8>> {
    if asset.gzip.is_null() {
        return None;
    }
    let compressed = unsafe { std::slice::from_raw_parts(asset.gzip, asset.gzip_size) };
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(asset.size).ok()?;
    bytes.resize(asset.size, 0);
    crate::catalog_wire::inflate(compressed, &mut bytes).ok()?;
    Some(bytes)
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn orbit_http_asset(
    connection: *mut c_void,
    url: *const c_char,
    header: *const c_char,
    assets: *const Asset,
    count: usize,
) -> c_int {
    let url = unsafe { CStr::from_ptr(url) };
    let path = if url == c"/" { c"/index.html" } else { url };
    let assets = unsafe { std::slice::from_raw_parts(assets, count) };
    let Some(asset) = assets
        .iter()
        .find(|asset| unsafe { CStr::from_ptr(asset.path) } == path)
    else {
        return Response(connection).error(404, c"Not found.");
    };
    let vary = !asset.gzip.is_null();
    let gzip = vary && unsafe { accepts_gzip(header) };
    let body = if gzip {
        Body::static_bytes(asset.gzip, asset.gzip_size)
    } else if !asset.data.is_null() {
        Body::static_bytes(asset.data, asset.size)
    } else if let Some(bytes) = unpack(asset) {
        Body::owned_bytes(bytes)
    } else {
        return Response(connection).error(503, NO_MEMORY);
    };
    let cache = if asset.immutable != 0 {
        c"public, max-age=31536000, immutable"
    } else {
        c"no-store"
    };
    body.send(
        connection,
        200,
        unsafe { CStr::from_ptr(asset.mime) },
        cache,
        vary,
        gzip,
    )
}
