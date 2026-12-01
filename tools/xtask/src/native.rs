use crate::release::{Dependency, checksum};
use anyhow::{Context, Result, bail, ensure};
use std::{
    env,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

fn run(cmd: &mut Command) -> Result<()> {
    let status = cmd.status().with_context(|| format!("starting {cmd:?}"))?;
    ensure!(status.success(), "{cmd:?} exited with {status}");
    Ok(())
}

fn jobs() -> usize {
    env::var("BUILD_JOBS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(4, usize::from))
        .clamp(1, 32)
}

pub(crate) fn gmake() -> OsString {
    env::var_os("MAKE").unwrap_or_else(|| {
        if cfg!(target_os = "macos") {
            "gmake"
        } else {
            "make"
        }
        .into()
    })
}

pub(crate) fn source(name: &str, alias: &str) -> Result<PathBuf> {
    let pins: Vec<Dependency> = serde_json::from_str(include_str!("../../release-sources.json"))?;
    let pin = pins
        .iter()
        .find(|p| p.name == name)
        .context("unknown source archive")?;
    let sources = env::var_os("ORBIT_DEP_SOURCES")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("../../src"));
    let cache = Path::new(".deps").join(name);
    let old_cache = env::var_os("ORBIT_DEPS_WORK")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(".deps/ps5-deps"));
    for path in [
        &cache,
        &old_cache.join(alias),
        &sources.join(name),
        &Path::new("build/upstream").join(name),
    ] {
        if path.is_file() {
            ensure!(
                checksum(path)? == pin.sha256,
                "checksum mismatch for {}",
                path.display()
            );
            return Ok(path.canonicalize()?);
        }
    }
    fs::create_dir_all(".deps")?;
    let tmp = tempfile::NamedTempFile::new_in(".deps")?;
    run(Command::new("curl")
        .args(["-fsSL", "--retry", "3", "--output"])
        .arg(tmp.path())
        .arg(&pin.url))?;
    ensure!(
        checksum(tmp.path())? == pin.sha256,
        "checksum mismatch for {name}"
    );
    tmp.persist(&cache)?;
    Ok(cache.canonicalize()?)
}

fn unpack(archive: &Path, dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;
    run(Command::new("tar")
        .args(["-xf"])
        .arg(archive)
        .arg("-C")
        .arg(dir)
        .arg("--strip-components=1"))
}

fn sdk() -> Result<PathBuf> {
    let local = Path::new("../../toolchain/ps5-payload-sdk");
    env::var_os("PS5_PAYLOAD_SDK")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            if local.is_dir() {
                local.to_owned()
            } else {
                "/opt/ps5-payload-sdk".into()
            }
        })
        .canonicalize()
        .context("set PS5_PAYLOAD_SDK to the installed SDK")
}

fn compiler(platform: &str, tool: &str) -> Result<PathBuf> {
    if platform == "ps5" {
        return Ok(sdk()?.join("bin").join(format!("prospero-{tool}")));
    }
    ensure!(platform == "host", "expected host or ps5");
    let (var, default) = match tool {
        "clang" => ("HOST_CC", "clang"),
        "ar" => ("AR", "ar"),
        _ => bail!("unknown compiler tool {tool}"),
    };
    if let Some(value) = env::var_os(var) {
        return Ok(value.into());
    }
    if cfg!(target_os = "macos") {
        let llvm = brew_prefix("llvm@19")?.join("bin").join(if tool == "ar" {
            "llvm-ar"
        } else {
            default
        });
        return Ok(llvm);
    }
    Ok(if tool == "ar" {
        "ar".into()
    } else {
        format!("{default}-19").into()
    })
}

fn brew_prefix(formula: &str) -> Result<PathBuf> {
    Ok(PathBuf::from(
        super::output(Command::new("brew").args(["--prefix", formula]))?.trim(),
    ))
}

/// The SDK resolves both LLVM and LLD through llvm-config. Homebrew installs
/// them in separate formulae, so expose one bin directory for this build.
pub fn llvm_query(args: &[&str]) -> Option<Result<()>> {
    let llvm = env::var_os("ORBIT_REAL_LLVM_CONFIG")?;
    if !args.first().is_some_and(|arg| arg.starts_with("--")) {
        return None;
    }
    if args == ["--bindir"] {
        println!("{}", env::var("ORBIT_LLVM_BINDIR").unwrap_or_default());
        return Some(Ok(()));
    }
    Some(run(Command::new(llvm).args(args)))
}

pub fn payload() -> Result<()> {
    let root = env::current_dir()?;
    let toolchain = env::var_os("ORBIT_TOOLCHAIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("../../toolchain"));
    fs::create_dir_all(&toolchain)?;
    let toolchain = toolchain.canonicalize()?;
    let sdk = env::var_os("PS5_PAYLOAD_SDK")
        .map(PathBuf::from)
        .unwrap_or_else(|| toolchain.join("ps5-payload-sdk"));
    if !sdk.join("bin/prospero-clang").is_file() {
        ensure!(
            sdk == toolchain.join("ps5-payload-sdk"),
            "SDK missing at {}",
            sdk.display()
        );
        let zip = toolchain.join("ps5-payload-sdk-v0.43.zip");
        if !zip.exists() {
            let temp = tempfile::NamedTempFile::new_in(&toolchain)?;
            run(Command::new("curl").args(["-fsSL","--retry","3","--output"]).arg(temp.path())
                .arg("https://github.com/ps5-payload-dev/sdk/releases/download/v0.43/ps5-payload-sdk.zip"))?;
            ensure!(checksum(temp.path())? == SDK_HASH, "SDK checksum mismatch");
            temp.persist(&zip)?;
        } else {
            ensure!(checksum(&zip)? == SDK_HASH, "SDK checksum mismatch");
        }
        run(Command::new("unzip")
            .arg("-qo")
            .arg(zip)
            .arg("-d")
            .arg(&toolchain))?;
    }
    let mut make = Command::new(gmake());
    make.env("PS5_PAYLOAD_SDK", sdk.canonicalize()?);
    let current = env::current_exe()?;
    let mut deps = Command::new(&current);
    deps.args(["deps", "libraries", "ps5"])
        .env("PS5_PAYLOAD_SDK", sdk.canonicalize()?);
    if cfg!(target_os = "macos") && env::var_os("LLVM_CONFIG").is_none() {
        let llvm = brew_prefix("llvm@19")?.join("bin");
        let lld = brew_prefix("lld@19")?.join("bin");
        let bin = toolchain.join("llvm19/bin");
        fs::create_dir_all(&bin)?;
        for dir in [&llvm, &lld] {
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                let dest = bin.join(entry.file_name());
                if !dest.exists() {
                    std::os::unix::fs::symlink(entry.path(), dest)?;
                }
            }
        }
        for cmd in [&mut make, &mut deps] {
            cmd.env("LLVM_CONFIG", &current)
                .env("ORBIT_LLVM_BINDIR", &bin)
                .env("ORBIT_REAL_LLVM_CONFIG", llvm.join("llvm-config"));
        }
    }
    crate::dependencies::bootstrap()?;
    run(&mut deps)?;
    run(make.arg("payload"))
}

const SDK_HASH: &str = "a9cc9929f21b2b2c5d5b309f3bab4997067c45281c0622cf4838b1aecba66fcb";

pub fn test_archives() -> Result<()> {
    run(Command::new(gmake()).arg("test-archives"))
}

const ARCHIVE_FLAGS: &[&str] = &[
    "--enable-static",
    "--disable-shared",
    "--disable-bsdtar",
    "--disable-bsdcpio",
    "--disable-bsdcat",
    "--disable-bsdunzip",
    "--disable-acl",
    "--disable-xattr",
    "--with-openssl",
    "--without-xml2",
    "--without-expat",
    "--without-iconv",
    "--without-lz4",
    "--without-zstd",
    "--without-lzo2",
    "--without-nettle",
    "--without-mbedtls",
    "--without-cng",
    "--without-libb2",
    "--with-zlib",
    "--with-bz2lib",
    "--with-lzma",
];
const MHD_FLAGS: &[&str] = &[
    "--enable-static",
    "--disable-shared",
    "--disable-doc",
    "--disable-curl",
    "--disable-examples",
    "--disable-https",
];

/// Build just the selected platform's native libraries. Archives are shared with release packaging.
pub fn libraries(platform: &str) -> Result<()> {
    let ps5 = platform == "ps5";
    ensure!(ps5 || platform == "host", "expected host or ps5");
    let root = env::current_dir()?;
    let sdk = if ps5 { Some(sdk()?) } else { None };
    let prefix = if ps5 {
        PathBuf::from("/user/homebrew")
    } else {
        root.join(".deps/host")
    };
    let dest = sdk.as_ref().map(|s| s.join("target"));
    let installed = dest
        .as_ref()
        .map_or_else(|| prefix.clone(), |d| d.join("user/homebrew"));
    let mut vars = vec![];
    if let Some(path) = &sdk {
        for (key, tool) in [
            ("CC", "clang"),
            ("CXX", "clang++"),
            ("AS", "as"),
            ("LD", "lld"),
            ("AR", "ar"),
            ("NM", "nm"),
            ("OBJCOPY", "objcopy"),
            ("RANLIB", "ranlib"),
            ("STRIP", "strip"),
            ("PKG_CONFIG", "pkg-config"),
        ] {
            vars.push((
                key,
                path.join("bin")
                    .join(format!("prospero-{tool}"))
                    .into_os_string(),
            ));
        }
        vars.push(("PS5_PAYLOAD_SDK", path.as_os_str().to_owned()));
        vars.push(("PS5_SYSROOT", path.join("target").into_os_string()));
    } else {
        vars.push(("CC", compiler(platform, "clang")?.into_os_string()));
    }
    vars.push((
        "CPPFLAGS",
        format!("-I{}", installed.join("include").display()).into(),
    ));
    vars.push((
        "LDFLAGS",
        format!("-L{}", installed.join("lib").display()).into(),
    ));
    let archive_uses_openssl = ps5 || !cfg!(target_os = "macos");
    let archive_crypto_marker = installed.join("lib/orbit-libarchive-openssl");
    let make = gmake();
    for (name, alias, lib, flags) in [
        (
            "openssl-3.5.2.tar.gz",
            "openssl.tar.gz",
            "libssl.a",
            &["BSD-x86_64", "no-tests", "no-apps", "no-shared"][..],
        ),
        (
            "curl-8.18.0.tar.xz",
            "curl.tar.xz",
            "libcurl.a",
            &[
                "--enable-static",
                "--disable-shared",
                "--without-zlib",
                "--without-brotli",
                "--without-zstd",
                "--without-libpsl",
                "--without-libidn2",
                "--without-libssh2",
                "--disable-ldap",
                "--disable-ldaps",
                "--disable-docs",
                "--disable-manual",
                "--disable-ftp",
                "--disable-file",
                "--disable-dict",
                "--disable-gopher",
                "--disable-imap",
                "--disable-mqtt",
                "--disable-pop3",
                "--disable-rtsp",
                "--disable-smb",
                "--disable-smtp",
                "--disable-telnet",
                "--disable-tftp",
            ],
        ),
        (
            "libmicrohttpd-1.0.1.tar.gz",
            "microhttpd.tar.gz",
            "libmicrohttpd.a",
            MHD_FLAGS,
        ),
        ("zlib-1.3.2.tar.gz", "zlib.tar.gz", "libz.a", &["--static"]),
        ("bzip2-1.0.8.tar.gz", "bzip2.tar.gz", "libbz2.a", &[]),
        (
            "xz-5.8.1.tar.gz",
            "xz.tar.gz",
            "liblzma.a",
            &[
                "--enable-static",
                "--disable-shared",
                "--disable-xz",
                "--disable-xzdec",
                "--disable-lzmadec",
                "--disable-lzmainfo",
                "--disable-lzma-links",
                "--disable-scripts",
                "--disable-doc",
                "--disable-nls",
                "--disable-microlzma",
                "--disable-lzip-decoder",
            ],
        ),
        (
            "libarchive-3.8.1.tar.xz",
            "libarchive.tar.xz",
            "libarchive.a",
            ARCHIVE_FLAGS,
        ),
    ] {
        if !ps5 && !matches!(lib, "libmicrohttpd.a" | "libarchive.a") {
            continue;
        }
        let require_zip_crypto = lib == "libarchive.a" && archive_uses_openssl;
        if installed.join("lib").join(lib).is_file()
            && (!require_zip_crypto || archive_crypto_marker.is_file())
            && env::var_os("ORBIT_REBUILD_DEPS").as_deref() != Some("1".as_ref())
        {
            continue;
        }
        let archive = source(name, alias)?;
        let temp = tempfile::tempdir_in(root.join(".deps"))?;
        unpack(&archive, temp.path())?;
        let command = |name: &std::ffi::OsStr| {
            let mut cmd = Command::new(name);
            cmd.current_dir(temp.path())
                .envs(vars.iter().map(|(k, v)| (*k, v)));
            cmd
        };
        if lib == "libbz2.a" {
            run(command(&make)
                .arg(format!("-j{}", jobs()))
                .args(["libbz2.a", "CFLAGS=-O2 -D_FILE_OFFSET_BITS=64"])
                .arg(format!("CC={}", compiler(platform, "clang")?.display()))
                .arg(format!("AR={}", compiler(platform, "ar")?.display()))
                .arg(format!("RANLIB={}", compiler(platform, "ranlib")?.display())))?;
            fs::copy(
                temp.path().join("bzlib.h"),
                installed.join("include/bzlib.h"),
            )?;
            fs::copy(temp.path().join(lib), installed.join("lib").join(lib))?;
            continue;
        }
        let mut configure = command(if lib == "libssl.a" {
            "./Configure".as_ref()
        } else {
            "./configure".as_ref()
        });
        configure
            .args(flags)
            .arg(format!("--prefix={}", prefix.display()));
        if lib == "libcurl.a" {
            configure.arg(format!("--with-openssl={}", installed.display()));
        }
        if ps5 {
            if lib == "libz.a" {
                configure.env("CHOST", "x86_64-pc-freebsd");
            } else if lib != "libssl.a" {
                configure.arg("--host=x86_64-pc-freebsd");
            }
        }
        run(&mut configure)?;
        if require_zip_crypto {
            let config = fs::read_to_string(temp.path().join("config.h"))?;
            ensure!(
                config.contains("#define HAVE_LIBCRYPTO 1")
                    && config.contains("#define HAVE_PKCS5_PBKDF2_HMAC_SHA1 1"),
                "libarchive needs OpenSSL libcrypto to open encrypted ZIP files"
            );
        }
        let mut build = command(&make);
        build.arg(format!("-j{}", jobs()));
        match lib {
            "libssl.a" => {
                build.arg("build_sw");
            }
            "libz.a" => {
                build.arg("libz.a");
            }
            _ => {}
        }
        run(&mut build)?;
        let mut install = command(&make);
        install.arg(if lib == "libssl.a" {
            "install_sw"
        } else {
            "install"
        });
        if let Some(path) = &dest {
            install.arg(format!("DESTDIR={}", path.display()));
        }
        run(&mut install)?;
        if require_zip_crypto {
            fs::write(&archive_crypto_marker, b"OpenSSL ZIP support\n")?;
        }
    }
    Ok(())
}
