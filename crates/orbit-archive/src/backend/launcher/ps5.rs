use std::cell::{Cell, RefCell};
use std::ffi::{CStr, c_char, c_int, c_void};
use std::io::{self, Write};
use std::os::fd::{BorrowedFd, RawFd};
use std::ptr;
use std::time::Duration;

use super::platform::{Method, Operations, Platform};
use super::{ensure_at, fs};

type InstallTitle = unsafe extern "C" fn(*const c_char, *const c_char, *mut c_void) -> c_int;
type Refresh = unsafe extern "C" fn(*mut c_void) -> c_int;
type Exists = unsafe extern "C" fn(*const c_char, *mut c_int) -> c_int;

unsafe extern "C" {
    fn kernel_dynlib_handle(pid: c_int, name: *const c_char, handle: *mut u32) -> c_int;
    fn kernel_dynlib_resolve(pid: c_int, handle: u32, nid: *const c_char) -> isize;
    fn sceUserServiceInitialize(options: *mut c_void) -> c_int;
    fn sceUserServiceTerminate() -> c_int;
    fn sceAppInstUtilInitialize() -> c_int;
    fn sceAppInstUtilTerminate() -> c_int;
    fn orbit_appinst_refresh_address() -> *mut c_void;
}

// Keep the optional SDK import weak so firmware without it can boot Orbit.
std::arch::global_asm!(
    ".weak sceAppInstUtilAppInstallAll",
    ".globl orbit_appinst_refresh_address",
    "orbit_appinst_refresh_address:",
    "mov rax, qword ptr [rip + sceAppInstUtilAppInstallAll@GOTPCREL]",
    "ret",
);

#[derive(Default)]
struct Native {
    title: Option<InstallTitle>,
    refresh: Option<Refresh>,
}

impl Operations for Native {
    fn kernel_symbol(&mut self, module: &CStr, nid: &CStr) -> bool {
        let mut handle = 0;
        if unsafe { kernel_dynlib_handle(-1, module.as_ptr(), &mut handle) } == 0 {
            let address = unsafe { kernel_dynlib_resolve(-1, handle, nid.as_ptr()) };
            if address != 0 {
                self.title = Some(unsafe { std::mem::transmute::<isize, InstallTitle>(address) });
            }
        }
        self.title.is_some()
    }

    fn title_symbol(&mut self, symbol: &CStr) -> bool {
        let address = unsafe { libc::dlsym(libc::RTLD_DEFAULT, symbol.as_ptr()) };
        if !address.is_null() {
            self.title = Some(unsafe { std::mem::transmute::<*mut c_void, InstallTitle>(address) });
        }
        self.title.is_some()
    }

    fn refresh_symbol(&mut self, symbol: &CStr) -> bool {
        let mut address = unsafe { orbit_appinst_refresh_address() };
        if address.is_null() {
            address = unsafe { libc::dlsym(libc::RTLD_DEFAULT, symbol.as_ptr()) };
        }
        if !address.is_null() {
            self.refresh = Some(unsafe { std::mem::transmute::<*mut c_void, Refresh>(address) });
        }
        self.refresh.is_some()
    }

    fn initialize_user(&mut self) -> i32 {
        unsafe { sceUserServiceInitialize(ptr::null_mut()) }
    }
    fn initialize_app(&mut self) -> i32 {
        unsafe { sceAppInstUtilInitialize() }
    }
    fn terminate_app(&mut self) {
        unsafe { sceAppInstUtilTerminate() };
    }
    fn terminate_user(&mut self) {
        unsafe { sceUserServiceTerminate() };
    }

    fn metadata_missing(&self) -> bool {
        match fs::metadata(libc::AT_FDCWD, Some(c"/user/appmeta/ORBT00001/param.json")) {
            Ok(info) => !info.is_file() || info.size == 0,
            Err(error) => {
                error.raw_os_error() == Some(libc::ENOENT)
                    && fs::metadata(libc::AT_FDCWD, Some(c"/user/appmeta"))
                        .is_ok_and(|info| info.is_dir())
            }
        }
    }

    fn wait_for_metadata(&mut self) {
        std::thread::sleep(Duration::from_millis(250));
    }

    fn title_exists(&mut self, symbol: &CStr, title: &CStr) -> bool {
        let address = unsafe { libc::dlsym(libc::RTLD_DEFAULT, symbol.as_ptr()) };
        if address.is_null() {
            return false;
        }
        let exists = unsafe { std::mem::transmute::<*mut c_void, Exists>(address) };
        let mut registered = 0;
        let result = unsafe { exists(title.as_ptr(), &mut registered) };
        let _ = writeln!(
            io::stdout(),
            "Orbit launcher title status: 0x{:08x}, registered={}",
            result as u32,
            i32::from(registered != 0)
        );
        result == 0 && registered != 0
    }

    fn install_title(&mut self, title: &CStr, parent: &CStr) -> i32 {
        self.title.map_or(-1, |install| unsafe {
            install(title.as_ptr(), parent.as_ptr(), ptr::null_mut())
        })
    }

    fn refresh(&mut self) -> i32 {
        self.refresh
            .map_or(-1, |refresh| unsafe { refresh(ptr::null_mut()) })
    }
}

thread_local! {
    static LAST_ERROR: RefCell<[u8; 192]> = const { RefCell::new([0; 192]) };
    static METHOD: Cell<Method> = const { Cell::new(Method::NotNeeded) };
}

#[unsafe(no_mangle)]
extern "C" fn orbit_launcher_last_error() -> *const c_char {
    LAST_ERROR.with(|error| error.borrow().as_ptr().cast())
}

#[unsafe(no_mangle)]
extern "C" fn orbit_launcher_registration_method() -> *const c_char {
    METHOD.with(|method| method.get().name().as_ptr())
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_launcher_ensure(state: RawFd) -> c_int {
    METHOD.with(|method| method.set(Method::NotNeeded));
    let result = std::panic::catch_unwind(|| {
        let mut platform = Platform::new(Native::default());
        let result = ensure_at(
            unsafe { BorrowedFd::borrow_raw(state) },
            c"/user/app",
            &mut platform,
        );
        METHOD.with(|method| method.set(platform.method()));
        result
    });
    let (code, message) = match result {
        Ok(Ok(registered)) => (i32::from(registered), String::new()),
        Ok(Err(error)) => (-1, error.to_string()),
        Err(_) => (-1, "launcher failed unexpectedly".into()),
    };
    LAST_ERROR.with(|buffer| {
        let mut buffer = buffer.borrow_mut();
        let length = message.len().min(buffer.len() - 1);
        buffer[..length].copy_from_slice(&message.as_bytes()[..length]);
        buffer[length] = 0;
    });
    if code < 0 {
        let _ = writeln!(
            io::stdout(),
            "Orbit launcher is not ready: {message}. Server remains available."
        );
    }
    code
}
