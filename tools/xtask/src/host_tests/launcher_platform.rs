use anyhow::{Result, ensure};
use std::process::Command;

const INSTALL_TITLE: &str = "install-title ORBT00001 /user/app/ 0";
const USER_INIT: &str = "user-init 0";
const APPINST_INIT: &str = "appinst-init";
const APPINST_TERM: &str = "appinst-term";
const USER_TERM: &str = "user-term";
const REFRESH: &str = "refresh-system 0";
const EXISTS: &str = "title-exists ORBT00001";
const ALREADY_INSTALLED: i32 = 0x8099_0002_u32 as i32;

#[derive(Clone, Copy)]
struct Platform {
    installer: &'static str,
    user_result: i32,
    appinst_result: i32,
    install_result: i32,
    metadata: bool,
    metadata_after: i32,
    registered: bool,
}

const NATIVE: Platform = Platform {
    installer: "nid",
    user_result: 0,
    appinst_result: 0,
    install_result: 0,
    metadata: false,
    metadata_after: -1,
    registered: false,
};
const SYSTEM: Platform = Platform {
    installer: "refresh",
    ..NATIVE
};

struct Case {
    label: &'static str,
    platform: Platform,
    result: &'static str,
    events: &'static [&'static str],
    waits: usize,
}

pub(super) fn run() -> Result<()> {
    let cases = [
        Case {
            label: "native NID",
            platform: NATIVE,
            result: "result 1 title-directory",
            events: &[
                USER_INIT,
                APPINST_INIT,
                INSTALL_TITLE,
                APPINST_TERM,
                USER_TERM,
            ],
            waits: 0,
        },
        Case {
            label: "named installer already registered",
            platform: Platform {
                installer: "name",
                install_result: ALREADY_INSTALLED,
                metadata: true,
                ..NATIVE
            },
            result: "result 1 title-directory",
            events: &[
                USER_INIT,
                APPINST_INIT,
                INSTALL_TITLE,
                APPINST_TERM,
                USER_TERM,
            ],
            waits: 0,
        },
        Case {
            label: "missing installer",
            platform: Platform {
                installer: "missing",
                ..NATIVE
            },
            result: "result -1 unavailable",
            events: &["error title-registration-unavailable ENOSYS 00000000"],
            waits: 0,
        },
        Case {
            label: "already active user service",
            platform: Platform {
                user_result: 1,
                ..NATIVE
            },
            result: "result 1 title-directory",
            events: &[USER_INIT, APPINST_INIT, INSTALL_TITLE, APPINST_TERM],
            waits: 0,
        },
        Case {
            label: "app installer initialization failure",
            platform: Platform {
                appinst_result: 17,
                ..NATIVE
            },
            result: "result -1 title-directory",
            events: &[
                USER_INIT,
                APPINST_INIT,
                "error initialize-appinst 0 00000011",
                USER_TERM,
            ],
            waits: 0,
        },
        Case {
            label: "stale installation registration",
            platform: Platform {
                install_result: ALREADY_INSTALLED,
                ..NATIVE
            },
            result: "result -1 title-directory",
            events: &[
                USER_INIT,
                APPINST_INIT,
                INSTALL_TITLE,
                "error check-registered-title 0 80990002",
                APPINST_TERM,
                USER_TERM,
            ],
            waits: 0,
        },
        Case {
            label: "system refresh",
            platform: Platform {
                metadata_after: 0,
                ..SYSTEM
            },
            result: "result 1 system-refresh",
            events: &[USER_INIT, APPINST_INIT, REFRESH, APPINST_TERM, USER_TERM],
            waits: 0,
        },
        Case {
            label: "system refresh failure",
            platform: Platform {
                install_result: 29,
                ..SYSTEM
            },
            result: "result -1 system-refresh",
            events: &[
                USER_INIT,
                APPINST_INIT,
                REFRESH,
                "error refresh-system-apps 0 0000001d",
                APPINST_TERM,
                USER_TERM,
            ],
            waits: 0,
        },
        Case {
            label: "system refresh without registration",
            platform: SYSTEM,
            result: "result -1 system-refresh",
            events: &[
                USER_INIT,
                APPINST_INIT,
                REFRESH,
                EXISTS,
                "error check-refreshed-title ENOENT 00000000",
                APPINST_TERM,
                USER_TERM,
            ],
            waits: 20,
        },
        Case {
            label: "system refresh with delayed metadata",
            platform: Platform {
                metadata_after: 3,
                ..SYSTEM
            },
            result: "result 1 system-refresh",
            events: &[USER_INIT, APPINST_INIT, REFRESH, APPINST_TERM, USER_TERM],
            waits: 3,
        },
        Case {
            label: "system refresh with registration and no metadata",
            platform: Platform {
                registered: true,
                ..SYSTEM
            },
            result: "result 1 system-refresh",
            events: &[
                USER_INIT,
                APPINST_INIT,
                REFRESH,
                EXISTS,
                APPINST_TERM,
                USER_TERM,
            ],
            waits: 20,
        },
    ];
    for case in cases {
        case.check()?;
    }
    println!("Launcher platform registration and service lifetimes passed");
    Ok(())
}

impl Case {
    fn check(self) -> Result<()> {
        let Platform {
            installer,
            user_result,
            appinst_result,
            install_result,
            metadata,
            metadata_after,
            registered,
        } = self.platform;
        let output = Command::new("build/orbit-launcher-platform-test")
            .arg(installer)
            .args(
                [
                    user_result,
                    appinst_result,
                    install_result,
                    i32::from(metadata),
                    metadata_after,
                    i32::from(registered),
                ]
                .map(|n| n.to_string()),
            )
            .output()?;
        let log = String::from_utf8(output.stdout)?;
        let label = self.label;
        ensure!(
            output.status.success(),
            "{label}: {}\n{log}",
            String::from_utf8_lossy(&output.stderr)
        );
        ensure!(
            log.lines().last() == Some(self.result),
            "{label}: expected {}\n{log}",
            self.result
        );
        let mut events = Vec::new();
        let mut symbols = Vec::new();
        let mut waits = 0;
        for call in log.lines().filter_map(|line| line.strip_prefix("mock ")) {
            match call {
                "lstat /user/appmeta/ORBT00001/param.json" | "lstat /user/appmeta" => (),
                "sleep 0 250000000 0" => waits += 1,
                _ if call.starts_with("dlsym ") => symbols.push(call),
                _ => {
                    if call == EXISTS {
                        ensure!(
                            waits == 20,
                            "{label}: title lookup after {waits} waits\n{log}"
                        );
                    }
                    events.push(call);
                }
            }
        }
        let mut expected = vec![
            "ensure-at 42 /user/app",
            if metadata {
                "registration-missing 0"
            } else {
                "registration-missing 1"
            },
            "kernel-handle -1 libSceAppInstUtil.sprx",
            "kernel-resolve -1 2 Wudg3Xe3heE",
        ];
        expected.extend_from_slice(self.events);
        ensure!(events == expected, "{label}: expected {expected:?}\n{log}");
        let mut expected_symbols = Vec::new();
        if installer != "nid" {
            expected_symbols.extend([
                "dlsym 1 Wudg3Xe3heE",
                "dlsym 1 sceAppInstUtilAppInstallTitleDir",
            ]);
        }
        if installer == "missing" || installer == "refresh" {
            expected_symbols.push("dlsym 1 sceAppInstUtilAppInstallAll");
        }
        if self.events.contains(&EXISTS) {
            expected_symbols.push("dlsym 1 sceAppInstUtilAppExists");
        }
        ensure!(
            symbols == expected_symbols,
            "{label}: expected {expected_symbols:?}\n{log}"
        );
        ensure!(
            waits == self.waits,
            "{label}: expected {} waits\n{log}",
            self.waits
        );
        Ok(())
    }
}
