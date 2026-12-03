use std::ffi::{CStr, CString, c_char, c_long, c_void};

use super::{
    content_range,
    release::{Release, set, text},
    remote_metadata::now,
    remote_saved::filename_matches,
    remote_url::percent_decode,
    retry_after::{self, RetryAfter},
};

#[repr(C)]
pub(super) struct Response {
    pub(super) status: c_long,
    pub(super) length: i64,
    pub(super) start: i64,
    end: i64,
    pub(super) total: i64,
    pub(super) retry_at: libc::time_t,
    pub(super) etag: [c_char; 256],
    pub(super) modified: [c_char; 128],
    pub(super) kind: [c_char; 128],
    pub(super) error: [c_char; 256],
    pub(super) disposition: [c_char; 512],
    pub(super) accepted: bool,
    pub(super) challenge: bool,
    pub(super) unsupported_range: bool,
    pub(super) link_answered: bool,
}

impl Default for Response {
    fn default() -> Self {
        // All fields are plain numeric values, byte arrays, or bools.
        unsafe { std::mem::zeroed() }
    }
}

impl Response {
    pub(super) fn reset(&mut self, status: c_long) {
        self.status = status;
        self.length = -1;
        self.start = -1;
        self.end = -1;
        self.total = -1;
        self.etag[0] = 0;
        self.modified[0] = 0;
        self.kind[0] = 0;
        self.error[0] = 0;
        self.disposition[0] = 0;
        self.retry_at = 0;
        self.accepted = false;
        self.challenge = false;
    }

    fn validate_or_explain(&mut self, request: &Request<'_>) -> bool {
        if (100..200).contains(&self.status) || (300..400).contains(&self.status) {
            return true;
        }
        if request.link_probe {
            self.link_answered = true;
            return false;
        }
        if request.probe {
            return true;
        }
        if matches!(self.status, 429 | 500 | 502 | 503 | 504) {
            return self.reject(b"The download provider is temporarily unavailable.");
        }
        if !request.capture_probe && request.guarded && matches!(self.status, 401 | 403 | 404 | 410)
        {
            return self.reject(request.rejected_message());
        }
        if request.capture_probe && !matches!(self.status, 200 | 206) {
            let message = format!(
                "Provider rejected file verification (HTTP {}). Open its download page again.",
                self.status
            );
            return self.reject(message.as_bytes());
        }
        let size = request.release.size;
        if (self.status == 200
            && request.offset == 0
            && request.limit == size
            && self.length == size
            && !request.has_owner)
            || (self.status == 206
                && self.start == request.offset
                && self.total == size
                && self.end == request.limit - 1
                && self.length == request.limit - request.offset)
        {
            self.accepted = true;
        }
        if (self.accepted || (request.range_probe && self.status == 200))
            && if request.etag.is_empty() {
                !request.modified.is_empty() && request.modified != text(&self.modified)
            } else {
                request.etag != text(&self.etag)
            }
        {
            self.reject(b"Source changed during the request. Partial file preserved.");
        }
        if request.release.id() != c"orbit-network-check"
            && page_content(text(&self.kind).to_bytes())
        {
            self.reject(b"Provider returned a page instead of a downloadable file.");
        }

        let source = text(&request.release.source).to_bytes();
        let named = disposition_named(text(&self.disposition).to_bytes());
        if request.capture_probe
            && matches!(source, b"akirabox" | b"datanodes" | b"1fichier")
            && self.accepted
            && !named
        {
            self.reject(b"Provider did not identify the selected filename.");
        }
        // Vikingfile's signed storage link names the file even with a bare attachment header.
        let viking = request.capture_probe && !request.torbox && source == b"vikingfile";
        let verified =
            source == b"direct-url" || (source == b"remote" && request.release.remote_page);
        let full_probe = verified && request.range_probe && self.status == 200;
        if (request.capture_probe
            || request.torbox
            || (matches!(source, b"remote" | b"direct-url") && named))
            && (self.accepted || full_probe)
            && self.disposition[0] != 0
            && (named || !viking)
            && !disposition_matches(text(&self.disposition).to_bytes(), request.release)
        {
            self.reject(b"Provider returned a different filename.");
        }
        if request.range_probe && self.status == 200 && self.length == size && self.error[0] == 0 {
            self.unsupported_range = true;
            return false;
        }
        true
    }

    fn reject(&mut self, message: &[u8]) -> bool {
        self.accepted = false;
        set(&mut self.error, message);
        false
    }
}

#[repr(C)]
pub(super) struct Context {
    pub(super) response: *mut Response,
    pub(super) release: *const Release,
    pub(super) etag: *const c_char,
    pub(super) modified: *const c_char,
    pub(super) offset: i64,
    pub(super) limit: i64,
    pub(super) guarded: bool,
    pub(super) torbox: bool,
    pub(super) has_owner: bool,
    pub(super) probe: bool,
    pub(super) range_probe: bool,
    pub(super) capture_probe: bool,
    pub(super) link_probe: bool,
}

struct Request<'a> {
    release: &'a Release,
    etag: &'a CStr,
    modified: &'a CStr,
    offset: i64,
    limit: i64,
    guarded: bool,
    torbox: bool,
    has_owner: bool,
    probe: bool,
    range_probe: bool,
    capture_probe: bool,
    link_probe: bool,
}

impl<'a> Request<'a> {
    unsafe fn new(context: &'a Context) -> Self {
        Self {
            release: unsafe { &*context.release },
            etag: unsafe { CStr::from_ptr(context.etag) },
            modified: unsafe { CStr::from_ptr(context.modified) },
            offset: context.offset,
            limit: context.limit,
            guarded: context.guarded,
            torbox: context.torbox,
            has_owner: context.has_owner,
            probe: context.probe,
            range_probe: context.range_probe,
            capture_probe: context.capture_probe,
            link_probe: context.link_probe,
        }
    }

    fn rejected_message(&self) -> &'static [u8] {
        if self.torbox {
            return b"TorBox rejected the download link. Resume to request a fresh link. Your partial file is kept.";
        }
        match text(&self.release.source).to_bytes() {
            b"link" => b"The link stopped working. It may have expired: choose Replace link and paste a fresh one. Your partial file is kept.",
            b"remote" => b"The community catalogue download link was rejected.",
            b"direct-url" => b"The download URL was rejected. Check that the link is still valid.",
            _ => b"The saved download link was rejected. Choose Refresh download link to verify with the provider again. Your partial file is kept.",
        }
    }
}

unsafe extern "C" {
    fn orbit_transfer_header_context(transfer: *mut c_void) -> Context;
}

fn trim_start(value: &[u8]) -> &[u8] {
    let offset = value
        .iter()
        .take_while(|byte| matches!(byte, b' ' | b'\t'))
        .count();
    &value[offset..]
}

fn header_value(value: &[u8]) -> &[u8] {
    let value = trim_start(value);
    let end = value
        .iter()
        .rposition(|byte| !matches!(byte, b'\r' | b'\n' | b' '));
    &value[..end.map_or(0, |end| end + 1)]
}

fn field<'a>(line: &'a [u8], name: &[u8]) -> Option<&'a [u8]> {
    let (prefix, value) = line.split_at_checked(name.len())?;
    (prefix.eq_ignore_ascii_case(name) && !value.is_empty()).then_some(value)
}

fn c_number(bytes: &[u8]) -> i64 {
    let bytes = bytes.trim_ascii_start();
    let negative = bytes.starts_with(b"-");
    let mut value = 0_i64;
    let digits = bytes
        .strip_prefix(b"-")
        .or_else(|| bytes.strip_prefix(b"+"))
        .unwrap_or(bytes);
    for &digit in digits.iter().take_while(|digit| digit.is_ascii_digit()) {
        let digit = i64::from(digit - b'0');
        value = if negative {
            value.saturating_mul(10).saturating_sub(digit)
        } else {
            value.saturating_mul(10).saturating_add(digit)
        };
    }
    value
}

pub(super) fn page_content(content: &[u8]) -> bool {
    [b"text/".as_slice(), b"json", b"xml"]
        .iter()
        .any(|marker| content.windows(marker.len()).any(|part| part == *marker))
}

pub(super) fn strong_etag(value: &[u8]) -> bool {
    value.len() >= 2
        && value.starts_with(b"\"")
        && value.ends_with(b"\"")
        && value[1..value.len() - 1]
            .iter()
            .all(|&byte| byte >= 33 && byte != b'"' && byte != 127)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_transfer_strong_etag(value: *const c_char) -> bool {
    strong_etag(unsafe { CStr::from_ptr(value) }.to_bytes())
}

fn disposition_parameter(value: &[u8]) -> Option<(bool, &[u8])> {
    let value = trim_start(value);
    field(value, b"filename*=")
        .map(|field| (true, field))
        .or_else(|| field(value, b"filename=").map(|field| (false, field)))
        .or_else(|| {
            value
                .eq_ignore_ascii_case(b"filename=")
                .then_some((false, b""))
        })
        .or_else(|| {
            value
                .eq_ignore_ascii_case(b"filename*=")
                .then_some((true, b""))
        })
}

fn disposition_named(header: &[u8]) -> bool {
    header
        .split(|&byte| byte == b';')
        .skip(1)
        .any(|field| disposition_parameter(field).is_some())
}

fn parameter_value(input: &[u8]) -> Option<(Vec<u8>, &[u8])> {
    let input = trim_start(input);
    if let Some(mut quoted) = input.strip_prefix(b"\"") {
        let mut value = Vec::new();
        while let Some((&byte, rest)) = quoted.split_first() {
            if byte == b'"' {
                let rest = trim_start(rest);
                return (rest.is_empty() || rest.starts_with(b";")).then_some((value, rest));
            }
            if byte == b'\\' {
                let (&literal, tail) = rest.split_first()?;
                value.push(literal);
                quoted = tail;
            } else {
                value.push(byte);
                quoted = rest;
            }
            if value.len() >= 512 {
                return None;
            }
        }
        None
    } else {
        let limit = input
            .iter()
            .position(|&byte| byte == b';')
            .unwrap_or(input.len());
        if limit >= 512 {
            return None;
        }
        let end = input[..limit]
            .iter()
            .rposition(|byte| !matches!(byte, b' ' | b'\t'));
        Some((
            input[..end.map_or(0, |end| end + 1)].to_vec(),
            &input[limit..],
        ))
    }
}

fn disposition_matches(mut header: &[u8], release: &Release) -> bool {
    let mut plain = None;
    let mut extended = None;
    while let Some(semi) = header.iter().position(|&byte| byte == b';') {
        header = &header[semi + 1..];
        let Some((star, input)) = disposition_parameter(header) else {
            continue;
        };
        let Some((value, rest)) = parameter_value(input) else {
            return false;
        };
        header = rest;
        if star {
            if extended.is_some() {
                return false;
            }
            let Some(encoded) = value
                .get(6..)
                .filter(|_| value[..6].eq_ignore_ascii_case(b"UTF-8'"))
            else {
                return false;
            };
            let Some(quote) = encoded.iter().position(|&byte| byte == b'\'') else {
                return false;
            };
            extended = Some(
                percent_decode(&encoded[quote + 1..], false, 512)
                    .is_some_and(|decoded| filename_matches(release, &decoded)),
            );
        } else {
            if plain.is_some() {
                return false;
            }
            plain = Some(filename_matches(release, &value));
        }
    }
    extended.or(plain).unwrap_or(false)
}

fn header(
    line: &[u8],
    transfer: *mut c_void,
    response: &mut Response,
    request: &Request<'_>,
) -> bool {
    if line.len() > 5 && line.starts_with(b"HTTP/") {
        let value = header_value(line);
        let value = &value[..value.len().min(99)];
        let status = value
            .iter()
            .position(|&byte| byte == b' ')
            .map_or(0, |space| c_number(&value[space + 1..]));
        response.reset(status as c_long);
    } else if line
        .get(..13)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"cf-mitigated:"))
    {
        response.challenge = true;
    } else if let Some(value) = field(line, b"Content-Length:") {
        response.length = c_number(value);
    } else if let Some(value) = field(line, b"Content-Range:") {
        if let Some([start, end, total]) = content_range::parse(value) {
            (response.start, response.end, response.total) = (start, end, total);
        }
    } else if let Some(value) = field(line, b"ETag:") {
        set(&mut response.etag, header_value(value));
    } else if let Some(value) = field(line, b"Last-Modified:") {
        set(&mut response.modified, header_value(value));
    } else if let Some(value) = field(line, b"Content-Type:") {
        set(
            &mut response.kind,
            &header_value(value).to_ascii_lowercase(),
        );
    } else if request.guarded
        && let Some(value) = field(line, b"Location:")
    {
        if value.len() >= 8193 {
            return false;
        }
        let value = header_value(value);
        let value = value.split(|&byte| byte == 0).next().unwrap_or_default();
        let location = CString::new(value).unwrap();
        if !redirect_allowed(transfer, &location) {
            return response.reject(b"Provider redirected to an unsupported download host.");
        }
    } else if let Some(value) = field(line, b"Content-Disposition:") {
        set(&mut response.disposition, header_value(value));
    } else if let Some(value) = field(line, retry_after::HEADER) {
        response.retry_at = RetryAfter::parse(value)
            .and_then(|retry| retry.deadline(now(), 31_536_000 - 1))
            .unwrap_or(-1);
    } else if line == b"\n" || (line.len() == 2 && line[0] == b'\r') {
        return response.validate_or_explain(request);
    }
    true
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn orbit_transfer_header(
    line: *mut c_char,
    size: usize,
    count: usize,
    transfer: *mut c_void,
) -> usize {
    let Some(length) = size.checked_mul(count) else {
        return 0;
    };
    if length == 0 {
        return 0;
    }
    let line = unsafe { std::slice::from_raw_parts(line.cast::<u8>(), length) };
    let context = unsafe { orbit_transfer_header_context(transfer) };
    let target = context.response;
    let request = unsafe { Request::new(&context) };
    let response = unsafe { &mut *target };
    if header(line, transfer, response, &request) {
        length
    } else {
        0
    }
}

use super::{
    download_policy::{DownloadHealth, Policy, download_stalled},
    provider_network::{Part, Url},
    queue::range_boundary,
    transfer_writer::transfer_writer_enqueue,
};

#[repr(C)]
pub(super) struct BodyContext {
    pub(super) response: *mut Response,
    pub(super) owner_error: *const c_char,
    pub(super) written: *mut i64,
    pub(super) network_bytes: *mut i64,
    pub(super) live: *mut i64,
    pub(super) window: *mut u8,
    pub(super) writer: *mut c_void,
    pub(super) health: *mut DownloadHealth,
    pub(super) offset: i64,
    pub(super) limit: i64,
    pub(super) span: i64,
    pub(super) range_count: u32,
    pub(super) segment: i32,
    pub(super) range_probe: bool,
}

#[repr(C)]
pub(super) struct ProgressContext {
    pub(super) response: *mut Response,
    pub(super) health: *mut DownloadHealth,
    pub(super) stalled: *mut bool,
    pub(super) policy: *const Policy,
    pub(super) network_bytes: i64,
    pub(super) remaining: i64,
    pub(super) probe: bool,
    pub(super) has_timeout: bool,
}

unsafe extern "C" {
    fn orbit_transfer_body_context(transfer: *mut c_void) -> BodyContext;
    fn orbit_transfer_progress_context(transfer: *mut c_void) -> ProgressContext;
    fn orbit_transfer_controlled(transfer: *mut c_void) -> bool;
    fn orbit_transfer_clock() -> f64;
    fn orbit_transfer_benchmark_sample(transfer: *mut c_void, bytes: i64);
    fn orbit_transfer_effective_url(transfer: *const c_void) -> *const c_char;
    fn orbit_transfer_address_allowed(transfer: *const c_void, url: *const c_char) -> bool;
}

fn redirect_allowed(transfer: *const c_void, location: &CStr) -> bool {
    let base = unsafe { orbit_transfer_effective_url(transfer) };
    if base.is_null() {
        return false;
    }
    let base = unsafe { CStr::from_ptr(base) };
    let Some(url) = Url::parse(base, 0) else {
        return false;
    };
    if !url.set(Part::Url, location, 0) {
        return false;
    }
    url.part(Part::Url).is_some_and(|target| unsafe {
        orbit_transfer_address_allowed(transfer, target.as_ref().as_ptr())
    })
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn orbit_transfer_prerequisite(
    transfer: *mut c_void,
    _remote: *mut c_char,
    _local: *mut c_char,
    _remote_port: i32,
    _local_port: i32,
) -> i32 {
    if unsafe { orbit_transfer_controlled(transfer) } {
        return 1;
    }
    let url = unsafe { orbit_transfer_effective_url(transfer) };
    if unsafe { orbit_transfer_address_allowed(transfer, url) } {
        return 0;
    }
    let context = unsafe { orbit_transfer_header_context(transfer) };
    unsafe { &mut *context.response }.reject(b"Provider returned an unsupported download address.");
    1
}

fn bounded_write(offset: i64, written: i64, amount: i64, limit: i64) -> bool {
    offset
        .checked_add(written)
        .and_then(|start| start.checked_add(amount))
        .is_some_and(|end| end <= limit)
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn orbit_transfer_body(
    data: *mut c_char,
    size: usize,
    count: usize,
    transfer: *mut c_void,
) -> usize {
    let Some(length) = size.checked_mul(count) else {
        return 0;
    };
    let Ok(bytes) = i64::try_from(length) else {
        return 0;
    };
    let ctx = unsafe { orbit_transfer_body_context(transfer) };
    unsafe {
        if (300..400).contains(&(*ctx.response).status) {
            return length;
        }
        if !(*ctx.response).accepted {
            if (*ctx.response).error[0] == 0 {
                (*ctx.response).reject(b"Invalid HTTP range or file size. Partial file preserved.");
            }
            return 0;
        }
        if orbit_transfer_controlled(transfer) {
            return 0;
        }
        let written = *ctx.written;
        if !bounded_write(ctx.offset, written, bytes, ctx.limit) {
            (*ctx.response).reject(b"Provider sent more bytes than expected.");
            return 0;
        }
        if ctx.range_probe {
            *ctx.written = written + bytes;
            return length;
        }
        *ctx.network_bytes = (*ctx.network_bytes).saturating_add(bytes);
        // USB keeps a whole validated range in memory before handing it to the writer.
        if !ctx.window.is_null() {
            let Ok(offset) = usize::try_from(written) else {
                return 0;
            };
            std::ptr::copy_nonoverlapping(data.cast::<u8>(), ctx.window.add(offset), length);
            *ctx.written = written + bytes;
            return length;
        }
        let Ok(segment) = u32::try_from(ctx.segment) else {
            return 0;
        };
        if *ctx.owner_error != 0 || segment >= ctx.range_count {
            return 0;
        }
        let before = orbit_transfer_clock();
        if transfer_writer_enqueue(ctx.writer.cast(), segment, data.cast(), length) != 0 {
            return 0;
        }
        let after = orbit_transfer_clock();
        if after - before > 0.25 {
            *ctx.health = DownloadHealth {
                since: after,
                bytes: *ctx.network_bytes,
            };
        }
        *ctx.written = written + bytes;
        *ctx.live.add(segment as usize) =
            ctx.offset + *ctx.written - range_boundary(ctx.span, ctx.range_count, segment);
        orbit_transfer_benchmark_sample(transfer, bytes);
    }
    length
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn orbit_transfer_progress(
    transfer: *mut c_void,
    _download_total: i64,
    _downloaded: i64,
    _upload_total: i64,
    _uploaded: i64,
) -> i32 {
    if unsafe { orbit_transfer_controlled(transfer) } {
        return 1;
    }
    let ctx = unsafe { orbit_transfer_progress_context(transfer) };
    unsafe {
        if !ctx.probe
            && ctx.network_bytes < ctx.remaining
            && ctx.has_timeout
            && download_stalled(
                ctx.health,
                orbit_transfer_clock(),
                ctx.network_bytes,
                ctx.policy,
            )
        {
            *ctx.stalled = true;
            set(
                &mut (*ctx.response).error,
                b"Download stayed below the minimum speed. Partial file preserved.",
            );
            return 1;
        }
        i32::from(*ctx.stalled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_disposition_requires_a_single_matching_extended_filename() {
        let mut release = Release::empty();
        set(&mut release.filename, b"Game image.ffpkg");
        release.remote_image_suffix_added = true;
        assert!(disposition_matches(
            b"attachment; filename=\"Game image\"",
            &release
        ));
        assert!(disposition_matches(
            b"attachment; filename=ignored; filename*=UTF-8'en'Game%20image.ffpkg",
            &release
        ));
        assert!(!disposition_matches(
            b"attachment; filename=\"Game image\"; filename*=UTF-8''Game%00image",
            &release
        ));
        assert!(!disposition_matches(
            b"attachment; filename=\"Game image\"; filename=\"Game image\"",
            &release
        ));
        assert!(!disposition_matches(
            b"attachment; filename=\"Game image\" extra",
            &release
        ));
    }

    #[test]
    fn responses_accept_only_matching_ranges_and_bounded_bodies() {
        // content ranges and saved validators gate acceptance
        {
            let mut release = Release::empty();
            release.size = 100;
            set(&mut release.source, b"remote");
            let request = Request {
                release: &release,
                etag: c"\"verified\"",
                modified: c"",
                offset: 20,
                limit: 40,
                guarded: true,
                torbox: false,
                has_owner: true,
                probe: false,
                range_probe: false,
                capture_probe: false,
                link_probe: false,
            };
            let mut response: Response = unsafe { std::mem::zeroed() };
            response.reset(206);
            let [start, end, total] = content_range::parse(b" bytes 20-39/100\r\n").unwrap();
            (response.start, response.end, response.total) = (start, end, total);
            response.length = c_number(b" 20\r\n");
            set(&mut response.etag, header_value(b" \"verified\"\r\n"));
            assert!(response.validate_or_explain(&request));
            assert!(response.accepted);
            set(&mut response.etag, b"\"changed\"");
            assert!(response.validate_or_explain(&request));
            assert!(!response.accepted);
            assert_eq!(
                text(&response.error),
                c"Source changed during the request. Partial file preserved."
            );
            response.reset(302);
            assert!(response.validate_or_explain(&request));
            assert!(text(&response.error).is_empty());
        }
        // rejects body overruns and overflows
        {
            assert!(bounded_write(10, 4, 6, 20));
            assert!(!bounded_write(10, 4, 7, 20));
            assert!(!bounded_write(i64::MAX - 1, 1, 1, i64::MAX));
        }
    }
}
