use std::ffi::{CStr, CString, c_char, c_int, c_long, c_uint, c_void};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, Ordering};

use super::{
    provider_network::{
        debrid_transfer_url_allowed, direct_http_url, provider_open_socket,
        provider_transfer_url_allowed, remote_https_url,
    },
    release::{Release, set, text},
    remote_url::remote_archive_url,
    transfer_http::{
        Response, orbit_transfer_body, orbit_transfer_header, orbit_transfer_prerequisite,
        orbit_transfer_progress,
    },
};

type Transfer = c_void;
type DataCallback = unsafe extern "C" fn(*mut c_char, usize, usize, *mut c_void) -> usize;
type ProgressCallback = unsafe extern "C" fn(*mut c_void, i64, i64, i64, i64) -> c_int;
type SocketCallback =
    unsafe extern "C" fn(*mut c_void, c_int, *const super::provider_network::CurlAddress) -> c_int;
type PrerequisiteCallback =
    unsafe extern "C" fn(*mut c_void, *mut c_char, *mut c_char, c_int, c_int) -> c_int;

/// Bounded storage for ordinary HTTP response bodies.
pub(super) struct ResponseBody {
    bytes: Vec<u8>,
    limit: usize,
}

impl ResponseBody {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            limit,
        }
    }

    /// For a nonempty chunk, libcurl must provide readable data for the duration of this call.
    pub(super) unsafe fn collect(
        &mut self,
        data: *const c_char,
        size: usize,
        count: usize,
    ) -> Option<usize> {
        let length = size.checked_mul(count)?;
        if length == 0 {
            return Some(0);
        }
        let needed = self.bytes.len().checked_add(length)?;
        if needed > self.limit {
            return None;
        }
        let capacity = self.bytes.capacity();
        let needed_with_nul = needed.checked_add(1)?;
        if needed_with_nul > capacity {
            let desired = capacity
                .saturating_mul(2)
                .max(needed_with_nul)
                .min(self.limit.saturating_add(1));
            self.bytes
                .try_reserve_exact(desired - self.bytes.len())
                .ok()?;
        }
        self.bytes
            .extend_from_slice(unsafe { std::slice::from_raw_parts(data.cast(), length) });
        Some(length)
    }

    pub(super) fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    pub(super) fn into_nul_terminated(mut self) -> Option<Vec<u8>> {
        self.bytes.try_reserve_exact(1).ok()?;
        self.bytes.push(0);
        Some(self.bytes)
    }
}

// Stable libcurl option numbers, including the type encoded in the option ID.
#[repr(u32)]
#[derive(Clone, Copy)]
enum Opt {
    WriteData = 10_001,
    Url = 10_002,
    Proxy = 10_004,
    Range = 10_007,
    WriteFunction = 20_011,
    Timeout = 13,
    PostFields = 10_015,
    Referer = 10_016,
    UserAgent = 10_018,
    LowSpeedLimit = 19,
    LowSpeedTime = 20,
    HttpHeader = 10_023,
    HeaderData = 10_029,
    CookieFile = 10_031,
    NoProgress = 43,
    PostFieldSize = 60,
    NoBody = 44,
    FollowLocation = 52,
    ProgressData = 10_057,
    VerifyPeer = 64,
    MaxRedirects = 68,
    MaxConnects = 71,
    ConnectTimeout = 78,
    HeaderFunction = 20_079,
    HttpVersion = 84,
    VerifyHost = 81,
    BufferSize = 98,
    NoSignal = 99,
    AcceptEncoding = 10_102,
    HttpAuth = 107,
    MaxFileSizeLarge = 30_117,
    CookieList = 10_135,
    SocketFunction = 20_148,
    SocketData = 10_149,
    TimeoutMs = 155,
    ConnectTimeoutMs = 156,
    OpenSocket = 20_163,
    OpenSocketData = 10_164,
    Username = 10_173,
    Password = 10_174,
    ProgressFunction = 20_219,
    DisallowUsername = 278,
    TrustBlob = 40_309,
    PrerequisiteFunction = 20_312,
    PrerequisiteData = 10_313,
    Protocols = 10_318,
    Share = 10_100,
    RedirectProtocols = 10_319,
}

const EFFECTIVE_URL: c_uint = 0x10_0001;
const RESPONSE_CODE: c_uint = 0x20_0002;
const CONTENT_LENGTH: c_uint = 0x60_000f;
const COOKIE_LIST: c_uint = 0x40_001c;

#[repr(C)]
struct CurlBlob {
    data: *mut c_void,
    size: usize,
    flags: c_uint,
}

#[repr(C)]
struct CurlHeader {
    name: *const c_char,
    value: *const c_char,
    amount: usize,
    index: usize,
    origin: c_uint,
    anchor: *mut c_void,
}

#[repr(C)]
pub(super) struct RequestInput {
    pub(super) release: *const Release,
    pub(super) response: *mut Response,
    pub(super) direct: *const c_char,
    pub(super) handle: *mut *mut c_void,
    pub(super) via_direct: *mut bool,
    pub(super) agent: *const c_char,
    pub(super) viking_agent: *const c_char,
    pub(super) deadline: f64,
    pub(super) buffer: c_long,
    pub(super) torbox: bool,
    pub(super) probe: bool,
    pub(super) child: bool,
    pub(super) use_socket_callback: bool,
    pub(super) allow_test_http: bool,
}

#[repr(C)]
pub(super) struct SocketInput {
    pub(super) requested: c_long,
    pub(super) before: *mut c_int,
    pub(super) after: *mut c_int,
    pub(super) error: *mut c_int,
}

// The payload links libcurl from C; host tests that open real local connections need it here.
#[cfg_attr(test, link(name = "curl"))]
unsafe extern "C" {
    fn curl_easy_init() -> *mut c_void;
    fn curl_easy_getinfo(handle: *mut c_void, info: c_uint, ...) -> c_uint;
    fn curl_easy_setopt(handle: *mut c_void, option: Opt, ...) -> c_uint;
    fn curl_easy_header(
        handle: *mut c_void,
        name: *const c_char,
        index: usize,
        origin: c_uint,
        request: c_int,
        header: *mut *const CurlHeader,
    ) -> c_uint;
    fn curl_easy_perform(handle: *mut c_void) -> c_uint;
    fn curl_easy_cleanup(handle: *mut c_void);
    fn curl_easy_reset(handle: *mut c_void);
    fn curl_easy_strerror(code: c_uint) -> *const c_char;
    fn curl_slist_append(head: *mut c_void, value: *const c_char) -> *mut c_void;
    fn curl_slist_free_all(head: *mut c_void);
    static orbit_ca_blob: CurlBlob;
    fn orbit_transfer_request_input(transfer: *const Transfer) -> RequestInput;
    fn orbit_transfer_socket_input(transfer: *mut Transfer) -> SocketInput;
    fn orbit_transfer_clock() -> f64;
    fn archive_account_apply(handle: *mut c_void) -> bool;
    fn provider_browser_source(source: *const c_char) -> bool;
    fn link_url_allowed(url: *const c_char) -> bool;
}

#[derive(Clone, Copy)]
enum Route {
    Torbox,
    Direct,
    Link,
    Remote,
    Provider,
}

impl Route {
    fn new(release: &Release, torbox: bool) -> Self {
        if torbox {
            return Self::Torbox;
        }
        match text(&release.source).to_bytes() {
            b"direct-url" => Self::Direct,
            b"link" => Self::Link,
            b"remote" => Self::Remote,
            _ => Self::Provider,
        }
    }

    fn guarded(self, release: &Release) -> bool {
        !matches!(self, Self::Provider)
            || unsafe { provider_browser_source(release.source.as_ptr()) }
    }

    unsafe fn allows(self, url: *const c_char) -> bool {
        unsafe {
            match self {
                Self::Torbox => debrid_transfer_url_allowed(url),
                Self::Direct => direct_http_url(url),
                Self::Link => link_url_allowed(url),
                Self::Remote => remote_https_url(url),
                Self::Provider => provider_transfer_url_allowed(url),
            }
        }
    }

    fn protocols(self, url: &CStr, allow_test_http: bool) -> &'static CStr {
        let http = url
            .to_bytes()
            .get(..7)
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case(b"http://"));
        if allow_test_http || (matches!(self, Self::Direct) && http) {
            c"http,https"
        } else {
            c"https"
        }
    }
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn orbit_transfer_guarded(
    release: *const Release,
    torbox: bool,
) -> bool {
    let release = unsafe { &*release };
    Route::new(release, torbox).guarded(release)
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn orbit_transfer_address_allowed(
    transfer: *const Transfer,
    url: *const c_char,
) -> bool {
    let input = unsafe { orbit_transfer_request_input(transfer) };
    unsafe { Route::new(&*input.release, input.torbox).allows(url) }
}

pub(super) struct Easy(NonNull<c_void>);

impl Drop for Easy {
    fn drop(&mut self) {
        unsafe { curl_easy_cleanup(self.0.as_ptr()) };
    }
}

impl Easy {
    /// A handle that fetches `url` with no job (tests).
    #[cfg(test)]
    pub(super) fn plain(url: &CStr) -> Option<Self> {
        let easy = Self::unconfigured()?;
        string(easy.ptr(), Opt::Url, url.as_ptr());
        long(easy.ptr(), Opt::NoSignal, 1);
        long(easy.ptr(), Opt::NoProgress, 0);
        Some(easy)
    }

    pub(super) fn unconfigured() -> Option<Self> {
        NonNull::new(unsafe { curl_easy_init() }).map(Self)
    }

    pub(super) fn catalogue(
        protocols: &CStr,
        agent: &CStr,
        collect: DataCallback,
        header: DataCallback,
        progress: unsafe extern "C" fn(*mut c_void, i64, i64, i64, i64) -> c_int,
    ) -> Option<Self> {
        let easy = Self(NonNull::new(unsafe { curl_easy_init() })?);
        let handle = easy.ptr();
        for (option, value) in [
            (Opt::Protocols, protocols),
            (Opt::Proxy, c""),
            (Opt::UserAgent, agent),
        ] {
            string(handle, option, value.as_ptr());
        }
        secure(handle, Pool::Other);
        for (option, value) in [
            (Opt::FollowLocation, 0),
            (Opt::ConnectTimeout, 8),
            (Opt::Timeout, 30),
            (Opt::NoProgress, 0),
        ] {
            long(handle, option, value);
        }
        unsafe {
            curl_easy_setopt(handle, Opt::WriteFunction, collect);
            curl_easy_setopt(handle, Opt::HeaderFunction, header);
            curl_easy_setopt(handle, Opt::ProgressFunction, progress);
        }
        Some(easy)
    }

    /// The request callbacks may use the context until this synchronous fetch returns.
    pub(super) unsafe fn catalogue_fetch(
        &self,
        url: &CStr,
        limit: i64,
        context: *mut c_void,
    ) -> (bool, c_long) {
        let handle = self.ptr();
        string(handle, Opt::Url, url.as_ptr());
        unsafe { curl_easy_setopt(handle, Opt::MaxFileSizeLarge, limit) };
        pointer(handle, Opt::WriteData, context);
        pointer(handle, Opt::HeaderData, context);
        (self.perform() == 0, self.status())
    }
}

pub(super) struct Headers(pub(super) *mut c_void);

impl Headers {
    /// The previous request has finished. Clear its conditions even if
    /// this response supplies no validator or allocating a new list fails.
    pub(super) fn replace_validator(&mut self, etag: &CStr, modified: &CStr) -> bool {
        *self = Self(ptr::null_mut());
        let (name, value) = if !etag.is_empty() {
            (b"If-Match: ".as_slice(), etag)
        } else if !modified.is_empty() {
            (b"If-Unmodified-Since: ".as_slice(), modified)
        } else {
            return true;
        };
        let header = std::ffi::CString::new([name, value.to_bytes()].concat()).expect("C string");
        self.append(&header).is_some()
    }

    pub(super) fn new(lines: &[&CStr]) -> Option<Self> {
        let mut headers = Self(ptr::null_mut());
        for line in lines {
            headers.append(line)?;
        }
        Some(headers)
    }

    fn append(&mut self, line: &CStr) -> Option<()> {
        let head = NonNull::new(unsafe { curl_slist_append(self.0, line.as_ptr()) })?;
        self.0 = head.as_ptr();
        Some(())
    }
}

impl Drop for Headers {
    fn drop(&mut self) {
        unsafe { curl_slist_free_all(self.0) };
    }
}

/// Reuses one account-scoped curl connection and resets its request options
/// before releasing the buffers and callbacks.
pub(super) struct AccountRequest<'a> {
    pub(super) url: &'a CStr,
    pub(super) protocols: &'a CStr,
    pub(super) agent: &'a CStr,
    pub(super) authorization: Option<&'a CStr>,
    pub(super) post: Option<&'a CStr>,
    pub(super) connect_timeout: c_long,
    pub(super) timeout: c_long,
}

pub(super) struct AccountCallbacks {
    pub(super) collect: DataCallback,
    pub(super) header: DataCallback,
    pub(super) progress: ProgressCallback,
}

struct AccountHeaders(Headers);

impl Drop for AccountHeaders {
    fn drop(&mut self) {
        let mut entry = self.0.0.cast::<CurlList>();
        while let Some(line) = unsafe { entry.as_ref() } {
            unsafe {
                let len = CStr::from_ptr(line.data).count_bytes();
                let bytes = std::slice::from_raw_parts_mut(line.data.cast::<u8>(), len);
                super::private_state::scrub(bytes);
            }
            entry = line.next;
        }
    }
}

/// The account worker owns the handle exclusively. The callback context and
/// borrowed strings must remain valid until this synchronous request returns.
pub(super) unsafe fn account_fetch(
    handle: *mut c_void,
    options: AccountRequest<'_>,
    callbacks: AccountCallbacks,
    context: *mut c_void,
) -> Option<(bool, c_long)> {
    let mut headers = AccountHeaders(Headers::new(&[c"Accept: application/json"])?);
    let _reset = BorrowedProviderHandle(NonNull::new(handle)?);
    if let Some(authorization) = options.authorization {
        headers.0.append(authorization)?;
    }
    if let Some(post) = options.post
        && unsafe { curl_easy_setopt(handle, Opt::PostFields, post.as_ptr()) } != 0
    {
        return None;
    }
    for (option, value) in [
        (Opt::Url, options.url),
        (Opt::Protocols, options.protocols),
        (Opt::Proxy, c""),
        (Opt::UserAgent, options.agent),
    ] {
        string(handle, option, value.as_ptr());
    }
    secure(handle, Pool::Public);
    for (option, value) in [
        (Opt::FollowLocation, 0),
        (Opt::ConnectTimeout, options.connect_timeout),
        (Opt::Timeout, options.timeout),
        (Opt::NoProgress, 0),
    ] {
        long(handle, option, value);
    }
    unsafe {
        curl_easy_setopt(
            handle,
            Opt::OpenSocket,
            provider_open_socket as SocketCallback,
        );
        curl_easy_setopt(handle, Opt::WriteFunction, callbacks.collect);
        curl_easy_setopt(handle, Opt::HeaderFunction, callbacks.header);
        curl_easy_setopt(handle, Opt::ProgressFunction, callbacks.progress);
    }
    pointer(handle, Opt::HttpHeader, headers.0.0);
    for option in [Opt::WriteData, Opt::HeaderData, Opt::ProgressData] {
        pointer(handle, option, context);
    }
    let ok = unsafe { curl_easy_perform(handle) } == 0;
    let mut status: c_long = 0;
    unsafe { curl_easy_getinfo(handle, RESPONSE_CODE, ptr::from_mut(&mut status)) };
    Some((ok, status))
}

/// Configure one provider request. The caller retains the form and callback
/// state until the synchronous request and handle reset are complete.
pub(super) struct ProviderRequest<'a> {
    pub(super) url: &'a CStr,
    pub(super) protocols: &'a CStr,
    pub(super) agent: &'a CStr,
    pub(super) headers: Option<&'a CStr>,
    pub(super) post: Option<&'a CStr>,
    pub(super) referer: Option<&'a CStr>,
    pub(super) range: Option<&'a CStr>,
    pub(super) timeout: c_long,
    pub(super) decompress: bool,
    pub(super) archive_session: bool,
    pub(super) http1: bool,
}

struct BorrowedProviderHandle(NonNull<c_void>);

impl Drop for BorrowedProviderHandle {
    fn drop(&mut self) {
        // Reset per-request options and callback pointers but retain scoped cookies.
        unsafe { curl_easy_reset(self.0.as_ptr()) };
    }
}

enum ProviderHandle {
    Owned(Easy),
    Session(BorrowedProviderHandle),
}

pub(super) struct ProviderCurl {
    handle: ProviderHandle,
    headers: Headers,
}

impl ProviderCurl {
    /// A borrowed handle must be an exclusive native PSPKG session. The option
    /// strings and callback context must remain live through the fetch and reset.
    pub(super) unsafe fn new(session: *mut c_void, options: ProviderRequest<'_>) -> Option<Self> {
        let pspkg = !session.is_null();
        let handle = if let Some(session) = NonNull::new(session) {
            ProviderHandle::Session(BorrowedProviderHandle(session))
        } else {
            ProviderHandle::Owned(Easy::unconfigured()?)
        };
        let mut headers = Headers(ptr::null_mut());
        if options.post.is_some() {
            if pspkg {
                // download.php's resolve call, as the page's own fetch() sends it.
                for header in [
                    c"Content-Type: application/x-www-form-urlencoded",
                    c"Accept: */*",
                    c"Accept-Language: en-US,en;q=0.9",
                    c"Origin: https://pspkg.com",
                    c"Sec-Fetch-Site: same-origin",
                    c"Sec-Fetch-Mode: cors",
                    c"Sec-Fetch-Dest: empty",
                ] {
                    headers.append(header)?;
                }
            } else {
                headers
                    .append(c"Content-Type: application/x-www-form-urlencoded; charset=UTF-8")?;
                headers.append(c"Accept: application/json")?;
            }
        } else if pspkg {
            // PSPKG pages, download.php included, are opened as browser navigations;
            // PSPKG sends scripted (non-navigation) loads back to the listing.
            for header in [
                c"Accept: text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
                c"Accept-Language: en-US,en;q=0.9",
                c"Sec-Fetch-Site: same-origin",
                c"Sec-Fetch-Mode: navigate",
                c"Sec-Fetch-Dest: document",
            ] {
                headers.append(header)?;
            }
        } else if let Some(token) = options.headers {
            headers.append(token)?;
        }
        let curl = Self { handle, headers };
        let handle = curl.ptr();
        // Keep cookies across this request's own redirects. Some providers set
        // the file on the page and redirect to a shared route (FileKeeper sends
        // /<code> to /download with a file_code cookie); without the cookie that
        // route answers 404. An owned handle is new for each request, so nothing
        // carries over between requests; a PSPKG session keeps its cookies.
        unsafe { enable_cookie_engine(handle) };
        for (option, value) in [
            (Opt::Url, options.url),
            (Opt::Protocols, options.protocols),
            (Opt::RedirectProtocols, options.protocols),
            (Opt::Proxy, c""),
            (Opt::UserAgent, options.agent),
        ] {
            string(handle, option, value.as_ptr());
        }
        // `fetch` limits its sockets to public addresses.
        secure(handle, Pool::Public);
        for (option, value) in [
            (
                Opt::FollowLocation,
                c_long::from(!pspkg && options.headers.is_none() && options.post.is_none()),
            ),
            (Opt::MaxRedirects, 3),
            (Opt::ConnectTimeout, 6),
            (Opt::Timeout, options.timeout),
            (Opt::NoProgress, 0),
        ] {
            long(handle, option, value);
        }
        if options.http1 {
            long(handle, Opt::HttpVersion, 2); // CURL_HTTP_VERSION_1_1
        }
        if options.decompress {
            string(handle, Opt::AcceptEncoding, c"".as_ptr());
        }
        if !curl.headers.0.is_null() {
            pointer(handle, Opt::HttpHeader, curl.headers.0);
        }
        for (option, value) in [
            (Opt::PostFields, options.post),
            (Opt::Referer, options.referer),
            (Opt::Range, options.range),
        ] {
            if let Some(value) = value {
                string(handle, option, value.as_ptr());
            }
        }
        if options.archive_session {
            unsafe { archive_account_apply(handle) };
        }
        Some(curl)
    }

    pub(super) fn ptr(&self) -> *mut c_void {
        match &self.handle {
            ProviderHandle::Owned(easy) => easy.ptr(),
            ProviderHandle::Session(session) => session.0.as_ptr(),
        }
    }

    pub(super) unsafe fn fetch(&mut self, input: &mut super::remote_capture::Input<'_>) -> c_uint {
        use super::remote_capture as capture;
        let context = ptr::from_mut(input).cast();
        let handle = self.ptr();
        unsafe {
            curl_easy_setopt(
                handle,
                Opt::OpenSocket,
                capture::orbit_remote_capture_socket as SocketCallback,
            );
            curl_easy_setopt(
                handle,
                Opt::PrerequisiteFunction,
                capture::orbit_remote_capture_prerequisite as PrerequisiteCallback,
            );
            curl_easy_setopt(
                handle,
                Opt::WriteFunction,
                capture::orbit_remote_capture_body as DataCallback,
            );
            curl_easy_setopt(
                handle,
                Opt::HeaderFunction,
                capture::orbit_remote_capture_header as DataCallback,
            );
            curl_easy_setopt(
                handle,
                Opt::ProgressFunction,
                capture::orbit_remote_capture_progress as ProgressCallback,
            );
        }
        for option in [
            Opt::OpenSocketData,
            Opt::PrerequisiteData,
            Opt::WriteData,
            Opt::HeaderData,
            Opt::ProgressData,
        ] {
            pointer(handle, option, context);
        }
        unsafe { curl_easy_perform(handle) }
    }

    pub(super) fn effective(&self) -> Option<&CStr> {
        let address = effective(self.ptr());
        (!address.is_null()).then(|| unsafe { CStr::from_ptr(address) })
    }

    pub(super) fn status(&self) -> c_long {
        let mut status: c_long = 0;
        unsafe { curl_easy_getinfo(self.ptr(), RESPONSE_CODE, &mut status as *mut c_long) };
        status
    }

    pub(super) fn content_length(&self) -> Option<i64> {
        let mut length: i64 = -1;
        let result =
            unsafe { curl_easy_getinfo(self.ptr(), CONTENT_LENGTH, &mut length as *mut i64) };
        (result == 0).then_some(length)
    }

    pub(super) fn header(&mut self, name: &CStr) -> Option<&CStr> {
        let mut header: *const CurlHeader = ptr::null();
        let result = unsafe { curl_easy_header(self.ptr(), name.as_ptr(), 0, 1, -1, &mut header) };
        if result != 0 {
            return None;
        }
        let header = unsafe { header.as_ref()? };
        (!header.value.is_null()).then(|| unsafe { CStr::from_ptr(header.value) })
    }
}

fn fixed_request(url: &CStr, protocols: &CStr, agent: &CStr, pool: Pool) -> Option<Easy> {
    let easy = Easy::unconfigured()?;
    configure_fixed(&easy, url, protocols, agent, pool);
    Some(easy)
}

fn configure_fixed(easy: &Easy, url: &CStr, protocols: &CStr, agent: &CStr, pool: Pool) {
    let handle = easy.ptr();
    secure(handle, pool);
    for (option, value) in [
        (Opt::Url, url),
        (Opt::Protocols, protocols),
        (Opt::Proxy, c""),
        (Opt::UserAgent, agent),
    ] {
        string(handle, option, value.as_ptr());
    }
    for (option, value) in [
        (Opt::FollowLocation, 0),
        (Opt::ConnectTimeout, 5),
        (Opt::Timeout, 7),
    ] {
        long(handle, option, value);
    }
}

/// The collector and context must be valid while libcurl runs the request.
pub(super) unsafe fn public_feed_request(
    url: &CStr,
    protocols: &CStr,
    agent: &CStr,
    collect: DataCallback,
    context: *mut c_void,
) -> c_long {
    let Some(easy) = Easy::unconfigured() else {
        return 0;
    };
    let handle = easy.ptr();
    secure(handle, Pool::Other);
    let strings = [
        (Opt::Url, url),
        (Opt::Protocols, protocols),
        (Opt::UserAgent, agent),
    ];
    let settings = [
        (Opt::FollowLocation, 0),
        (Opt::ConnectTimeout, 3),
        (Opt::Timeout, 6),
    ];
    if strings
        .into_iter()
        .all(|(option, value)| unsafe { curl_easy_setopt(handle, option, value.as_ptr()) == 0 })
        && settings.into_iter().all(|(option, value)| unsafe {
            curl_easy_setopt(handle, option, c_long::from(value)) == 0
        })
        && unsafe {
            curl_easy_setopt(handle, Opt::WriteFunction, collect) == 0
                && curl_easy_setopt(handle, Opt::WriteData, context) == 0
        }
        && easy.perform() == 0
    {
        easy.status()
    } else {
        0
    }
}

/// The collector and context must be valid while libcurl runs the request.
pub(super) unsafe fn archive_request(
    url: &CStr,
    protocols: &CStr,
    agent: &CStr,
    form: Option<&CStr>,
    collect: DataCallback,
    context: *mut c_void,
) -> c_long {
    let Some(headers) = Headers::new(&[c"Accept: application/json"]) else {
        return 0;
    };
    let Some(easy) = fixed_request(url, protocols, agent, Pool::Public) else {
        return 0;
    };
    let handle = easy.ptr();
    pointer(handle, Opt::HttpHeader, headers.0);
    pointer(handle, Opt::WriteData, context);
    if let Some(form) = form {
        string(handle, Opt::PostFields, form.as_ptr());
    }
    let open: unsafe extern "C" fn(
        *mut c_void,
        c_int,
        *const super::provider_network::CurlAddress,
    ) -> c_int = provider_open_socket;
    unsafe {
        curl_easy_setopt(handle, Opt::OpenSocket, open);
        curl_easy_setopt(handle, Opt::WriteFunction, collect);
    }
    if easy.perform() == 0 {
        easy.status()
    } else {
        0
    }
}

/// The callbacks and their context must remain valid while libcurl runs the request.
pub(super) unsafe fn update_request(
    url: &CStr,
    protocols: &CStr,
    agent: &CStr,
    collect: DataCallback,
    header: DataCallback,
    context: *mut c_void,
    cancel: &AtomicBool,
) -> Option<(c_uint, c_long)> {
    let easy = Easy::unconfigured()?;
    let handle = easy.ptr();
    secure(handle, Pool::Other);
    for (option, value) in [
        (Opt::Url, url),
        (Opt::Protocols, protocols),
        (Opt::UserAgent, agent),
    ] {
        string(handle, option, value.as_ptr());
    }
    for (option, value) in [
        (Opt::ConnectTimeout, 10),
        (Opt::Timeout, 180),
        (Opt::LowSpeedLimit, 1024),
        (Opt::LowSpeedTime, 30),
    ] {
        long(handle, option, value);
    }
    unsafe {
        curl_easy_setopt(handle, Opt::WriteFunction, collect);
        curl_easy_setopt(handle, Opt::HeaderFunction, header);
    }
    pointer(handle, Opt::WriteData, context);
    pointer(handle, Opt::HeaderData, context);
    cancel_with(handle, cancel);
    Some((easy.perform(), easy.status()))
}

fn cancel_with(handle: *mut c_void, cancel: &AtomicBool) {
    type Progress = unsafe extern "C" fn(*mut c_void, i64, i64, i64, i64) -> c_int;
    unsafe extern "C" fn progress(flag: *mut c_void, _: i64, _: i64, _: i64, _: i64) -> c_int {
        c_int::from(unsafe { &*flag.cast::<AtomicBool>() }.load(Ordering::SeqCst))
    }
    long(handle, Opt::NoProgress, 0);
    pointer(
        handle,
        Opt::ProgressData,
        ptr::from_ref(cancel).cast_mut().cast(),
    );
    unsafe { curl_easy_setopt(handle, Opt::ProgressFunction, progress as Progress) };
}

/// The caller owns the curl handle and provides a scoped Netscape cookie record.
pub(super) unsafe fn cookie_record(handle: *mut c_void, record: &CStr) -> bool {
    unsafe { curl_easy_setopt(handle, Opt::CookieList, record.as_ptr()) == 0 }
}

/// The caller owns the curl handle. An empty filename enables curl's cookie engine.
pub(super) unsafe fn enable_cookie_engine(handle: *mut c_void) -> bool {
    unsafe { curl_easy_setopt(handle, Opt::CookieFile, c"".as_ptr()) == 0 }
}

#[repr(C)]
struct CurlList {
    data: *mut c_char,
    next: *mut CurlList,
}

/// Copies scoped Netscape records between two live handles and cleanses the temporary list.
pub(super) unsafe fn copy_scoped_cookies(source: &Easy, target: *mut c_void) -> bool {
    unsafe extern "C" {
        fn OPENSSL_cleanse(data: *mut c_void, size: usize);
    }

    let mut list: *mut CurlList = ptr::null_mut();
    let mut ok = unsafe {
        curl_easy_getinfo(source.ptr(), COOKIE_LIST, ptr::from_mut(&mut list)) == 0
            && enable_cookie_engine(target)
    };
    let mut line = list;
    while let Some(cookie) = unsafe { line.as_ref() } {
        let record = unsafe { CStr::from_ptr(cookie.data) };
        if ok {
            ok = unsafe { cookie_record(target, record) };
        }
        unsafe { OPENSSL_cleanse(cookie.data.cast(), record.count_bytes()) };
        line = cookie.next;
    }
    unsafe { curl_slist_free_all(list.cast()) };
    ok
}

pub(super) struct PageCallbacks {
    pub(super) header: DataCallback,
    pub(super) body: DataCallback,
    pub(super) progress: unsafe extern "C" fn(*mut c_void, i64, i64, i64, i64) -> c_int,
}

/// Owned by one serial worker. A failed send retires the connection without
/// repeating the request. Keys are the local service port or sender revision.
#[derive(Default)]
pub(super) struct WorkerHandle<K> {
    current: Option<(K, Easy)>,
}

impl<K: Eq> WorkerHandle<K> {
    pub(super) fn retire(&mut self) {
        self.current = None;
    }

    // The send operation resets options before its borrowed request data expires.
    pub(super) fn send<T>(&mut self, key: K, send: impl FnOnce(&Easy) -> (T, bool)) -> Option<T> {
        if self.current.as_ref().is_none_or(|(old, _)| *old != key) {
            self.retire();
            self.current = Some((key, Easy::unconfigured()?));
        }
        let (value, reusable) = send(&self.current.as_ref()?.1);
        if !reusable {
            self.retire();
        }
        Some(value)
    }
}

fn perform_and_reset(handle: *mut c_void) -> (c_uint, c_long) {
    let result = unsafe { curl_easy_perform(handle) };
    let status = response_status(handle);
    unsafe { curl_easy_reset(handle) };
    (result, status)
}

pub(super) fn post_notification(
    easy: &Easy,
    url: &CStr,
    message: &CStr,
    agent: &CStr,
    headers: &[&CStr],
    credentials: Option<(&CStr, &CStr)>,
    cancel: Option<&AtomicBool>,
) -> c_long {
    unsafe extern "C" fn discard(_: *mut c_char, a: usize, b: usize, _: *mut c_void) -> usize {
        a.checked_mul(b).unwrap_or(0)
    }
    let Some(headers) = Headers::new(headers) else {
        return 0;
    };
    // ntfy servers may be on the LAN: nothing shared.
    configure_fixed(easy, url, c"http,https", agent, Pool::Local);
    let handle = easy.ptr();
    string(handle, Opt::PostFields, message.as_ptr());
    unsafe { curl_easy_setopt(handle, Opt::WriteFunction, discard as DataCallback) };
    pointer(handle, Opt::HttpHeader, headers.0);
    if let Some((username, password)) = credentials {
        long(handle, Opt::HttpAuth, 1); // CURLAUTH_BASIC
        string(handle, Opt::Username, username.as_ptr());
        string(handle, Opt::Password, password.as_ptr());
    }
    if let Some(cancel) = cancel {
        cancel_with(handle, cancel);
    }
    let (code, status) = perform_and_reset(handle);
    if code == 0 { status } else { 0 }
}

pub(super) struct LoopbackPost<'a> {
    pub(super) url: &'a CStr,
    pub(super) body: *const c_char,
    pub(super) bytes: usize,
    pub(super) timeout_ms: c_long,
}

/// The handle is borrowed exclusively and the body and callback context must
/// remain valid until the request and reset complete.
pub(super) unsafe fn loopback_post(
    handle: *mut c_void,
    request: LoopbackPost<'_>,
    collect: DataCallback,
    progress: ProgressCallback,
    context: *mut c_void,
) -> (c_uint, c_long) {
    let content = if request.bytes == 0 {
        c"Content-Type: application/json"
    } else {
        c"Content-Type: application/octet-stream"
    };
    let headers = Headers::new(&[content]);
    string(handle, Opt::Url, request.url.as_ptr());
    string(handle, Opt::PostFields, request.body);
    if request.bytes != 0 {
        long(handle, Opt::PostFieldSize, request.bytes as c_long);
    }
    pointer(
        handle,
        Opt::HttpHeader,
        headers
            .as_ref()
            .map_or(ptr::null_mut(), |headers| headers.0),
    );
    string(handle, Opt::Proxy, c"".as_ptr());
    string(handle, Opt::Protocols, c"http".as_ptr());
    for (option, value) in [
        (Opt::FollowLocation, 0),
        (Opt::NoSignal, 1),
        (Opt::ConnectTimeoutMs, 750),
        (Opt::TimeoutMs, request.timeout_ms),
        (Opt::NoProgress, 0),
    ] {
        long(handle, option, value);
    }
    unsafe {
        curl_easy_setopt(handle, Opt::ProgressFunction, progress);
        curl_easy_setopt(handle, Opt::WriteFunction, collect);
    }
    pointer(handle, Opt::WriteData, context);
    perform_and_reset(handle)
}

pub(super) fn error_string(code: c_uint) -> &'static CStr {
    // Libcurl returns a static message for every code.
    unsafe { CStr::from_ptr(curl_easy_strerror(code)) }
}

/// Which shared connection pool a handle joins (`share`).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Pool {
    /// Sockets limited to public addresses (`provider_open_socket`).
    Public,
    /// Remote hosts without that check.
    Other,
    /// Loopback or LAN servers: nothing shared; connections close with the handle.
    Local,
}

/// Verified TLS against Orbit's CA bundle and no signals, which every remote
/// request uses, then the shared caches for `pool`. Call again after
/// `curl_easy_reset`, which clears them.
fn secure(handle: *mut c_void, pool: Pool) {
    for (option, value) in [
        (Opt::VerifyPeer, 1),
        (Opt::VerifyHost, 2),
        (Opt::NoSignal, 1),
    ] {
        long(handle, option, value);
    }
    unsafe { curl_easy_setopt(handle, Opt::TrustBlob, ptr::addr_of!(orbit_ca_blob)) };
    share::attach(handle, pool);
}

/// Process-wide connection, TLS session and DNS caches. A request reuses a
/// kept-alive connection any earlier handle opened to the same host instead
/// of a new TCP and TLS handshake: a provider page, its resolve call and the
/// download itself ride one connection. Handles whose sockets are limited to
/// public addresses pool apart from the rest, so a connection opened without
/// that check is never handed to one that needs it. Cookies are never shared.
pub(super) mod share {
    use super::{Opt, Pool, curl_easy_setopt};
    use std::ffi::{c_int, c_uint, c_void};
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    unsafe extern "C" {
        fn curl_share_init() -> *mut c_void;
        fn curl_share_cleanup(share: *mut c_void) -> c_uint;
        fn curl_share_setopt(share: *mut c_void, option: c_int, ...) -> c_uint;
    }

    const SHARE: c_int = 1;
    const LOCK_FUNCTION: c_int = 3;
    const UNLOCK_FUNCTION: c_int = 4;
    const USER_DATA: c_int = 5;
    /// CURL_LOCK_DATA_DNS, _SSL_SESSION and _CONNECT.
    const SHARED: [c_int; 3] = [3, 4, 5];

    /// One lock per curl_lock_data value, per pool.
    type Locks = [AtomicBool; 8];
    static LOCKS: [Locks; 2] = [const { [const { AtomicBool::new(false) }; 8] }; 2];
    static POOLS: [OnceLock<SharedPool>; 2] = [OnceLock::new(), OnceLock::new()];

    #[derive(Default)]
    struct SharedPool {
        handle: usize,
        features: u8,
        failures: AtomicUsize,
    }

    pub(super) fn enabled(mut enable: impl FnMut(c_int) -> bool) -> u8 {
        let mut features = 0;
        for (index, option) in SHARED.into_iter().enumerate() {
            if enable(option) {
                features |= 1 << index;
            }
        }
        features
    }

    /// A snapshot never initializes an unused pool.
    pub(in super::super) fn diagnostics() -> [Option<(u8, usize)>; 2] {
        POOLS.each_ref().map(|slot| {
            slot.get()
                .map(|pool| (pool.features, pool.failures.load(Ordering::Relaxed)))
        })
    }

    fn slot(locks: *mut c_void, data: c_int) -> Option<&'static AtomicBool> {
        let locks = unsafe { locks.cast::<Locks>().as_ref::<'static>()? };
        locks.get(usize::try_from(data).ok()?)
    }

    unsafe extern "C" fn lock(_: *mut c_void, data: c_int, _: c_int, locks: *mut c_void) {
        let Some(flag) = slot(locks, data) else {
            return;
        };
        // Held only for curl's own bookkeeping, never across network waits.
        while flag
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            std::thread::yield_now();
        }
    }

    unsafe extern "C" fn unlock(_: *mut c_void, data: c_int, locks: *mut c_void) {
        if let Some(flag) = slot(locks, data) {
            flag.store(false, Ordering::Release);
        }
    }

    fn create(locks: &'static Locks) -> SharedPool {
        type Lock = unsafe extern "C" fn(*mut c_void, c_int, c_int, *mut c_void);
        type Unlock = unsafe extern "C" fn(*mut c_void, c_int, *mut c_void);
        let share = unsafe { curl_share_init() };
        if share.is_null() {
            return SharedPool::default();
        }
        let user = std::ptr::from_ref(locks).cast::<c_void>();
        let ready = unsafe {
            curl_share_setopt(share, LOCK_FUNCTION, lock as Lock) == 0
                && curl_share_setopt(share, UNLOCK_FUNCTION, unlock as Unlock) == 0
                && curl_share_setopt(share, USER_DATA, user) == 0
        };
        let features = if ready {
            enabled(|data| unsafe { curl_share_setopt(share, SHARE, data) == 0 })
        } else {
            0
        };
        if features == 0 {
            unsafe { curl_share_cleanup(share) };
            return SharedPool::default();
        }
        // Published handles live until process exit.
        SharedPool {
            handle: share as usize,
            features,
            failures: AtomicUsize::new(0),
        }
    }

    pub(super) fn attach(handle: *mut c_void, pool: Pool) {
        let index = match pool {
            Pool::Public => 0,
            Pool::Other => 1,
            Pool::Local => return,
        };
        let pool = POOLS[index].get_or_init(|| create(&LOCKS[index]));
        if pool.handle != 0
            && unsafe { curl_easy_setopt(handle, Opt::Share, pool.handle as *mut c_void) } != 0
        {
            // Fall back to the easy handle's own caches.
            pool.failures.fetch_add(1, Ordering::Relaxed);
        }
    }
}

fn long(handle: *mut c_void, option: Opt, value: c_long) {
    unsafe { curl_easy_setopt(handle, option, value) };
}

fn string(handle: *mut c_void, option: Opt, value: *const c_char) {
    unsafe { curl_easy_setopt(handle, option, value) };
}

fn pointer(handle: *mut c_void, option: Opt, value: *mut c_void) {
    unsafe { curl_easy_setopt(handle, option, value) };
}

pub(super) struct ArtworkRequest<'a> {
    pub(super) url: &'a CStr,
    pub(super) protocols: &'a CStr,
    pub(super) agent: &'a CStr,
    pub(super) local: bool,
    pub(super) redirects: bool,
    pub(super) limit: i64,
}

#[derive(Default)]
pub(super) struct ArtworkTransport {
    provider: Option<Easy>,
    local_icon: Option<Easy>,
}

impl ArtworkTransport {
    /// The callbacks and their context must remain valid for the request.
    pub(super) unsafe fn fetch(
        &mut self,
        request: ArtworkRequest<'_>,
        collect: DataCallback,
        progress: unsafe extern "C" fn(*mut c_void, i64, i64, i64, i64) -> c_int,
        context: *mut c_void,
    ) -> bool {
        // Keep connections created without the provider socket guard in the local pool.
        let slot = if request.local {
            &mut self.local_icon
        } else {
            &mut self.provider
        };
        if slot.is_none() {
            *slot = NonNull::new(unsafe { curl_easy_init() }).map(Easy);
        }
        let Some(easy) = slot else { return false };
        let handle = easy.ptr();
        for (option, value) in [
            (Opt::Url, request.url),
            (Opt::Protocols, request.protocols),
            (Opt::RedirectProtocols, request.protocols),
            (Opt::Proxy, c""),
            (Opt::UserAgent, request.agent),
        ] {
            string(handle, option, value.as_ptr());
        }
        secure(
            handle,
            if request.local {
                Pool::Local
            } else {
                Pool::Public
            },
        );
        for (option, value) in [
            (Opt::DisallowUsername, 1),
            (Opt::FollowLocation, c_long::from(request.redirects)),
            (Opt::MaxRedirects, 3),
            (Opt::MaxConnects, if request.local { 1 } else { 4 }),
            (Opt::ConnectTimeout, if request.local { 1 } else { 8 }),
            (Opt::Timeout, if request.local { 3 } else { 25 }),
            (Opt::NoProgress, 0),
        ] {
            long(handle, option, value);
        }
        let open: unsafe extern "C" fn(
            *mut c_void,
            c_int,
            *const super::provider_network::CurlAddress,
        ) -> c_int = provider_open_socket;
        unsafe {
            curl_easy_setopt(handle, Opt::MaxFileSizeLarge, request.limit);
            if !request.local {
                curl_easy_setopt(handle, Opt::OpenSocket, open);
            }
            curl_easy_setopt(handle, Opt::WriteFunction, collect);
            curl_easy_setopt(handle, Opt::ProgressFunction, progress);
        }
        pointer(handle, Opt::WriteData, context);
        pointer(handle, Opt::ProgressData, context);
        let success = easy.perform() == 0 && easy.status() == 200;
        unsafe { curl_easy_reset(handle) }; // Retain connections and release all request options.
        success
    }
}

impl Easy {
    pub(super) fn empty() -> Option<Self> {
        NonNull::new(unsafe { curl_easy_init() }).map(Self)
    }

    /// The callbacks and context remain valid until this returns. The account
    /// page uses the handle's scoped cookies and never follows a redirect.
    pub(super) unsafe fn viking_page(
        &self,
        url: &CStr,
        protocols: &CStr,
        agent: &CStr,
        callbacks: PageCallbacks,
        context: *mut c_void,
    ) -> (c_uint, c_long) {
        let handle = self.ptr();
        for (option, value) in [
            (Opt::Url, url),
            (Opt::Protocols, protocols),
            (Opt::Proxy, c""),
            (Opt::UserAgent, agent),
        ] {
            string(handle, option, value.as_ptr());
        }
        secure(handle, Pool::Public);
        for (option, value) in [
            (Opt::FollowLocation, 0),
            (Opt::ConnectTimeout, 3),
            (Opt::Timeout, 6),
            (Opt::NoProgress, 0),
        ] {
            long(handle, option, value);
        }
        let open: unsafe extern "C" fn(
            *mut c_void,
            c_int,
            *const super::provider_network::CurlAddress,
        ) -> c_int = provider_open_socket;
        unsafe {
            curl_easy_setopt(handle, Opt::OpenSocket, open);
            curl_easy_setopt(handle, Opt::HeaderFunction, callbacks.header);
            curl_easy_setopt(handle, Opt::WriteFunction, callbacks.body);
            curl_easy_setopt(handle, Opt::ProgressFunction, callbacks.progress);
        }
        string(handle, Opt::Range, ptr::null());
        pointer(handle, Opt::HeaderData, context);
        pointer(handle, Opt::WriteData, context);
        pointer(handle, Opt::ProgressData, context);
        let result = self.perform();
        let status = self.status();
        unsafe { curl_easy_reset(handle) }; // Releases request callbacks while retaining scoped cookies.
        (result, status)
    }
}

impl Easy {
    pub(super) fn status(&self) -> c_long {
        let mut status: c_long = 0;
        unsafe { curl_easy_getinfo(self.ptr(), RESPONSE_CODE, &mut status as *mut c_long) };
        status
    }

    pub(super) fn new(transfer: *mut Transfer) -> Option<Self> {
        Self::for_batch(
            transfer,
            &mut super::viking_session::DownloadCookies::default(),
        )
    }

    pub(super) fn for_batch(
        transfer: *mut Transfer,
        cookies: &mut super::viking_session::DownloadCookies,
    ) -> Option<Self> {
        let input = unsafe { orbit_transfer_request_input(transfer) };
        let easy = Self(NonNull::new(unsafe { curl_easy_init() })?);
        let handle = easy.0.as_ptr();
        let release = unsafe { &*input.release };
        let route = Route::new(release, input.torbox);
        let direct = !input.direct.is_null() && unsafe { *input.direct != 0 };
        unsafe { input.via_direct.write(direct) };
        let url = if direct {
            input.direct
        } else {
            release.url.as_ptr()
        };
        string(handle, Opt::Url, url);
        // Probes, every attempt and each range connection of a download reuse
        // the connections the ones before them opened.
        secure(
            handle,
            if route.guarded(release) {
                Pool::Public
            } else {
                Pool::Other
            },
        );
        for (option, value) in [
            (Opt::FollowLocation, 1),
            (Opt::MaxRedirects, 5),
            (Opt::ConnectTimeout, 20),
            (Opt::LowSpeedLimit, 1024),
            (
                Opt::LowSpeedTime,
                if input.child || !input.probe { 0 } else { 60 },
            ),
            (Opt::NoProgress, 0),
        ] {
            long(handle, option, value);
        }
        let protocols = route.protocols(text(&release.url), input.allow_test_http);
        string(handle, Opt::Protocols, protocols.as_ptr());
        string(handle, Opt::RedirectProtocols, protocols.as_ptr());
        string(handle, Opt::UserAgent, input.agent);

        let source = text(&release.source);
        if !input.torbox {
            if source == c"akirabox" {
                string(handle, Opt::Referer, c"https://akirabox.to/".as_ptr());
            }
            if source == c"archive"
                || (source == c"remote" && unsafe { remote_archive_url(release.url.as_ptr()) })
            {
                unsafe { archive_account_apply(handle) };
            }
            if source == c"vikingfile" {
                string(handle, Opt::UserAgent, input.viking_agent);
                string(handle, Opt::Referer, c"https://vikingfile.com/".as_ptr());
                if !cookies.apply(handle, release) {
                    unsafe {
                        set(&mut (*input.response).error, b"Vikingfile sign-in is unavailable. Sign in again and refresh the download link.")
                    };
                    unsafe { input.handle.write(ptr::null_mut()) };
                    return None;
                }
            }
        }

        let header: unsafe extern "C" fn(*mut c_char, usize, usize, *mut c_void) -> usize =
            orbit_transfer_header;
        let write: unsafe extern "C" fn(*mut c_char, usize, usize, *mut c_void) -> usize =
            orbit_transfer_body;
        let progress: unsafe extern "C" fn(*mut c_void, i64, i64, i64, i64) -> c_int =
            orbit_transfer_progress;
        unsafe {
            curl_easy_setopt(handle, Opt::HeaderFunction, header);
            curl_easy_setopt(handle, Opt::WriteFunction, write);
            curl_easy_setopt(handle, Opt::ProgressFunction, progress);
        }
        pointer(handle, Opt::HeaderData, transfer);
        pointer(handle, Opt::WriteData, transfer);
        pointer(handle, Opt::ProgressData, transfer);

        if input.use_socket_callback {
            let callback: unsafe extern "C" fn(*mut c_void, c_int, c_int) -> c_int = socket_buffer;
            unsafe { curl_easy_setopt(handle, Opt::SocketFunction, callback) };
            pointer(handle, Opt::SocketData, transfer);
        }
        if input.buffer != 0 {
            long(handle, Opt::BufferSize, input.buffer);
        }
        if input.deadline != 0.0 {
            let remaining =
                ((input.deadline - unsafe { orbit_transfer_clock() }) * 1000.0) as c_long;
            long(handle, Opt::TimeoutMs, remaining.max(1));
        }
        if route.guarded(release) {
            string(handle, Opt::Proxy, c"".as_ptr());
            let open: unsafe extern "C" fn(
                *mut c_void,
                c_int,
                *const super::provider_network::CurlAddress,
            ) -> c_int = provider_open_socket;
            let prerequisite: unsafe extern "C" fn(
                *mut c_void,
                *mut c_char,
                *mut c_char,
                c_int,
                c_int,
            ) -> c_int = orbit_transfer_prerequisite;
            unsafe {
                curl_easy_setopt(handle, Opt::OpenSocket, open);
                curl_easy_setopt(handle, Opt::PrerequisiteFunction, prerequisite);
            }
            pointer(handle, Opt::PrerequisiteData, transfer);
        }
        unsafe { input.handle.write(handle) };
        Some(easy)
    }

    pub(super) fn ptr(&self) -> *mut c_void {
        self.0.as_ptr()
    }

    pub(super) fn range(&self, offset: i64, limit: i64, conditions: *mut c_void) {
        range(self.0.as_ptr(), offset, limit, conditions);
    }

    pub(super) fn timeout(&self, seconds: c_long) {
        long(self.0.as_ptr(), Opt::Timeout, seconds);
    }

    /// Send the body to `write` instead of the job's file writer. Headers are
    /// discarded and `progress` replaces the job's progress accounting.
    pub(super) fn capture(
        &self,
        write: DataCallback,
        progress: ProgressCallback,
        context: *mut c_void,
    ) {
        let handle = self.0.as_ptr();
        unsafe {
            curl_easy_setopt(handle, Opt::HeaderFunction, ptr::null::<c_void>());
            curl_easy_setopt(handle, Opt::WriteFunction, write);
            curl_easy_setopt(handle, Opt::ProgressFunction, progress);
        }
        pointer(handle, Opt::HeaderData, ptr::null_mut());
        pointer(handle, Opt::WriteData, context);
        pointer(handle, Opt::ProgressData, context);
    }

    pub(super) fn response_code(&self) -> c_long {
        let mut status: c_long = 0;
        unsafe { curl_easy_getinfo(self.0.as_ptr(), RESPONSE_CODE, &mut status as *mut c_long) };
        status
    }

    pub(super) fn perform(&self) -> c_uint {
        unsafe { curl_easy_perform(self.0.as_ptr()) }
    }

    pub(super) fn effective(&self) -> Option<&CStr> {
        let address = effective(self.0.as_ptr());
        unsafe { (!address.is_null()).then(|| CStr::from_ptr(address)) }
    }

    fn into_raw(self) -> *mut c_void {
        let handle = self.0.as_ptr();
        std::mem::forget(self);
        handle
    }
}

/// The status of the reply `handle` is receiving; usable from its callbacks.
pub(super) fn response_status(handle: *mut c_void) -> c_long {
    let mut status: c_long = 0;
    unsafe { curl_easy_getinfo(handle, RESPONSE_CODE, ptr::from_mut(&mut status)) };
    status
}

pub(super) fn effective(handle: *mut c_void) -> *const c_char {
    let mut address: *const c_char = ptr::null();
    if unsafe { curl_easy_getinfo(handle, EFFECTIVE_URL, &mut address as *mut *const c_char) } != 0
    {
        return ptr::null();
    }
    address
}

/// The handle has been removed from the multi before a range is retried.
pub(super) fn refresh_range_cookies(
    transfer: *mut Transfer,
    handle: *mut c_void,
    cookies: &mut super::viking_session::DownloadCookies,
) -> bool {
    let input = unsafe { orbit_transfer_request_input(transfer) };
    let release = unsafe { &*input.release };
    if input.torbox || text(&release.source) != c"vikingfile" || release.viking_context == 0 {
        return true;
    }
    if unsafe { cookie_record(handle, c"ALL") } && cookies.apply(handle, release) {
        return true;
    }
    unsafe {
        set(
            &mut (*input.response).error,
            b"Vikingfile sign-in is unavailable. Sign in again and refresh the download link.",
        )
    };
    false
}

/// A transient storage redirect is an independent route. Do a fresh
/// preflight if one is selected at either end of a streaming fallback.
pub(super) fn has_storage_redirect(transfer: *const Transfer) -> bool {
    let input = unsafe { orbit_transfer_request_input(transfer) };
    !input.direct.is_null() && unsafe { *input.direct != 0 }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_transfer_effective_url(transfer: *const Transfer) -> *const c_char {
    let input = unsafe { orbit_transfer_request_input(transfer) };
    let handle = unsafe { *input.handle };
    if handle.is_null() {
        ptr::null()
    } else {
        effective(handle)
    }
}

#[unsafe(no_mangle)]
extern "C" fn orbit_transfer_request(transfer: *mut Transfer) -> *mut c_void {
    Easy::new(transfer).map_or(ptr::null_mut(), Easy::into_raw)
}

pub(super) fn range(handle: *mut c_void, offset: i64, limit: i64, conditions: *mut c_void) {
    let range = CString::new(format!("{offset}-{}", limit - 1)).expect("decimal range");
    string(handle, Opt::Range, range.as_ptr());
    pointer(handle, Opt::HttpHeader, conditions);
}

#[unsafe(no_mangle)]
extern "C" fn orbit_transfer_set_range(
    handle: *mut c_void,
    offset: i64,
    limit: i64,
    conditions: *mut c_void,
) {
    range(handle, offset, limit, conditions);
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn orbit_transfer_head(handle: *mut c_void) -> c_uint {
    long(handle, Opt::NoBody, 1);
    long(handle, Opt::Timeout, 30);
    unsafe { curl_easy_perform(handle) }
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn orbit_transfer_provider_url(handle: *mut c_void, url: *const c_char) {
    string(handle, Opt::Url, url);
}

fn get_buffer(fd: c_int, value: &mut c_int) -> c_int {
    let mut len = size_of::<c_int>() as libc::socklen_t;
    unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            ptr::from_mut(value).cast(),
            &mut len,
        )
    }
}

unsafe extern "C" fn socket_buffer(transfer: *mut Transfer, fd: c_int, _purpose: c_int) -> c_int {
    let input = unsafe { orbit_transfer_socket_input(transfer) };
    let mut original = 0;
    let mut actual = 0;
    let mut error = if get_buffer(fd, &mut original) != 0 {
        errno::errno().0
    } else {
        0
    };
    // Never reduce a larger system buffer or stop a transfer if tuning fails.
    if error == 0 && input.requested > c_long::from(original) {
        let desired = input.requested as c_int;
        let code = unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                ptr::from_ref(&desired).cast(),
                size_of::<c_int>() as libc::socklen_t,
            )
        };
        if code != 0 {
            error = errno::errno().0;
        }
    }
    if get_buffer(fd, &mut actual) != 0 && error == 0 {
        error = errno::errno().0;
    }
    for (target, value) in [
        (input.before, original),
        (input.after, actual),
        (input.error, error),
    ] {
        if !target.is_null() {
            unsafe { target.write(value) };
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A keep-alive server answering "ok"; counts the connections it accepts.
    fn server() -> (CString, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = CString::new(format!(
            "http://{}/",
            listener.local_addr().expect("address")
        ))
        .expect("url");
        let accepted = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&accepted);
        let requests = Arc::new(AtomicUsize::new(0));
        let calls = Arc::clone(&requests);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                count.fetch_add(1, Ordering::SeqCst);
                let calls = calls.clone();
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                    let mut out = stream;
                    let mut line = String::new();
                    loop {
                        line.clear();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            return;
                        }
                        if line != "\r\n" {
                            continue;
                        }
                        calls.fetch_add(1, Ordering::SeqCst);
                        if out
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                            .is_err()
                        {
                            return;
                        }
                    }
                });
            }
        });
        (url, accepted, requests)
    }

    fn fetch(easy: &Easy, url: &CStr, pool: Pool) {
        unsafe extern "C" fn discard(_: *mut c_char, a: usize, b: usize, _: *mut c_void) -> usize {
            a * b
        }
        unsafe { curl_easy_reset(easy.ptr()) };
        string(easy.ptr(), Opt::Url, url.as_ptr());
        long(easy.ptr(), Opt::NoSignal, 1);
        share::attach(easy.ptr(), pool);
        unsafe { curl_easy_setopt(easy.ptr(), Opt::WriteFunction, discard as DataCallback) };
        assert_eq!(easy.perform(), 0);
        assert_eq!(easy.status(), 200);
    }

    #[test]
    fn separate_handles_reuse_one_connection_through_the_shared_pool() {
        // Partial and failed share options must not advertise socket reuse.
        assert_eq!(share::enabled(|option| option == 3), 1);
        assert_eq!(share::enabled(|_| false), 0);

        // Keep the same origin across pools. Reset and fresh handles should reuse
        // sockets within each remote pool but never across the two.
        let (url, accepted, calls) = server();
        for pool in [Pool::Other, Pool::Public] {
            let first = Easy::plain(&url).expect("handle");
            fetch(&first, &url, pool);
            fetch(&first, &url, pool);
            drop(first);
            fetch(&Easy::plain(&url).expect("handle"), &url, pool);
        }
        assert_eq!(accepted.load(Ordering::SeqCst), 2);
        assert_eq!(calls.load(Ordering::SeqCst), 6);
        for status in share::diagnostics() {
            let (features, failures) = status.expect("initialized");
            assert_ne!(features & 4, 0);
            assert_eq!(failures, 0);
        }

        // Overlapping local handles each open their own connection.
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| fetch(&Easy::plain(&url).expect("handle"), &url, Pool::Local));
            }
        });
        assert_eq!(accepted.load(Ordering::SeqCst), 4);
        assert_eq!(calls.load(Ordering::SeqCst), 8);

        // A private worker retains one socket across resets. A different endpoint
        // or a failed response retires it without an implicit extra request.
        let mut worker = WorkerHandle::default();
        for (key, keep) in [(1, true), (1, true), (2, false), (2, true)] {
            worker
                .send(key, |easy| {
                    string(easy.ptr(), Opt::Url, url.as_ptr());
                    long(easy.ptr(), Opt::NoSignal, 1);
                    unsafe extern "C" fn discard(
                        _: *mut c_char,
                        a: usize,
                        b: usize,
                        _: *mut c_void,
                    ) -> usize {
                        a * b
                    }
                    unsafe {
                        curl_easy_setopt(easy.ptr(), Opt::WriteFunction, discard as DataCallback)
                    };
                    let result = perform_and_reset(easy.ptr());
                    assert_eq!(result, (0, 200));
                    ((), keep)
                })
                .unwrap();
        }
        assert_eq!(accepted.load(Ordering::SeqCst), 7);
        assert_eq!(calls.load(Ordering::SeqCst), 12);
    }
}
