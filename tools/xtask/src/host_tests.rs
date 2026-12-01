mod launcher_platform;
mod library_replacement;

use anyhow::{Context, Result, ensure};
use std::{
    env, fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use tempfile::tempdir;

pub fn build_remote_catalog_driver() -> Result<PathBuf> {
    let target = PathBuf::from("build/orbit-remote-catalog-test");
    ensure!(
        Command::new(super::native::gmake())
            .arg(&target)
            .status()?
            .success(),
        "building the remote catalog test driver failed"
    );
    Ok(target)
}

pub fn replacement() -> Result<()> {
    let target = Path::new("build/orbit-library-replacement-test");
    let mut make = Command::new(super::native::gmake());
    if let Some(compiler) = env::var_os("CC") {
        let mut setting = std::ffi::OsString::from("HOST_CC=");
        setting.push(compiler);
        make.arg(setting);
    }
    ensure!(
        make.arg(target).status()?.success(),
        "building the library replacement test driver failed"
    );
    library_replacement::run(target)
}

#[derive(Clone, Copy)]
enum Registration {
    Success,
    Failure(i32),
    Unavailable,
}

impl Registration {
    fn arguments(self) -> [String; 2] {
        let (prepare_error, register_error) = match self {
            Self::Success => (0, 0),
            Self::Failure(code) => (0, code),
            Self::Unavailable => (1, 0),
        };
        [prepare_error, register_error].map(|n| n.to_string())
    }
}

struct Launcher {
    _temp: tempfile::TempDir,
    state: PathBuf,
    apps: PathBuf,
}
impl Launcher {
    fn new() -> Result<Self> {
        let temp = tempdir()?;
        let state = temp.path().join("state");
        let apps = temp.path().join("app");
        fs::create_dir(&state)?;
        fs::create_dir(&apps)?;
        Ok(Self {
            _temp: temp,
            state,
            apps,
        })
    }
    fn command(&self, registration: Registration, private: bool) -> Command {
        let mut cmd = if private {
            let mut sh = Command::new("sh");
            sh.args([
                "-c",
                r#"umask 077; exec "$@""#,
                "sh",
                "build/orbit-launcher-test",
            ]);
            sh
        } else {
            Command::new("build/orbit-launcher-test")
        };
        cmd.arg(&self.state)
            .arg(&self.apps)
            .args(registration.arguments());
        cmd
    }
    fn check(&self, registration: Registration, private: bool, expected: &str) -> Result<String> {
        let result = self.command(registration, private).output()?;
        let log = String::from_utf8(result.stdout)?;
        ensure!(
            result.status.success()
                && log.lines().find(|line| line.starts_with("result ")) == Some(expected),
            "expected {expected} in {log}"
        );
        Ok(log)
    }
    fn forget(&self) -> Result<()> {
        Ok(fs::remove_file(self.state.join("fixture-registration"))?)
    }
}

pub fn launcher() -> Result<()> {
    ensure!(
        Command::new(super::native::gmake())
            .args([
                "build/orbit-launcher-test",
                "build/orbit-launcher-platform-test"
            ])
            .status()?
            .success(),
        "building the Rust launcher test drivers failed"
    );
    let f = Launcher::new()?;
    f.check(Registration::Success, false, "result 1 1 1")?;
    let title = f.apps.join("ORBT00001/sce_sys");
    let manifest = title.join("param.json");
    let icon = title.join("icon0.png");
    let timestamp = || -> Result<_> {
        Ok((
            fs::metadata(&manifest)?.modified()?,
            fs::metadata(&icon)?.modified()?,
        ))
    };
    let original = timestamp()?;
    let doc: serde_json::Value = serde_json::from_slice(&fs::read(&manifest)?)?;
    ensure!(doc["applicationCategoryType"] == 65536);
    f.check(Registration::Success, false, "result 0 0 0")?;
    f.forget()?;
    f.check(Registration::Success, false, "result 1 1 1")?;
    ensure!(f.state.join("fixture-registration").is_file() && original == timestamp()?);

    let f = Launcher::new()?;
    f.check(Registration::Success, false, "result 1 1 1")?;
    f.forget()?;
    ensure!(
        f.check(Registration::Failure(7), false, "result -1 1 1")?
            .contains("register-title: errno=0, platform=0x00000007")
    );
    ensure!(
        f.check(Registration::Unavailable, false, "result -1 1 0")?
            .contains("title-registration-unavailable")
    );
    f.check(Registration::Success, false, "result 1 1 1")?;

    let f = Launcher::new()?;
    let other = f.apps.join("ABCD12345");
    fs::create_dir(&other)?;
    let sentinel = other.join("icon0.png");
    fs::write(&sentinel, b"unrelated title")?;
    f.check(Registration::Success, false, "result 1 1 1")?;
    let icon = f.apps.join("ORBT00001/sce_sys/icon0.png");
    fs::remove_file(&icon)?;
    f.check(Registration::Success, false, "result 1 1 1")?;
    ensure!(fs::metadata(&icon)?.len() > 0 && fs::read(&sentinel)? == b"unrelated title");

    let f = Launcher::new()?;
    let title = f.apps.join("ORBT00001/sce_sys");
    f.check(Registration::Success, true, "result 1 1 1")?;
    for dir in [&*title, title.parent().unwrap()] {
        ensure!(fs::metadata(dir)?.permissions().mode() & 0o055 == 0o055);
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    f.forget()?;
    f.check(Registration::Success, true, "result 1 1 1")?;
    for dir in [&*title, title.parent().unwrap()] {
        ensure!(fs::metadata(dir)?.permissions().mode() & 0o055 == 0o055);
    }

    let f = Launcher::new()?;
    let mut children = Vec::new();
    for _ in 0..2 {
        children.push(
            f.command(Registration::Success, false)
                .stdout(Stdio::piped())
                .spawn()?,
        );
    }
    let mut summaries = Vec::new();
    for child in children {
        let output = child.wait_with_output()?;
        ensure!(output.status.success());
        let log = String::from_utf8(output.stdout)?;
        summaries.push(
            log.lines()
                .find(|s| s.starts_with("result "))
                .context("missing launcher result")?
                .to_string(),
        );
    }
    summaries.sort();
    ensure!(summaries == ["result 0 0 0", "result 1 1 1"]);
    println!("Launcher registration, repair, permissions and concurrent launches passed");
    launcher_platform::run()
}
