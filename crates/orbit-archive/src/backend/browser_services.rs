// The browser starts asynchronously, so keep the lazily opened service modules
// loaded for the life of the process.
#[cfg(all(feature = "ps5", target_os = "freebsd"))]
mod ps5 {
    use std::{
        ffi::{CStr, c_char, c_int, c_void},
        ptr,
        sync::Mutex,
    };

    type Initialize = unsafe extern "C" fn(*mut c_void) -> c_int;
    type Terminate = unsafe extern "C" fn() -> c_int;
    type Foreground = unsafe extern "C" fn(*mut c_int) -> c_int;
    type Launch = unsafe extern "C" fn(*const c_char, *mut c_void) -> c_int;

    unsafe extern "C" {
        fn diagnostics_stage(phase: *const c_char, status: *const c_char, result: c_int);
    }

    fn stage(phase: &CStr, status: &CStr, result: c_int) {
        unsafe { diagnostics_stage(phase.as_ptr(), status.as_ptr(), result) };
    }

    fn finish(phase: &CStr, result: c_int) {
        stage(phase, if result == 0 { c"ok" } else { c"error" }, result);
    }

    #[derive(Default)]
    struct Module(usize);

    impl Module {
        fn open(&mut self, name: &CStr) -> bool {
            if self.0 == 0 {
                self.0 = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) }
                    .expose_provenance();
            }
            self.0 != 0
        }

        fn symbol(&self, name: &CStr) -> *mut c_void {
            // Only called after open succeeds. The process retains the handle.
            unsafe { libc::dlsym(ptr::with_exposed_provenance_mut(self.0), name.as_ptr()) }
        }
    }

    struct Services {
        system: Module,
        user: Module,
    }

    struct UserSession {
        initialize: Initialize,
        terminate: Terminate,
    }

    static SERVICES: Mutex<Services> = Mutex::new(Services {
        system: Module(0),
        user: Module(0),
    });

    impl Services {
        fn load(&mut self) -> Result<UserSession, c_int> {
            if !self.system.open(c"libSceSystemService.sprx") {
                return Err(-1);
            }
            if !self.user.open(c"libSceUserService.sprx") {
                return Err(-2);
            }
            let initialize = self.user.symbol(c"sceUserServiceInitialize");
            let terminate = self.user.symbol(c"sceUserServiceTerminate");
            if initialize.is_null() || terminate.is_null() {
                return Err(-3);
            }
            // These names identify functions with the PS5 user-service ABI.
            Ok(UserSession {
                initialize: unsafe { std::mem::transmute::<*mut c_void, Initialize>(initialize) },
                terminate: unsafe { std::mem::transmute::<*mut c_void, Terminate>(terminate) },
            })
        }
    }

    #[unsafe(no_mangle)]
    extern "C" fn probe_browser_user() -> c_int {
        let mut services = SERVICES.lock().unwrap_or_else(|error| error.into_inner());
        let Ok(session) = services.load() else {
            return -1;
        };
        let foreground = services.user.symbol(c"sceUserServiceGetForegroundUser");
        if foreground.is_null() {
            return -1;
        }
        let foreground = unsafe { std::mem::transmute::<*mut c_void, Foreground>(foreground) };
        let initialized = unsafe { (session.initialize)(ptr::null_mut()) } == 0;
        let mut user = -1;
        if unsafe { foreground(&mut user) } != 0 {
            user = -1;
        }
        if initialized {
            unsafe { (session.terminate)() };
        }
        user
    }

    #[unsafe(no_mangle)]
    unsafe extern "C" fn probe_browser_open(url: *const c_char) -> c_int {
        if url.is_null() || unsafe { *url } == 0 {
            return -1;
        }
        let mut services = SERVICES.lock().unwrap_or_else(|error| error.into_inner());
        stage(c"browser-modules", c"started", 0);
        let session = match services.load() {
            Ok(session) => session,
            Err(error) => {
                finish(c"browser-modules", error);
                return error;
            }
        };
        let launch = services.system.symbol(c"sceSystemServiceLaunchWebBrowser");
        if launch.is_null() {
            finish(c"browser-modules", -3);
            return -3;
        }
        let launch = unsafe { std::mem::transmute::<*mut c_void, Launch>(launch) };
        finish(c"browser-modules", 0);
        stage(c"browser-user-service", c"started", 0);
        let result = unsafe { (session.initialize)(ptr::null_mut()) };
        finish(c"browser-user-service", result);
        if result != 0 {
            return result;
        }
        stage(c"browser-launch", c"started", 0);
        let result = unsafe { launch(url, ptr::null_mut()) };
        finish(c"browser-launch", result);
        stage(c"browser-user-cleanup", c"started", 0);
        finish(c"browser-user-cleanup", unsafe { (session.terminate)() });
        result
    }
}

#[cfg(not(all(feature = "ps5", target_os = "freebsd")))]
mod desktop {
    use std::ffi::{c_char, c_int};

    #[unsafe(no_mangle)]
    extern "C" fn probe_browser_open(_: *const c_char) -> c_int {
        -1
    }

    #[unsafe(no_mangle)]
    extern "C" fn probe_browser_user() -> c_int {
        -1
    }
}
