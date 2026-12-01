use super::{Benchmark, Transfer, orbit_transfer_clock, owner};
use std::{
    ffi::{CStr, c_char, c_int, c_long, c_uint, c_void},
    ptr,
};
#[repr(C)]
struct BenchmarkJob {
    release: *mut Release,
    received: i64,
    peak: u64,
    writes: u64,
    syncs: u64,
    wait_seconds: f64,
    write_seconds: f64,
    sync_seconds: f64,
}

unsafe extern "C" {
    fn orbit_transfer_benchmark_job(job: *mut c_void) -> BenchmarkJob;
    fn orbit_transfer_benchmark_etag(job: *mut c_void, etag: *const c_char);
    fn orbit_transfer_benchmark_stage(job: *mut c_void, count: c_uint, size: i64) -> c_int;
    fn provider_supported(release: *const c_void) -> bool;
    fn provider_browser_source(source: *const c_char) -> bool;
}

use crate::backend::{
    fs,
    json::{self, Json},
    provider_network::{Part, Url},
    release::{Release, set, text},
    transfer_curl::{Easy, Headers, effective, orbit_transfer_head},
    transfer_http::strong_etag,
    transfer_probe::orbit_transfer_range_support,
    transfer_ranges::orbit_transfer_run_ranges,
    transfer_writer::transfer_writer_finish,
};
use sha2::{Digest, Sha256};

fn bench_numbers(object: *mut Json, fields: &[(&CStr, f64)]) {
    for (key, value) in fields {
        unsafe { json::cJSON_AddNumberToObject(object, key.as_ptr(), *value) };
    }
}

fn sample(bench: &Benchmark, seconds: f64) {
    let item = unsafe { json::cJSON_CreateObject() };
    bench_numbers(
        item,
        &[(c"seconds", seconds), (c"bytes", bench.enqueued as f64)],
    );
    unsafe { json::cJSON_AddItemToArray(bench.samples, item) };
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_transfer_benchmark_sample(transfer: *mut Transfer, bytes: i64) {
    let t = unsafe { &mut *owner(transfer) };
    if let Some(bench) = t.benchmark.as_mut() {
        bench.enqueued += bytes;
        let now = orbit_transfer_clock();
        if !bench.samples.is_null() && now - bench.last_sample >= 1.0 {
            bench.last_sample = now;
            sample(bench, now - t.started);
        }
    }
}

unsafe extern "C" {
    fn curl_easy_getinfo(handle: *mut c_void, option: c_uint, ...) -> c_uint;
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_transfer_range_metrics(
    root: *mut Transfer,
    part: *const Transfer,
    handle: *mut c_void,
    range: c_uint,
) {
    let t = unsafe { &*root };
    let Some(bench) = t.benchmark.as_ref().filter(|b| !b.metrics.is_null()) else {
        return;
    };
    if handle.is_null() {
        return;
    }
    let part = unsafe { &*part };
    let item = unsafe { json::cJSON_CreateObject() };
    unsafe {
        json::cJSON_AddItemToArray(bench.metrics, item);
        json::cJSON_AddBoolToObject(
            item,
            c"validated".as_ptr(),
            c_int::from(part.response.accepted),
        );
    }
    const CURLINFO_DOUBLE: c_uint = 0x30_0000;
    let timing = |index| {
        let mut seconds = 0.0f64;
        unsafe { curl_easy_getinfo(handle, CURLINFO_DOUBLE + index, &raw mut seconds) };
        seconds
    };
    bench_numbers(
        item,
        &[
            (c"range", f64::from(range)),
            (c"bytes", part.written as f64),
            (c"httpStatus", part.response.status as f64),
            (c"socketBufferBefore", f64::from(part.socket_before)),
            (c"socketBufferAfter", f64::from(part.socket_after)),
            (c"socketOptionError", f64::from(part.socket_error)),
            (c"dnsSeconds", timing(4)),
            (c"connectSeconds", timing(5)),
            (c"firstByteSeconds", timing(17)),
        ],
    );

    let address = effective(handle);
    if !address.is_null()
        && let Some(url) = Url::parse(unsafe { CStr::from_ptr(address) }, 0)
        && let Some(host) = url.part(Part::Host)
    {
        unsafe { json::add_text(item, c"server", host.as_ref()) };
    }
}

fn sample_digest(fd: c_int, length: i64) -> Option<[u8; 65]> {
    let mut block = vec![0; 65_536];
    let mut offset = 0;
    let mut hash = Sha256::new();
    while offset < length {
        let size = (length - offset).min(block.len() as i64) as usize;
        let read = unsafe { libc::pread(fd, block.as_mut_ptr().cast(), size, offset) };
        if read < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        if read <= 0 {
            return None;
        }
        hash.update(&block[..read as usize]);
        offset += read as i64;
    }
    Some(hex_digest(hash.finalize().into()))
}

const FAILED_INIT: c_uint = 2;
const WRITE_ERROR: c_uint = 23;
const OUT_OF_MEMORY: c_uint = 27;
const TIMED_OUT: c_uint = 28;

fn benchmark_bounds(
    total: i64,
    count: c_uint,
    bytes: i64,
    duration: c_uint,
    socket: c_long,
    curl: c_long,
) -> bool {
    matches!(count, 2 | 4 | 8 | 16)
        && (1024 * 1024..=512 * 1024 * 1024).contains(&bytes)
        && bytes < total
        && (1..=90).contains(&duration)
        && [0, 256 * 1024, 1024 * 1024].contains(&socket)
        && [0, 256 * 1024].contains(&curl)
}

fn benchmark_preflight(t: &mut Transfer, count: c_uint, bytes: i64) -> Result<Headers, c_uint> {
    let tptr = (&raw mut *t).cast();
    let mut result = 0;
    if unsafe { provider_browser_source(t.release().source.as_ptr()) } {
        if unsafe { orbit_transfer_range_support(tptr, ptr::null_mut(), &mut result) } != 1 {
            return Err(result);
        }
    } else {
        let request = Easy::new(tptr).ok_or(FAILED_INIT)?;
        result = orbit_transfer_head(request.ptr());
        if result != 0 || t.response.status != 200 {
            return Err(result);
        }
    }
    if t.response.length != t.release().size || !strong_etag(text(&t.response.etag).to_bytes()) {
        set(
            &mut t.response.error,
            b"Benchmark requires the expected file size and strong ETag.",
        );
        return Err(result);
    }
    let identity =
        std::ffi::CString::new([b"If-Match: ", text(&t.response.etag).to_bytes()].concat())
            .expect("validated benchmark ETag");
    let headers = Headers::new(&[&identity]).ok_or(OUT_OF_MEMORY)?;
    unsafe { orbit_transfer_benchmark_etag(t.job, t.response.etag.as_ptr()) };
    if text(&t.release().source) == c"archive"
        && unsafe { orbit_transfer_range_support(tptr, headers.0, &mut result) } != 1
    {
        return Err(result);
    }
    if fs::sync(t.fd).is_err()
        || unsafe { orbit_transfer_benchmark_stage(t.job, count, bytes) } != 0
    {
        set(
            &mut t.response.error,
            b"Benchmark state could not be saved.",
        );
        return Err(result);
    }
    Ok(headers)
}

fn measure(
    t: &mut Transfer,
    out: *mut Json,
    count: c_uint,
    bytes: i64,
    duration: c_uint,
) -> c_uint {
    let began = orbit_transfer_clock();
    let bench = t.benchmark.as_ref().expect("benchmark configuration");
    if !benchmark_bounds(
        t.release().size,
        count,
        bytes,
        duration,
        bench.socket_buffer,
        bench.curl_buffer,
    ) || !unsafe { provider_supported(t.release.cast()) }
    {
        set(
            &mut t.response.error,
            b"Invalid bounded benchmark configuration.",
        );
        return 0;
    }
    let headers = match benchmark_preflight(t, count, bytes) {
        Ok(headers) => headers,
        Err(result) => return result,
    };
    bench_numbers(
        out,
        &[(c"preflightSeconds", orbit_transfer_clock() - began)],
    );
    t.probe = false;
    t.started = orbit_transfer_clock();
    let bench = t.benchmark.as_mut().expect("benchmark configuration");
    bench.span = bytes;
    bench.deadline = t.started + f64::from(duration);
    if !t.start_writer() {
        return 0;
    }
    let bench = t.benchmark.as_mut().expect("benchmark configuration");
    bench.metrics = unsafe { json::cJSON_AddArrayToObject(out, c"ranges".as_ptr()) };
    bench.samples = unsafe { json::cJSON_AddArrayToObject(out, c"speedSamples".as_ptr()) };
    bench.last_sample = t.started;
    sample(bench, 0.0);
    let result = unsafe { orbit_transfer_run_ranges((&raw mut *t).cast(), headers.0, false) };
    let ended = orbit_transfer_clock();
    let bench = t.benchmark.as_ref().expect("benchmark configuration");
    let time_limit =
        ended >= bench.deadline || result == TIMED_OUT && ended + 0.01 >= bench.deadline;
    unsafe {
        json::cJSON_AddBoolToObject(out, c"timeLimitReached".as_ptr(), c_int::from(time_limit))
    };
    bench_numbers(out, &[(c"networkSeconds", ended - t.started)]);
    sample(bench, ended - t.started);
    let writer = std::mem::replace(&mut t.writer, ptr::null_mut());
    let writer_ok = unsafe {
        transfer_writer_finish(
            writer,
            t.response.error.as_mut_ptr(),
            t.response.error.len(),
        )
    } == 0;
    unsafe {
        json::cJSON_AddBoolToObject(out, c"writerSucceeded".as_ptr(), c_int::from(writer_ok))
    };
    let elapsed = orbit_transfer_clock() - t.started;
    let received = unsafe { orbit_transfer_benchmark_job(t.job) }.received;
    bench_numbers(
        out,
        &[
            (c"transferSeconds", elapsed),
            (c"MBps", received as f64 / elapsed / 1_000_000.0),
        ],
    );
    if writer_ok
        && result == 0
        && received == bytes
        && let Some(hash) = sample_digest(t.fd, bytes)
    {
        unsafe {
            json::add_text(
                out,
                c"sampleSha256",
                CStr::from_bytes_with_nul_unchecked(&hash),
            )
        };
    }
    if writer_ok { result } else { WRITE_ERROR }
}

/// The caller owns an isolated queue job and an exclusive temporary file.
/// Remote response checks use the full source size. Only the local prefix is allocated.
#[unsafe(no_mangle)]
unsafe extern "C" fn transfer_benchmark(
    job: *mut c_void,
    fd: c_int,
    count: c_uint,
    bytes: i64,
    duration: c_uint,
    socket_buffer: c_long,
    curl_buffer: c_long,
) -> *mut Json {
    let release = unsafe { orbit_transfer_benchmark_job(job) }.release;
    let out = unsafe { json::cJSON_CreateObject() };
    let mut t = Transfer {
        job,
        fd,
        release,
        limit: unsafe { (*release).size },
        probe: true,
        benchmark: Some(Box::new(Benchmark {
            span: 0,
            deadline: 0.0,
            socket_buffer,
            curl_buffer,
            metrics: ptr::null_mut(),
            samples: ptr::null_mut(),
            last_sample: 0.0,
            enqueued: 0,
        })),
        ..Transfer::default()
    };
    t.response.length = -1;
    let result = measure(&mut t, out, count, bytes, duration);
    let job = unsafe { orbit_transfer_benchmark_job(job) };
    unsafe { json::add_text(out, c"error", text(&t.response.error)) };
    bench_numbers(
        out,
        &[
            (c"curlCode", f64::from(result)),
            (c"preflightStatus", t.response.status as f64),
            (c"retryAt", t.response.retry_at as f64),
            (c"bytes", job.received as f64),
            (c"connections", f64::from(count)),
            (c"socketBufferRequested", socket_buffer as f64),
            (c"curlBufferRequested", curl_buffer as f64),
            (c"peakBufferedBytes", job.peak as f64),
            (c"bufferWaitSeconds", job.wait_seconds),
            (c"writeSeconds", job.write_seconds),
            (c"syncSeconds", job.sync_seconds),
            (c"writeCalls", job.writes as f64),
            (c"syncCalls", job.syncs as f64),
        ],
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::fd::AsRawFd;

    #[test]
    fn benchmark_bounds_require_a_strict_prefix_and_known_buffer_sizes() {
        let mib = 1024 * 1024;
        assert!(benchmark_bounds(
            10 * mib,
            4,
            2 * mib,
            10,
            1024 * 1024,
            256 * 1024
        ));
        assert!(!benchmark_bounds(mib, 4, mib, 10, 0, 0));
        assert!(!benchmark_bounds(10 * mib, 3, mib, 10, 0, 0));
        assert!(!benchmark_bounds(10 * mib, 4, mib, 91, 0, 0));
        assert!(!benchmark_bounds(10 * mib, 4, mib, 10, 1, 0));
    }

    #[test]
    fn benchmark_digest_reads_only_the_requested_bytes() {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(b"sample but no suffix").unwrap();
        assert_eq!(
            sample_digest(file.as_raw_fd(), 6),
            Some(hex_digest(Sha256::digest(b"sample").into()))
        );
        assert!(sample_digest(file.as_raw_fd(), 30).is_none());
    }
}

fn hex_digest(digest: [u8; 32]) -> [u8; 65] {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut text = [0; 65];
    for (byte, pair) in digest.into_iter().zip(text[..64].as_chunks_mut::<2>().0) {
        pair[0] = HEX[usize::from(byte >> 4)];
        pair[1] = HEX[usize::from(byte & 15)];
    }
    text
}
