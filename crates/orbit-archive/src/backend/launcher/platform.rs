use std::ffi::CStr;
use std::io::{self, Write};

use super::{Error, Registration};

const MODULE: &CStr = c"libSceAppInstUtil.sprx";
const TITLE_NID: &CStr = c"Wudg3Xe3heE";
const TITLE_SYMBOL: &CStr = c"sceAppInstUtilAppInstallTitleDir";
const REFRESH_SYMBOL: &CStr = c"sceAppInstUtilAppInstallAll";
const EXISTS_SYMBOL: &CStr = c"sceAppInstUtilAppExists";
const ALREADY_INSTALLED: i32 = 0x8099_0002_u32 as i32;

pub trait Operations {
    fn kernel_symbol(&mut self, module: &CStr, nid: &CStr) -> bool;
    fn title_symbol(&mut self, symbol: &CStr) -> bool;
    fn refresh_symbol(&mut self, symbol: &CStr) -> bool;
    fn initialize_user(&mut self) -> i32;
    fn initialize_app(&mut self) -> i32;
    fn terminate_app(&mut self);
    fn terminate_user(&mut self);
    fn metadata_missing(&self) -> bool;
    fn wait_for_metadata(&mut self);
    fn title_exists(&mut self, symbol: &CStr, title: &CStr) -> bool;
    fn install_title(&mut self, title: &CStr, parent: &CStr) -> i32;
    fn refresh(&mut self) -> i32;
}

#[derive(Clone, Copy)]
pub enum Method {
    NotNeeded,
    TitleDirectory,
    SystemRefresh,
    Unavailable,
}

impl Method {
    pub const fn name(self) -> &'static CStr {
        match self {
            Self::NotNeeded => c"not-needed",
            Self::TitleDirectory => c"title-directory",
            Self::SystemRefresh => c"system-refresh",
            Self::Unavailable => c"unavailable",
        }
    }
}

pub struct Platform<O: Operations> {
    ops: O,
    method: Method,
    user: bool,
    app: bool,
}

impl<O: Operations> Platform<O> {
    pub fn new(ops: O) -> Self {
        Self {
            ops,
            method: Method::NotNeeded,
            user: false,
            app: false,
        }
    }

    pub fn method(&self) -> Method {
        self.method
    }

    fn refreshed(&mut self) -> bool {
        for _ in 0..20 {
            if !self.ops.metadata_missing() {
                return true;
            }
            self.ops.wait_for_metadata();
        }
        !self.ops.metadata_missing() || self.ops.title_exists(EXISTS_SYMBOL, super::TITLE)
    }
}

impl<O: Operations> Drop for Platform<O> {
    fn drop(&mut self) {
        if self.app {
            self.ops.terminate_app();
        }
        if self.user {
            self.ops.terminate_user();
        }
    }
}

impl<O: Operations> Registration for Platform<O> {
    fn missing(&self) -> bool {
        self.ops.metadata_missing()
    }

    fn prepare(&mut self) -> Result<(), Error> {
        self.method = if self.ops.kernel_symbol(MODULE, TITLE_NID)
            || self.ops.title_symbol(TITLE_NID)
            || self.ops.title_symbol(TITLE_SYMBOL)
        {
            Method::TitleDirectory
        } else if self.ops.refresh_symbol(REFRESH_SYMBOL) {
            Method::SystemRefresh
        } else {
            Method::Unavailable
        };
        if matches!(self.method, Method::Unavailable) {
            return Err(Error::system(
                "title-registration-unavailable",
                libc::ENOSYS,
            ));
        }
        let result = self.ops.initialize_user();
        self.user = result == 0;
        if result != 0 {
            let _ = writeln!(
                io::stdout(),
                "Orbit launcher user service: 0x{:x}",
                result as u32
            );
        }
        let platform = self.ops.initialize_app();
        if platform != 0 {
            return Err(Error {
                step: "initialize-appinst",
                system: 0,
                platform,
            });
        }
        self.app = true;
        Ok(())
    }

    fn register(&mut self) -> Result<(), Error> {
        let title = matches!(self.method, Method::TitleDirectory);
        let platform = if title {
            self.ops.install_title(super::TITLE, c"/user/app/")
        } else {
            self.ops.refresh()
        };
        // Payload loaders can close stdout while registration is still running.
        let _ = writeln!(
            io::stdout(),
            "Orbit launcher registration ({}): 0x{:08x}",
            self.method.name().to_string_lossy(),
            platform as u32
        );
        if platform == 0 {
            if !title && !self.refreshed() {
                return Err(Error::system("check-refreshed-title", libc::ENOENT));
            }
            return Ok(());
        }
        let step = if !title {
            "refresh-system-apps"
        } else if platform == ALREADY_INSTALLED {
            if !self.missing() {
                return Ok(());
            }
            "check-registered-title"
        } else {
            "register-title"
        };
        Err(Error {
            step,
            system: 0,
            platform,
        })
    }
}
