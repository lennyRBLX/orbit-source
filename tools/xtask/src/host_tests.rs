mod library_replacement;

use anyhow::{Result, ensure};
use std::{
    env,
    path::{Path, PathBuf},
    process::Command,
};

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
