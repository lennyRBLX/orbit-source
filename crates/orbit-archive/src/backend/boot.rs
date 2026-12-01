//! Shared startup configuration and argument handling for the desktop and PS5 entry point.
use std::{
    ffi::{CStr, c_char, c_int, c_uint},
    io::{self, Write},
    ptr::{self, NonNull},
    slice,
};

use super::{
    autoboot::read_regular_file,
    service::{ServiceConfig, orbit_service_run},
};

const MAX_IMAGE: usize = 64 * 1024 * 1024;

#[repr(C)]
struct Platform {
    runtime: *const u8,
    runtime_size: usize,
    worker_stack: usize,
    workers: c_uint,
    port: c_int,
    desktop: bool,
    launcher: bool,
    catalogue_capacity: usize,
}

#[repr(C)]
struct Startup {
    state: *const c_char,
    storage: *const c_char,
    catalogue: *const c_char,
    system_root: *const c_char,
    port: c_int,
    desktop: bool,
    listen_all: bool,
    autoboot: bool,
}

unsafe extern "C" {
    fn orbit_boot_apply(config: *const Startup) -> *const c_char;
    fn orbit_service_trace(step: *const c_char, status: c_int);
    fn catalog_init() -> c_int;
}

struct Runtime {
    bytes: NonNull<u8>,
    length: usize,
}

impl Runtime {
    fn read(path: &CStr) -> Result<Self, errno::Errno> {
        let mut data = ptr::null_mut();
        let mut length = 0;
        if unsafe { read_regular_file(path.as_ptr(), MAX_IMAGE, &mut data, &mut length) } != 0 {
            return Err(errno::errno());
        }
        let bytes = NonNull::new(data).ok_or(errno::Errno(libc::EIO))?;
        Ok(Self { bytes, length })
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        unsafe { libc::free(self.bytes.as_ptr().cast()) };
    }
}

struct Options<'a> {
    state: &'a CStr,
    storage: &'a CStr,
    catalogue: &'a CStr,
    system_root: &'a CStr,
    port: c_int,
    listen_all: bool,
    autoboot: bool,
    runtime: Option<Runtime>,
}

enum Error<'a> {
    Argument(&'a CStr),
    Catalogue,
    Runtime(errno::Errno),
}

impl<'a> Options<'a> {
    fn new(port: c_int, desktop: bool) -> Self {
        Self {
            state: if desktop {
                c".state"
            } else {
                c"/data/orbit-store"
            },
            storage: c"",
            catalogue: c"",
            system_root: c"",
            port,
            listen_all: false,
            autoboot: !desktop,
            runtime: None,
        }
    }

    fn desktop_arguments(
        &mut self,
        args: impl IntoIterator<Item = &'a CStr>,
        catalogue_capacity: usize,
    ) -> Result<(), Error<'a>> {
        let mut args = args.into_iter();
        while let Some(option) = args.next() {
            let mut value = || args.next().ok_or(Error::Argument(option));
            match option.to_bytes() {
                b"--state" => self.state = value()?,
                b"--storage" => self.storage = value()?,
                // Match the previous CLI's decimal-prefix interpretation.
                b"--port" => self.port = unsafe { libc::atoi(value()?.as_ptr()) },
                b"--catalogue-file" => {
                    let url = value()?;
                    let bytes = url.to_bytes();
                    if !bytes.starts_with(b"file:///")
                        || bytes.iter().any(|b| matches!(b, b'?' | b'#'))
                        || bytes.len() >= catalogue_capacity
                    {
                        return Err(Error::Catalogue);
                    }
                    self.catalogue = url;
                }
                b"--listen-all" => self.listen_all = true,
                b"--system-root" => {
                    self.system_root = value()?;
                    self.autoboot = true;
                }
                b"--runtime-image" => {
                    self.runtime = Some(Runtime::read(value()?).map_err(Error::Runtime)?)
                }
                _ => return Err(Error::Argument(option)),
            }
        }
        Ok(())
    }

    fn startup(&self, desktop: bool) -> Startup {
        Startup {
            state: self.state.as_ptr(),
            storage: self.storage.as_ptr(),
            catalogue: self.catalogue.as_ptr(),
            system_root: self.system_root.as_ptr(),
            port: self.port,
            desktop,
            listen_all: self.listen_all,
            autoboot: self.autoboot,
        }
    }
}

fn report(error: Error<'_>) {
    match error {
        Error::Argument(arg) => {
            let mut stderr = io::stderr().lock();
            let _ = stderr.write_all(b"Unknown argument: ");
            let _ = stderr.write_all(arg.to_bytes());
            let _ = stderr.write_all(b"\n");
        }
        Error::Catalogue => eprintln!("--catalogue-file requires an absolute file URL."),
        Error::Runtime(error) => {
            errno::set_errno(error);
            unsafe { libc::perror(c"runtime image".as_ptr()) };
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn orbit_boot_run(
    argc: c_int,
    argv: *const *const c_char,
    input: *const Platform,
) -> c_int {
    let platform = unsafe { &*input };
    let mut options = Options::new(platform.port, platform.desktop);
    if platform.desktop && argc > 1 {
        let args = unsafe { slice::from_raw_parts(argv, argc as usize) };
        let args = args[1..]
            .iter()
            .map(|&value| unsafe { CStr::from_ptr(value) });
        if let Err(error) = options.desktop_arguments(args, platform.catalogue_capacity) {
            report(error);
            return 1;
        }
    }
    let state_directory = unsafe { orbit_boot_apply(&options.startup(platform.desktop)) };
    unsafe { orbit_service_trace(c"main: catalogue".as_ptr(), 0) };
    if !(1024..=65535).contains(&options.port) || unsafe { catalog_init() } != 0 {
        eprintln!("Invalid configuration/catalogue.");
        return 1;
    }
    if !super::boot_fixture::apply() {
        return 1;
    }
    let (runtime, runtime_size) = options
        .runtime
        .as_ref()
        .map_or((platform.runtime, platform.runtime_size), |image| {
            (image.bytes.as_ptr().cast_const(), image.length)
        });
    let config = ServiceConfig {
        state_directory,
        runtime,
        runtime_size,
        worker_stack: platform.worker_stack,
        workers: platform.workers,
        port: options.port,
        desktop: platform.desktop,
        launcher: platform.launcher,
    };
    unsafe { orbit_service_run(&config) }
}
