use std::{path::Path, process::Command};

pub fn bundle(output: &Path, minify: bool) -> Command {
    let mut command = Command::new("deno");
    command.args([
        "bundle",
        "--frozen",
        "--platform",
        "browser",
        "--unstable-sloppy-imports",
        "--external=*.woff2",
        "--code-splitting",
    ]);
    if minify {
        command.arg("--minify");
    }
    command.arg("--outdir").arg(output).arg("src/main.tsx");
    command
}
