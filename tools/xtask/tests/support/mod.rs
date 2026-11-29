use serde_json::Value;
use std::{path::Path, process::Command};

/// Run the shipped TypeScript functions with Deno's shared module cache.
pub fn evaluate(script: &str) -> Value {
    let output = Command::new("deno")
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .args([
            "eval",
            "--frozen",
            "--cached-only",
            "--unstable-sloppy-imports",
            script,
        ])
        .output()
        .expect("starting Deno");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("expected one JSON result")
}
