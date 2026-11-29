use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{fs, io::Write, os::unix::fs::PermissionsExt, path::Path, process::Command};
use tempfile::Builder;

pub fn write(path: &Path, bytes: &[u8]) -> Result<()> {
    let directory = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(directory)?;
    let mut temporary = Builder::new()
        .permissions(fs::Permissions::from_mode(0o666))
        .tempfile_in(directory)?;
    if let Ok(metadata) = fs::metadata(path) {
        temporary
            .as_file()
            .set_permissions(metadata.permissions())?;
    }
    temporary.write_all(bytes)?;
    temporary.persist(path)?;
    Ok(())
}

fn bytes(command: &mut Command) -> Result<Vec<u8>> {
    let output = command
        .output()
        .with_context(|| format!("starting {command:?}"))?;
    ensure!(
        output.status.success(),
        "{command:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

fn dependency(
    path: &Path,
    url: &str,
    timeout: &str,
    validate: impl Fn(&[u8]) -> bool,
) -> Result<Vec<u8>> {
    let cached = path.is_file();
    let bundle = std::env::var_os("ORBIT_DEP_SOURCES")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| "../../src".into())
        .join("build-inputs")
        .join(path.strip_prefix(".deps")?);
    let data = if cached {
        fs::read(path)?
    } else if bundle.is_file() {
        fs::read(bundle)?
    } else {
        bytes(Command::new("curl").args([
            "--fail",
            "--silent",
            "--show-error",
            "--location",
            "--max-time",
            timeout,
            url,
        ]))?
    };
    ensure!(validate(&data), "invalid dependency: {}", path.display());
    if !cached {
        write(path, &data)?;
    }
    Ok(data)
}

pub fn bootstrap() -> Result<()> {
    for (name, hash) in [
        (
            "cJSON.c",
            "298581a04a36c0165da4b0aade235c23088cb2faa58651d720ea2f3706ed0b0d",
        ),
        (
            "cJSON.h",
            "25b0145150d500498e4d209cec69c18c42cf818bffcc54690be3b895a2a16dee",
        ),
        (
            "LICENSE",
            "a36dda207c36db5818729c54e7ad4e8b0c6fba847491ba64f372c1a2037b6d5c",
        ),
    ] {
        dependency(
            &Path::new(".deps/cjson").join(name),
            &format!("https://raw.githubusercontent.com/DaveGamble/cJSON/v1.7.19/{name}"),
            "30",
            |data| format!("{:x}", Sha256::digest(data)) == hash,
        )?;
    }
    let ca = dependency(
        Path::new(".deps/cacert.pem"),
        "https://curl.se/ca/cacert.pem",
        "30",
        |data| {
            data.windows(b"-----BEGIN CERTIFICATE-----".len())
                .any(|s| s == b"-----BEGIN CERTIFICATE-----")
        },
    )?;
    println!("CA SHA-256: {:x}", Sha256::digest(ca));
    Ok(())
}

pub fn sqlite() -> Result<()> {
    let name = "sqlite-amalgamation-3540100.zip";
    let archive = crate::native::source(name, name)?;
    for name in ["sqlite3.c", "sqlite3.h"] {
        let data = bytes(
            Command::new("unzip")
                .arg("-p")
                .arg(&archive)
                .arg(format!("sqlite-amalgamation-3540100/{name}")),
        )?;
        if name == "sqlite3.c" {
            use sha3::Sha3_256;
            ensure!(
                format!("{:x}", Sha3_256::digest(&data))
                    == "e2b869d3003b33c942b7dd7063604fbc53553e1b66609570df39b9b7b558ee81",
                "SQLite source checksum mismatch"
            );
        }
        write(&Path::new(".deps/sqlite").join(name), &data)?;
    }
    Ok(())
}

pub fn patch_decoder() -> Result<()> {
    for (name, marker, patch) in [
        (
            "AesOpt.c",
            "#ifdef USE_INTEL_AES\n",
            "/* PS5's Zen 2 CPU has AES-NI but no VAES; its toolchain omits those intrinsics. */\n#ifdef ORBIT7ZIP_PS5\n#undef USE_INTEL_VAES\n#define Z7_USE_VAES_HW_STUB\n#endif\n\n",
        ),
        (
            "Sha512Opt.c",
            "#ifdef USE_HW_SHA\n",
            "#ifdef ORBIT7ZIP_PS5\n#undef USE_HW_SHA\n#define Z7_USE_HW_SHA_STUB\n#endif\n\n",
        ),
    ] {
        let path = Path::new(".deps/7zip/C").join(name);
        let source = fs::read_to_string(&path)?.replace("\r\n", "\n");
        if source.contains(patch) {
            continue;
        }
        ensure!(source.contains(marker), "missing patch marker in {name}");
        let permissions = fs::metadata(&path)?.permissions();
        fs::set_permissions(
            &path,
            fs::Permissions::from_mode(permissions.mode() | 0o200),
        )?;
        write(
            &path,
            source
                .replacen(marker, &format!("{patch}{marker}"), 1)
                .as_bytes(),
        )?;
    }
    Ok(())
}
