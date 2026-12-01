use anyhow::{Context, Result, ensure};
use clap::Parser;
use std::{
    fs,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Parser)]
#[command(
    name = "cargo xtask console trace",
    about = "Build a separate, instrumented startup ELF using the SDK CRT sources in .deps/sdk-trace."
)]
struct Args {
    receiver: Ipv4Addr,
    #[arg(long,default_value_t=34178,value_parser=clap::value_parser!(u16).range(1024..))]
    port: u16,
    #[arg(long)]
    launcher_imports_only: bool,
}
fn replace(source: &mut String, old: &str, new: &str) -> Result<()> {
    ensure!(
        source.matches(old).count() == 1,
        "unexpected source layout at {old:?}"
    );
    *source = source.replacen(old, new, 1);
    Ok(())
}
fn patch(path: &Path, out: &Path, edits: &[(&str, &str)]) -> Result<()> {
    let mut source = format!("{DECL}\n{}", fs::read_to_string(path)?);
    for (old, new) in edits {
        replace(&mut source, old, new)?;
    }
    fs::write(out, source)?;
    Ok(())
}
fn startup_main(source: &str) -> String {
    format!("#define ORBIT_STARTUP_TRACE\n{source}")
}

fn checked(cmd: &mut Command) -> Result<()> {
    ensure!(
        cmd.status()
            .with_context(|| format!("starting {cmd:?}"))?
            .success(),
        "{cmd:?} failed"
    );
    Ok(())
}
pub fn run(argv: &[&str]) -> Result<()> {
    let args =
        Args::parse_from(std::iter::once("cargo xtask console trace").chain(argv.iter().copied()));
    ensure!(
        args.receiver.is_private() || args.receiver.is_loopback() || args.receiver.is_link_local(),
        "use a private LAN receiver"
    );
    let source = Path::new(".deps/sdk-trace");
    for path in [
        source.join("crt.c"),
        source.join("rtld.c"),
        source.join("klog.c"),
        PathBuf::from("diagnostics/boottrace.c"),
        PathBuf::from("diagnostics/fs_probe.c"),
    ] {
        ensure!(
            path.is_file(),
            "required diagnostic input is missing: {}",
            path.display()
        );
    }
    let out = Path::new(if args.launcher_imports_only {
        "build/launcher-import-trace"
    } else {
        "build/startup-trace"
    });
    fs::create_dir_all(out)?;
    let mut sources = Vec::new();
    for entry in fs::read_dir(source)? {
        let path = entry?.path();
        if !matches!(
            path.extension().and_then(|s| s.to_str()),
            Some("c" | "h" | "S")
        ) {
            continue;
        }
        let dest = out.join(path.file_name().unwrap());
        if path.extension().is_some_and(|e| e != "h") {
            sources.push(dest.clone());
        }
        match path.file_name().and_then(|s| s.to_str()) {
            Some("crt.c") => patch(&path, &dest, CRT)?,
            Some("klog.c") => patch(&path, &dest, KLOG)?,
            Some("rtld.c") => patch(&path, &dest, RTLD)?,
            _ => {
                fs::copy(path, dest)?;
            }
        }
    }
    if args.launcher_imports_only {
        fs::write(out.join("orbit-main.c"), format!("{DECL}{IMPORT_MAIN}"))?;
    } else {
        let main = fs::read_to_string("backend/main.c")?;
        fs::write(out.join("orbit-main.c"), startup_main(&main))?;
    }
    let diag = out.join("boottrace.c");
    fs::copy("diagnostics/boottrace.c", &diag)?;
    sources.push(diag);
    fs::write(
        out.join("boottrace-config.h"),
        format!(
            "#define ORBIT_TRACE_PORT {}\n#define ORBIT_TRACE_ADDRESS {}\n",
            args.port,
            args.receiver.octets().map(|b| b.to_string()).join(", ")
        ),
    )?;
    sources.sort();
    let mut linker = Command::new("ld.lld-19");
    linker
        .args(["-m", "elf_x86_64", "-r", "-o"])
        .arg(out.join("trace-crt1.o"));
    for path in sources {
        let obj = path.with_extension("o");
        checked(
            Command::new("clang-19")
                .args([
                    "-target",
                    "x86_64-sie-ps5",
                    "-ffreestanding",
                    "-fno-builtin",
                    "-nostdlib",
                    "-fPIC",
                    "-fno-plt",
                    "-fno-stack-protector",
                    "-fvisibility-nodllstorageclass=default",
                    "-Wall",
                    "-Werror",
                    "-fms-extensions",
                    "-Wno-microsoft-anon-tag",
                    "-O1",
                    "-c",
                ])
                .arg(&path)
                .arg("-o")
                .arg(&obj),
        )?;
        linker.arg(obj);
    }
    checked(&mut linker)?;
    let artifact = if args.launcher_imports_only {
        "build/orbit_launcher_import_trace.elf"
    } else {
        "build/orbit_startup_trace.elf"
    };
    let mut make = Command::new(crate::native::gmake());
    make.arg(format!("TRACE_DIR={}", out.display()))
        .arg(format!("TRACE_ELF={artifact}"));
    if args.launcher_imports_only {
        make.arg(
            "TRACE_LIBS=-Wl,--push-state,--no-as-needed -lSceIpmi -Wl,--pop-state -lSceAppInstUtil",
        );
    }
    checked(make.arg("trace-payload"))?;
    println!("Built {artifact}");
    Ok(())
}

const DECL: &str = r#"void orbit_trace(const char *);
void orbit_trace_number(const char *, long);
void orbit_trace_init(void);
void orbit_trace_close(void);
"#;
const IMPORT_MAIN: &str = r#"
extern int sceAppInstUtilInitialize(void);
extern int sceAppInstUtilTerminate(void);
static int (*volatile imported_initialize)(void) __attribute__((used)) = sceAppInstUtilInitialize;
static int (*volatile imported_terminate)(void) __attribute__((used)) = sceAppInstUtilTerminate;
int main(void) {
    orbit_trace("Launcher dependency probe reached main; no installer called");
    return 0;
}
"#;
const CRT: &[(&str, &str)] = &[
    (
        "  if((error=__kernel_init(args))) {",
        "  orbit_trace_init();\n  orbit_trace(\"CRT: kernel init\");\n  if((error=__kernel_init(args))) {",
    ),
    (
        "  if((error=__klog_init())) {",
        "  orbit_trace(\"CRT: __klog_init()\");\n  if((error=__klog_init())) {",
    ),
    (
        "  if((error=__patch_init())) {",
        "  orbit_trace(\"CRT: __patch_init()\");\n  if((error=__patch_init())) {",
    ),
    (
        "  if((error=__rtld_init())) {",
        "  orbit_trace(\"CRT: __rtld_init()\");\n  if((error=__rtld_init())) {",
    ),
    (
        "  if(!(lib=__rtld_payload_new(__progname))) {",
        "  orbit_trace(\"CRT: payload object\");\n  if(!(lib=__rtld_payload_new(__progname))) {",
    ),
    (
        "  if((err=__rtld_lib_open(lib))) {",
        "  orbit_trace(\"CRT: resolve imports\");\n  if((err=__rtld_lib_open(lib))) {",
    ),
    (
        "  if((err=__rtld_lib_init(lib, argc, argv, environ))) {",
        "  orbit_trace(\"CRT: constructors\");\n  if((err=__rtld_lib_init(lib, argc, argv, environ))) {",
    ),
    (
        "  err = main(argc, argv, environ);",
        "  orbit_trace(\"CRT: enter main\");\n  err = main(argc, argv, environ);",
    ),
    (
        "  err = main(argc, argv, environ);",
        "  err = main(argc, argv, environ);\n  orbit_trace_number(\"main returned\", err);",
    ),
    (
        "  if((err=payload_init(args))) {",
        "  if((err=payload_init(args))) {\n  orbit_trace_number(\"payload_init failed\", err);",
    ),
    (
        "    if((err=payload_run())) {",
        "    if((err=payload_run())) {\n    orbit_trace_number(\"payload_run failed\", err);",
    ),
    (
        "  // terminate payload\n  return payload_terminate();",
        "  orbit_trace(\"CRT: terminating\");\n  orbit_trace_close();\n  return payload_terminate();",
    ),
];
const KLOG: &[(&str, &str)] = &[(
    "  return (int)__crt_syscall(0x259, 7, buf, 0);",
    "  orbit_trace(buf);\n  return (int)__crt_syscall(0x259, 7, buf, 0);",
)];
const RTLD: &[(&str, &str)] = &[
    (
        "    return ctx->open(ctx);",
        "    orbit_trace(\"CRT: opening module\");\n    orbit_trace(ctx->soname);\n    return ctx->open(ctx);",
    ),
    (
        "  return ctx->init(ctx, argc, argv, envp);",
        "  orbit_trace(\"CRT: initializing module\");\n  orbit_trace(ctx->soname);\n  return ctx->init(ctx, argc, argv, envp);",
    ),
];
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trace_entry_retains_service_diagnostics() {
        let main = startup_main(include_str!("../../../backend/main.c"));
        let boot = include_str!("../../../crates/orbit-archive/src/backend/boot.rs");
        let service = include_str!("../../../crates/orbit-archive/src/backend/service.rs");
        assert!(main.starts_with("#define ORBIT_STARTUP_TRACE\n"));
        assert!(main.contains("orbit_fs_probe(state_fd)"));
        assert!(main.contains("orbit_boot_run(argc, argv, &platform)"));
        assert!(boot.contains("orbit_service_run(&config)"));
        assert!(main.contains("return 20;"));
        assert!(main.contains("ERR_get_error()"));

        for marker in [
            "state_load",
            "curl_global_init",
            "main: HTTP server",
            "main: worker thread",
            "main: ready",
        ] {
            assert!(service.contains(&format!("trace(c\"{marker}\"")));
        }
        assert!(service.contains("orbit_service_trace_seconds()"));
    }
}
