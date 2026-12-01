use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    io::{Cursor, Write},
    os::unix::ffi::OsStrExt,
    ptr::{self, NonNull},
    slice,
};

use super::{
    fs,
    transfer_curl::{cookie_record, enable_cookie_engine},
};

const MAX_ROWS: usize = 32;
const MAX_BYTES: usize = 32768;
const MAX_AGE: i64 = 20 * 366 * 86400;
const LINE_CAP: usize = 8704;
const SQLITE_OPEN_READONLY: c_int = 0x0000_0001;
const SQLITE_OPEN_PRIVATECACHE: c_int = 0x0004_0000;
const SQLITE_OPEN_NOFOLLOW: c_int = 0x0100_0000;
const SQLITE_DBCONFIG_DEFENSIVE: c_int = 1010;
const SQLITE_DBCONFIG_TRUSTED_SCHEMA: c_int = 1017;
const SQLITE_LIMIT_LENGTH: c_int = 0;
const SQLITE_ROW: c_int = 100;
const SQLITE_DONE: c_int = 101;

const VIKING_QUERY: &CStr = c"SELECT name,value,domain,path,expires,session,secure FROM Cookie WHERE domain IN ('vikingfile.com','.vikingfile.com','www.vikingfile.com','.www.vikingfile.com','vik1ngf1le.online','.vik1ngf1le.online') AND (session=1 OR expires>?) LIMIT 33";
const PSPKG_QUERY: &CStr = c"SELECT name,value,domain,path,expires,session,secure FROM Cookie WHERE domain IN ('pspkg.com','.pspkg.com') AND name IN ('PHPSESSID','csrf_token','cf_clearance','site_lang') AND (session=1 OR expires>?) LIMIT 33";
const PSPKG_TEST_QUERY: &CStr = c"SELECT name,value,domain,path,expires,session,secure FROM Cookie WHERE domain IN ('pspkg.com','.pspkg.com','127.0.0.1') AND name IN ('PHPSESSID','csrf_token','cf_clearance','site_lang') AND (session=1 OR expires>?) LIMIT 33";

unsafe extern "C" {
    fn sqlite3_open_v2(
        path: *const c_char,
        db: *mut *mut c_void,
        flags: c_int,
        vfs: *const c_char,
    ) -> c_int;
    fn sqlite3_close(database: *mut c_void) -> c_int;
    fn sqlite3_db_config(db: *mut c_void, config: c_int, ...) -> c_int;
    fn sqlite3_limit(db: *mut c_void, limit: c_int, value: c_int) -> c_int;
    fn sqlite3_busy_timeout(db: *mut c_void, milliseconds: c_int) -> c_int;
    fn sqlite3_progress_handler(
        db: *mut c_void,
        instructions: c_int,
        callback: unsafe extern "C" fn(*mut c_void) -> c_int,
        context: *mut c_void,
    );
    fn sqlite3_prepare_v2(
        db: *mut c_void,
        sql: *const c_char,
        len: c_int,
        statement: *mut *mut c_void,
        tail: *mut *const c_char,
    ) -> c_int;
    fn sqlite3_finalize(statement: *mut c_void) -> c_int;
    fn sqlite3_bind_int64(statement: *mut c_void, index: c_int, value: i64) -> c_int;
    fn sqlite3_step(statement: *mut c_void) -> c_int;
    fn sqlite3_column_text(statement: *mut c_void, column: c_int) -> *const u8;
    fn sqlite3_column_bytes(statement: *mut c_void, column: c_int) -> c_int;
    fn sqlite3_column_int(statement: *mut c_void, column: c_int) -> c_int;
    fn sqlite3_column_int64(statement: *mut c_void, column: c_int) -> i64;
    fn OPENSSL_cleanse(data: *mut c_void, size: usize);
    fn orbit_backend_test_mode() -> bool;
    fn probe_browser_user() -> c_int;
}

struct Database(NonNull<c_void>);
struct Statement<'a>(NonNull<c_void>, std::marker::PhantomData<&'a Database>);

impl Database {
    fn open(path: &CStr) -> Option<Self> {
        let mut database = ptr::null_mut();
        let status = unsafe {
            sqlite3_open_v2(
                path.as_ptr(),
                &mut database,
                SQLITE_OPEN_READONLY | SQLITE_OPEN_NOFOLLOW | SQLITE_OPEN_PRIVATECACHE,
                ptr::null(),
            )
        };
        let database = Self(NonNull::new(database)?);
        (status == 0).then_some(database)
    }

    fn prepare<'a>(&'a self, query: &CStr, now: i64) -> Option<Statement<'a>> {
        let mut statement = ptr::null_mut();
        let status = unsafe {
            sqlite3_prepare_v2(
                self.0.as_ptr(),
                query.as_ptr(),
                -1,
                &mut statement,
                ptr::null_mut(),
            )
        };
        let statement = Statement(NonNull::new(statement)?, std::marker::PhantomData);
        (status == 0 && unsafe { sqlite3_bind_int64(statement.0.as_ptr(), 1, now) } == 0)
            .then_some(statement)
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        unsafe { sqlite3_close(self.0.as_ptr()) };
    }
}

impl Drop for Statement<'_> {
    fn drop(&mut self) {
        unsafe { sqlite3_finalize(self.0.as_ptr()) };
    }
}

impl Statement<'_> {
    fn step(&mut self) -> c_int {
        unsafe { sqlite3_step(self.0.as_ptr()) }
    }

    fn text(&self, index: c_int) -> Option<&[u8]> {
        let value =
            NonNull::new(unsafe { sqlite3_column_text(self.0.as_ptr(), index) }.cast_mut())?;
        let size = unsafe { sqlite3_column_bytes(self.0.as_ptr(), index) };
        Some(unsafe { slice::from_raw_parts(value.as_ptr(), size as usize) })
    }

    fn int(&self, index: c_int) -> c_int {
        unsafe { sqlite3_column_int(self.0.as_ptr(), index) }
    }

    fn int64(&self, index: c_int) -> i64 {
        unsafe { sqlite3_column_int64(self.0.as_ptr(), index) }
    }
}

#[derive(Clone, Copy)]
enum Provider {
    Viking,
    Pspkg { test: bool },
}

impl Provider {
    fn query(self) -> &'static CStr {
        match self {
            Self::Viking => VIKING_QUERY,
            Self::Pspkg { test: false } => PSPKG_QUERY,
            Self::Pspkg { test: true } => PSPKG_TEST_QUERY,
        }
    }

    fn allows(self, domain: &[u8], name: &[u8]) -> bool {
        // Compare bytes again even if the database column uses a custom collation.
        match self {
            Self::Viking => matches!(
                domain,
                b"vikingfile.com"
                    | b".vikingfile.com"
                    | b"www.vikingfile.com"
                    | b".www.vikingfile.com"
                    | b"vik1ngf1le.online"
                    | b".vik1ngf1le.online"
            ),
            Self::Pspkg { test } => {
                (matches!(domain, b"pspkg.com" | b".pspkg.com") || (test && domain == b"127.0.0.1"))
                    && matches!(
                        name,
                        b"PHPSESSID" | b"csrf_token" | b"cf_clearance" | b"site_lang"
                    )
            }
        }
    }

    fn needs_session(self) -> bool {
        matches!(self, Self::Pspkg { .. })
    }
}

fn plain(bytes: &[u8], name: bool) -> bool {
    (1..=if name { 128 } else { 4096 }).contains(&bytes.len())
        && bytes.iter().all(|byte| {
            (0x21..=0x7e).contains(byte)
                && !b";\"\\,".contains(byte)
                && !(name && b"()<>@:/[]?={}".contains(byte))
        })
}

fn cookie_expiry(expires: i64, session: c_int, now: i64) -> Option<i64> {
    match session {
        1 => Some(0),
        0 => {
            let last = now.saturating_add(MAX_AGE);
            if now < expires && expires <= last {
                return Some(expires);
            }
            // PS5 WebKit's Cookie table stores persistent expiry in Unix
            // milliseconds. Older fixtures and other browsers use seconds.
            let seconds = expires / 1000;
            (now < seconds && seconds <= last).then_some(seconds)
        }
        _ => None,
    }
}

struct Cookie<'a> {
    name: &'a [u8],
    value: &'a [u8],
    domain: &'a [u8],
    path: &'a [u8],
    expires: i64,
    secure: bool,
}

impl<'a> Cookie<'a> {
    fn read(statement: &'a Statement<'_>, provider: Provider, now: i64) -> Option<Self> {
        let name = statement.text(0)?;
        let domain = statement.text(2)?;
        if !provider.allows(domain, name) || !plain(name, true) {
            return None;
        }
        let value = statement.text(1)?;
        let path = statement.text(3)?;
        let expires = statement.int64(4);
        let session = statement.int(5);
        let secure = statement.int(6);
        if !plain(value, false)
            || !path.starts_with(b"/")
            || !plain(path, false)
            || !matches!(secure, 0 | 1)
        {
            return None;
        }
        let expires = cookie_expiry(expires, session, now)?;
        Some(Self {
            name,
            value,
            domain,
            path,
            expires,
            secure: secure == 1,
        })
    }

    fn encode<'b>(&self, buffer: &'b mut [u8; LINE_CAP]) -> Option<&'b CStr> {
        let mut output = Cursor::new(&mut buffer[..]);
        let include_subdomains = if self.domain[0] == b'.' {
            "TRUE"
        } else {
            "FALSE"
        };
        let secure = if self.secure { "TRUE" } else { "FALSE" };
        output.write_all(self.domain).ok()?;
        write!(output, "\t{include_subdomains}\t").ok()?;
        output.write_all(self.path).ok()?;
        write!(output, "\t{secure}\t{}\t", self.expires).ok()?;
        output.write_all(self.name).ok()?;
        output.write_all(b"\t").ok()?;
        output.write_all(self.value).ok()?;
        output.write_all(b"\0").ok()?;
        let length = output.position() as usize;
        CStr::from_bytes_with_nul(&buffer[..length]).ok()
    }
}

unsafe extern "C" fn progress_budget(context: *mut c_void) -> c_int {
    let steps = unsafe { &mut *context.cast::<c_int>() };
    *steps -= 1;
    c_int::from(*steps <= 0)
}

fn apply(curl: *mut c_void, path: &CStr, now: i64, provider: Provider) -> Option<bool> {
    let mut steps: c_int = 2000;
    let database = Database::open(path)?;
    unsafe {
        sqlite3_db_config(
            database.0.as_ptr(),
            SQLITE_DBCONFIG_DEFENSIVE,
            1,
            ptr::null_mut::<c_int>(),
        );
        sqlite3_db_config(
            database.0.as_ptr(),
            SQLITE_DBCONFIG_TRUSTED_SCHEMA,
            0,
            ptr::null_mut::<c_int>(),
        );
        sqlite3_limit(database.0.as_ptr(), SQLITE_LIMIT_LENGTH, MAX_BYTES as c_int);
        sqlite3_busy_timeout(database.0.as_ptr(), 150);
        sqlite3_progress_handler(
            database.0.as_ptr(),
            100,
            progress_budget,
            (&mut steps as *mut c_int).cast(),
        );
    }
    // Read the regular SQLite database and its WAL. An immutable URI would miss recent sign-ins.
    let mut statement = database.prepare(provider.query(), now)?;
    let mut count = 0;
    let mut bytes = 0;
    let mut has_session = false;
    loop {
        match statement.step() {
            SQLITE_ROW => {}
            SQLITE_DONE => return Some(count > 0 && (!provider.needs_session() || has_session)),
            _ => return None,
        }
        let Some(cookie) = Cookie::read(&statement, provider, now) else {
            continue;
        };
        count += 1;
        if count > MAX_ROWS {
            return None;
        }
        has_session |= cookie.name == b"PHPSESSID";
        let mut buffer = [0; LINE_CAP];
        let added = cookie.encode(&mut buffer).is_some_and(|line| {
            bytes += line.count_bytes();
            bytes <= MAX_BYTES && unsafe { cookie_record(curl, line) }
        });
        unsafe { OPENSSL_cleanse(buffer.as_mut_ptr().cast(), buffer.len()) };
        if !added {
            return None;
        }
    }
}

fn read_cookies(curl: *mut c_void, path: &CStr, now: i64, provider: Provider) -> bool {
    if curl.is_null()
        || !fs::metadata(libc::AT_FDCWD, Some(path)).is_ok_and(|metadata| {
            metadata.is_file() && (512..=8 * 1024 * 1024).contains(&metadata.size)
        })
    {
        return false;
    }
    let ok = apply(curl, path, now, provider).unwrap_or(false);
    if !ok {
        unsafe { cookie_record(curl, c"ALL") };
    }
    ok
}

#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn viking_read_cookies(
    curl: *mut c_void,
    path: *const c_char,
    now: libc::time_t,
) -> bool {
    if path.is_null() {
        return false;
    }
    read_cookies(curl, unsafe { CStr::from_ptr(path) }, now, Provider::Viking)
}

#[unsafe(no_mangle)]
pub(super) extern "C" fn pspkg_apply_browser_cookies(curl: *mut c_void, user: c_int, native: bool) -> bool {
    let test = unsafe { orbit_backend_test_mode() };
    let path = if test {
        if user != 1 {
            return false;
        }
        std::env::var_os("ORBIT_TEST_PSPKG_COOKIES")
            .and_then(|path| CString::new(path.as_os_str().as_bytes()).ok())
    } else {
        if user < 0 || user != unsafe { probe_browser_user() } {
            return false;
        }
        let browser = if native {
            "common_dialog/webbrowser"
        } else {
            "shell"
        };
        CString::new(format!(
            "/user/home/{user:08x}/webkit/{browser}/NKCookie.jar.db"
        ))
        .ok()
    };
    let Some(path) = path else { return false };
    !curl.is_null()
        && unsafe { enable_cookie_engine(curl) }
        && read_cookies(
            curl,
            &path,
            unsafe { libc::time(ptr::null_mut()) },
            Provider::Pspkg { test },
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_webkit_millisecond_expiry_and_second_expiry() {
        let now = 1_796_139_557;
        assert_eq!(cookie_expiry(now + 3600, 0, now), Some(now + 3600));
        assert_eq!(cookie_expiry((now + 3600) * 1000, 0, now), Some(now + 3600));
        assert_eq!(cookie_expiry((now - 1) * 1000, 0, now), None);
        assert_eq!(cookie_expiry((now + MAX_AGE + 1) * 1000, 0, now), None);
        assert_eq!(cookie_expiry(0, 1, now), Some(0));
    }

    #[test]
    fn admits_only_the_named_domains_and_provider_cookies() {
        assert!(Provider::Viking.allows(b".www.vikingfile.com", b"PHPSESSID"));
        assert!(!Provider::Viking.allows(b"www.vikingfile.com.other.example", b"PHPSESSID"));
        assert!(!Provider::Viking.allows(b"vikingfile.com ", b"PHPSESSID"));
        assert!(!Provider::Viking.allows(b"vikingfile.com\0", b"PHPSESSID"));
        assert!(Provider::Pspkg { test: false }.allows(b".pspkg.com", b"csrf_token"));
        assert!(!Provider::Pspkg { test: false }.allows(b"pspkg.com", b"other"));
        assert!(!Provider::Pspkg { test: false }.allows(b"127.0.0.1", b"PHPSESSID"));
        assert!(Provider::Pspkg { test: true }.allows(b"127.0.0.1", b"PHPSESSID"));
    }

    #[test]
    fn validates_cookie_text_and_writes_a_netscape_line() {
        for bad in [
            b"abc\0def".as_slice(),
            b"abc\tdef",
            b"test;value",
            b"test,value",
            b"",
        ] {
            assert!(!plain(bad, false));
        }
        assert!(plain(b"/account?format=value", false));
        assert!(!plain(b"name=bad", true));
        let cookie = Cookie {
            name: b"PHPSESSID",
            value: b"synthetic-value",
            domain: b".vikingfile.com",
            path: b"/account",
            expires: 100,
            secure: true,
        };
        let mut buffer = [0; LINE_CAP];
        assert_eq!(
            cookie.encode(&mut buffer),
            Some(c".vikingfile.com\tTRUE\t/account\tTRUE\t100\tPHPSESSID\tsynthetic-value")
        );
    }
}
