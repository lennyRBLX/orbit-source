mod archive;
mod archive_hints;
mod benchmark;
mod catalog_tests;
mod console;
mod dependencies;
mod embed;
mod host_tests;
mod i18n;
mod integration;
mod native;
mod release;
mod research;
mod trace;
mod web;

use anyhow::{Context, Result, bail, ensure};
use std::{env, fs, path::Path, process::Command};

fn read(path: &Path) -> Result<String> {
    fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))
}

fn output(command: &mut Command) -> Result<String> {
    let result = command
        .output()
        .with_context(|| format!("starting {command:?}"))?;
    ensure!(
        result.status.success(),
        "{command:?} failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(String::from_utf8(result.stdout)?)
}

const USAGE: &str = "Usage: cargo xtask GROUP COMMAND
  archive   inspect --help | hints REPORT --output FILE [--watch]
  console   trace RECEIVER [--port PORT] [--launcher-imports-only]
            send ELF --host HOST [--port PORT] --confirm-console-execution
            benchmark --host HOST --confirm-console-execution [--extended | --follow-up | --long-confirm]
  deps      bootstrap | sqlite | libraries PLATFORM
  embed     assets | ca | launcher | messages
  web       build | dev | safari
  build     payload  (Rust 1.100+ with rust-src)
  test      archives | launcher | library-replacement | links | icons | announcements | support | catalog [FILTER]
  i18n      extract | check
  research  dlps --output FILE [--start-id ID --end-id ID | --browser-captures FILE]
  release   check | package [--review]";

fn group_help(group: &str) -> Option<String> {
    let mut lines = USAGE.lines().skip(1);
    let first = lines
        .find(|line| line.split_whitespace().next() == Some(group) && !line.starts_with("    "))?;
    let mut help = format!("cargo xtask {}", first.trim());
    for line in lines.take_while(|line| line.starts_with("    ")) {
        help.push_str(&format!("\ncargo xtask {group} {}", line.trim()));
    }
    Some(help)
}

fn main() -> Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    if let Some(result) = native::llvm_query(&args) {
        return result;
    }
    match args.as_slice() {
        [] | ["-h" | "--help" | "help"] => {
            println!("{USAGE}");
            return Ok(());
        }
        [group] | [group, "--help" | "-h" | "help"] | ["help", group] => {
            if let Some(help) = group_help(group) {
                println!("{help}");
                return Ok(());
            }
        }
        _ => {}
    }
    let cwd = env::current_dir()?;
    let root = cwd
        .ancestors()
        .find(|dir| dir.join("tools/xtask/Cargo.toml").is_file())
        .context("run this command from the orbit-source checkout")?;
    env::set_current_dir(root)?;
    match args.as_slice() {
        ["archive", "inspect", args @ ..] => archive::run(args),
        ["archive", "hints", args @ ..] => archive_hints::run(args),
        ["console", "trace", args @ ..] => trace::run(args),
        ["console", "send", args @ ..] => console::send(args),
        ["console", "benchmark", args @ ..] => benchmark::run(args),
        ["web", "build"] => web::build(),
        ["build", "payload"] => native::payload(),
        ["web", "dev"] => web::dev(),
        ["web", "safari"] => web::safari(),
        ["deps", "bootstrap"] => dependencies::bootstrap(),
        ["deps", "sqlite"] => dependencies::sqlite(),
        ["deps", "libraries", platform] => native::libraries(platform),
        ["embed", "launcher"] => embed::launcher(),
        ["embed", "messages"] => embed::messages(),
        ["embed", "assets"] => embed::assets(),
        ["embed", "ca"] => embed::ca(),
        ["test", "archives"] => native::test_archives(),
        ["test", "icons"] => integration::icons(),
        ["test", "links"] => integration::links(),
        ["test", "announcements"] => integration::announcements(),
        ["test", "support"] => integration::support(),
        ["test", "launcher"] => host_tests::launcher(),
        ["test", "library-replacement"] => host_tests::replacement(),
        ["test", "catalog"] => catalog_tests::run(None),
        ["test", "catalog", filter] => catalog_tests::run(Some(filter)),
        ["i18n", "extract"] => i18n::extract_file(),
        ["i18n", "check"] => i18n::check(),
        ["research", "dlps", args @ ..] => research::run(args),
        ["release", "check"] => release::check(),
        ["release", "package"] => release::package(false),
        ["release", "package", "--review"] => release::package(true),
        _ => bail!("{USAGE}"),
    }
}
