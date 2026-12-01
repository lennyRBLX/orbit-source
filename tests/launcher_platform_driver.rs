use std::ffi::CStr;

use orbit_archive::launcher::Registration;
use orbit_archive::launcher::platform::{Operations, Platform};

struct Mock {
    installer: String,
    user_result: i32,
    app_result: i32,
    install_result: i32,
    metadata: bool,
    metadata_after: i32,
    registered: bool,
    waits: i32,
}

impl Operations for Mock {
    fn kernel_symbol(&mut self, module: &CStr, nid: &CStr) -> bool {
        println!("mock kernel-handle -1 {}", module.to_string_lossy());
        println!("mock kernel-resolve -1 2 {}", nid.to_string_lossy());
        self.installer == "nid"
    }
    fn title_symbol(&mut self, symbol: &CStr) -> bool {
        println!("mock dlsym 1 {}", symbol.to_string_lossy());
        self.installer == "name" && symbol == c"sceAppInstUtilAppInstallTitleDir"
    }
    fn refresh_symbol(&mut self, symbol: &CStr) -> bool {
        println!("mock dlsym 1 {}", symbol.to_string_lossy());
        self.installer == "refresh"
    }
    fn initialize_user(&mut self) -> i32 {
        println!("mock user-init 0");
        self.user_result
    }
    fn initialize_app(&mut self) -> i32 {
        println!("mock appinst-init");
        self.app_result
    }
    fn terminate_app(&mut self) {
        println!("mock appinst-term");
    }
    fn terminate_user(&mut self) {
        println!("mock user-term");
    }
    fn metadata_missing(&self) -> bool {
        !self.metadata
    }
    fn wait_for_metadata(&mut self) {
        println!("mock sleep 0 250000000 0");
        self.waits += 1;
        if self.waits == self.metadata_after {
            self.metadata = true;
        }
    }
    fn title_exists(&mut self, symbol: &CStr, title: &CStr) -> bool {
        println!("mock dlsym 1 {}", symbol.to_string_lossy());
        println!("mock title-exists {}", title.to_string_lossy());
        self.registered
    }
    fn install_title(&mut self, title: &CStr, parent: &CStr) -> i32 {
        println!(
            "mock install-title {} {} 0",
            title.to_string_lossy(),
            parent.to_string_lossy()
        );
        self.install_result
    }
    fn refresh(&mut self) -> i32 {
        println!("mock refresh-system 0");
        if self.metadata_after == 0 {
            self.metadata = true;
        }
        self.install_result
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let [
        installer,
        user,
        app,
        install,
        metadata,
        metadata_after,
        registered,
    ] = args.as_slice()
    else {
        return Err("expected installer mode, three error codes and metadata settings".into());
    };
    let mut platform = Platform::new(Mock {
        installer: installer.clone(),
        user_result: user.parse()?,
        app_result: app.parse()?,
        install_result: install.parse()?,
        metadata: metadata == "1",
        metadata_after: metadata_after.parse()?,
        registered: registered == "1",
        waits: 0,
    });
    println!("mock ensure-at 42 /user/app");
    println!(
        "mock registration-missing {}",
        i32::from(platform.missing())
    );
    let result = platform.prepare().and_then(|()| platform.register());
    let status = if let Err(error) = result {
        let sys = match error.system {
            0 => "0",
            libc::ENOSYS => "ENOSYS",
            libc::ENOENT => "ENOENT",
            _ => "other",
        };
        println!(
            "mock error {} {sys} {:08x}",
            error.step, error.platform as u32
        );
        -1
    } else {
        1
    };
    let method = platform.method();
    drop(platform);
    println!("result {status} {}", method.name().to_string_lossy());
    Ok(())
}
