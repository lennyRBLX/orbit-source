use super::{output, read};
use anyhow::{Context, Result, bail, ensure};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs, io,
    path::{Path, PathBuf},
    process::Command,
    time::UNIX_EPOCH,
};
use tempfile::tempdir_in;
use walkdir::WalkDir;

fn json_file(path: &str) -> Result<Value> {
    serde_json::from_str(&read(Path::new(path))?).with_context(|| path.to_string())
}

fn blockers(status: &Value) -> Vec<&'static str> {
    let beta = status["channel"] == "beta"
        && status["version"].as_str().is_some_and(|v| {
            Regex::new(r"^[0-9]+\.[0-9]+\.[0-9]+(-beta\.[0-9]+)?$")
                .unwrap()
                .is_match(v)
        });
    let required = if beta {
        [
            "licenseCleared",
            "localRegressionPassed",
            "catalogLinksVerified",
            "betaLimitationsDocumented",
        ]
    } else {
        [
            "licenseCleared",
            "consoleTestPassed",
            "catalogSourcesVerifiedOnConsole",
            "homeScreenLifecycleVerified",
        ]
    };
    let mut missing: Vec<_> = required
        .into_iter()
        .filter(|&key| status[key] != true)
        .collect();
    if beta {
        let deferral = &status["betaConsoleCheckDeferred"];
        let deferred = deferral["version"] == status["version"]
            && deferral["authorizedByOwner"] == true
            && deferral["reason"]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty());
        if status["betaConsoleSmokePassed"] != true && !deferred {
            missing.push("betaConsoleSmokePassed");
        }
    }
    missing
}

pub fn check() -> Result<()> {
    let status = json_file("release-status.json")?;
    let missing = blockers(&status);
    ensure!(
        missing.is_empty(),
        "Public payload release blocked: {}. {}",
        missing.join(", "),
        status["reason"].as_str().unwrap_or("")
    );
    println!("Release evidence gates passed.");
    Ok(())
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Dependency {
    pub name: String,
    pub url: String,
    pub sha256: String,
}

pub(crate) fn checksum(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut hash = Sha256::new();
    io::copy(&mut file, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

fn cache_sources(deps: &[Dependency]) -> Result<()> {
    let cache = Path::new("build/upstream");
    fs::create_dir_all(cache)?;
    let name = Regex::new(r"^[A-Za-z0-9._-]+$")?;
    let hash = Regex::new(r"^[a-f0-9]{64}$")?;
    for dep in deps {
        ensure!(
            name.is_match(&dep.name)
                && dep.name != "."
                && dep.name != ".."
                && hash.is_match(&dep.sha256),
            "Invalid dependency source manifest entry: {}",
            dep.name
        );
        let path = cache.join(&dep.name);
        if path.exists() {
            ensure!(
                checksum(&path)? == dep.sha256,
                "Checksum mismatch: {}",
                dep.name
            );
        } else {
            let download = tempfile::NamedTempFile::new_in(cache)?;
            output(
                Command::new("curl")
                    .args([
                        "--fail",
                        "--location",
                        "--silent",
                        "--show-error",
                        "--output",
                    ])
                    .arg(download.path())
                    .arg("--")
                    .arg(&dep.url),
            )?;
            ensure!(
                checksum(download.path())? == dep.sha256,
                "Checksum mismatch: {}",
                dep.name
            );
            download.persist(path)?;
        }
    }
    Ok(())
}

fn files(root: &Path) -> Result<Vec<PathBuf>> {
    let mut names = Vec::new();
    for entry in WalkDir::new(root) {
        let entry = entry?;
        if entry.file_type().is_file() {
            names.push(entry.path().strip_prefix(root)?.to_owned());
        }
    }
    names.sort_by(|a, b| a.as_os_str().cmp(b.as_os_str()));
    Ok(names)
}

fn sums(out: &Path, names: &[PathBuf], manifest: &str) -> Result<()> {
    let mut lines = String::new();
    for name in names {
        lines.push_str(&format!(
            "{}  {}\n",
            checksum(&out.join(name))?,
            name.display()
        ));
    }
    Ok(fs::write(out.join(manifest), lines)?)
}

fn copy(from: &Path, to: &Path) -> Result<()> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::copy(from, to)
        .with_context(|| format!("copying {} to {}", from.display(), to.display()))?;
    Ok(())
}

fn save_json(out: &Path, name: &str, data: Value) -> Result<()> {
    Ok(fs::write(
        out.join(name),
        serde_json::to_string_pretty(&data)? + "\n",
    )?)
}

fn git(args: &[&str]) -> Result<String> {
    Ok(output(Command::new("git").args(args))?.trim().into())
}

pub fn package(review: bool) -> Result<()> {
    let status = json_file("release-status.json")?;
    let missing = blockers(&status);
    ensure!(
        review || missing.is_empty(),
        "Cannot package a public release: {}",
        missing.join(", ")
    );
    ensure!(
        git(&["status", "--porcelain"])?.is_empty(),
        "Commit or stash every change first: the source archive must match the binaries."
    );
    let version = status["version"]
        .as_str()
        .context("missing release version")?;
    ensure!(
        json_file("package.json")?["version"] == version
            && read(Path::new("backend/orbit.h"))?
                .contains(&format!("#define ORBIT_VERSION \"{version}\"")),
        "Release, package and payload versions do not match"
    );
    ensure!(
        Path::new(version).file_name().is_some_and(|v| v == version),
        "invalid release version"
    );
    let notes_path = format!("docs/{version}-release-notes.md");
    let notes = read(Path::new(&notes_path))?;
    let notes = Regex::new(r"^# [^\n]+\n\s*")?.replace(&notes, "");
    let notes = notes.trim();
    ensure!(
        !notes.is_empty()
            && !Regex::new("(?i)Draft release notes|not published yet")?.is_match(notes),
        "Finalize the versioned release notes before packaging."
    );
    let commit = git(&["rev-parse", "HEAD"])?;
    let artifact = Path::new("build/orbit_store.elf");
    let payload = fs::read(artifact).context("reading build/orbit_store.elf")?;
    ensure!(payload.starts_with(b"\x7fELF"), "Invalid ELF artifact");
    let marker = format!("Orbit-Store/{version}\0");
    ensure!(
        payload
            .windows(marker.len())
            .any(|w| w == marker.as_bytes()),
        "ELF has the wrong version"
    );
    let modified = fs::metadata(artifact)?
        .modified()?
        .duration_since(UNIX_EPOCH)?
        .as_secs();
    ensure!(
        modified >= git(&["log", "-1", "--format=%ct"])?.parse::<u64>()?,
        "Payload is older than the last commit. Rebuild the release first."
    );
    let upstream: Vec<Dependency> =
        serde_json::from_value(json_file("tools/release-sources.json")?)?;
    let build = fs::canonicalize("build")?;
    let lock = fs::File::create(build.join("release.lock"))?;
    lock.lock()?;
    cache_sources(&upstream)?;
    let staging = tempdir_in(&build)?;
    let out = staging.path().join("bundle");
    fs::create_dir(&out)?;
    let source = format!("orbit-store-{version}-source.tar.gz");
    output(
        Command::new("git")
            .args(["archive", "--format=tar.gz"])
            .arg(format!("--prefix=orbit-store-{version}/"))
            .arg("-o")
            .arg(out.join(&source))
            .arg(&commit),
    )?;
    for dep in &upstream {
        copy(
            &build.join("upstream").join(&dep.name),
            &out.join(&dep.name),
        )?;
    }
    for name in [
        "LICENSE",
        "THIRD-PARTY-NOTICES.md",
        "SOURCE-BUNDLE.md",
        "BUILDING.md",
    ] {
        copy(Path::new(name), &out.join(name))?;
    }
    for name in files(Path::new("licenses"))? {
        let path = Path::new("licenses").join(name);
        copy(&path, &out.join(&path))?;
    }
    for name in [
        "cjson/cJSON.c",
        "cjson/cJSON.h",
        "cjson/LICENSE",
        "cacert.pem",
    ] {
        copy(
            &Path::new(".deps").join(name),
            &out.join("build-inputs").join(name),
        )?;
    }
    save_json(
        &out,
        "SOURCES.json",
        json!({"version":version,"sourceCommit":commit,"sourceArchive":source,"upstream":upstream}),
    )?;
    let names = files(&out)?;
    sums(&out, &names, "SOURCE-SHA256SUMS")?;
    let bundle = format!("orbit-store-{version}-source-bundle.zip");
    output(
        Command::new("zip")
            .current_dir(&out)
            .arg("-q")
            .arg(&bundle)
            .args(names)
            .arg("SOURCE-SHA256SUMS"),
    )?;
    // Write exactly the bytes validated above, even if a concurrent build replaces the original.
    fs::write(out.join("orbit_store.elf"), &payload)?;
    let hash = format!("{:x}", Sha256::digest(&payload));
    fs::write(
        out.join("orbit_store.elf.sha256"),
        format!("{hash}  orbit_store.elf\n"),
    )?;
    save_json(
        &out,
        "payloads.json",
        json!({"name":"Orbit Store","payloads":[{
            "name":"Orbit Store (Beta)","filename":"orbit_store.elf",
            "url":format!("https://github.com/saawant12/orbit-store-ps5/releases/download/v{version}/orbit_store.elf"),
            "description":"A modern PS5 download manager with resumable downloads and phone controls.",
            "version":format!("v{version}"),"category":"Utilities","checksum":hash,"receiveProtocol":1
        }]}),
    )?;
    save_json(
        &out,
        "BUILD-INFO.json",
        json!({"sourceCommit":commit,"version":version,
        "binaries":[{"name":"orbit_store.elf","size":payload.len(),"sha256":hash}]}),
    )?;
    let mut release_notes = format!("# Orbit Store {version} (Beta)\n\n");
    if review {
        let gates = if missing.is_empty() {
            "none".into()
        } else {
            missing.join(", ")
        };
        release_notes.push_str(&format!("UNRELEASED REVIEW BUNDLE. Outstanding gates: {gates}. Do not publish this review folder.\n\n"));
    }
    release_notes.push_str(notes);
    release_notes.push_str("\n\n");
    release_notes.push_str(
        &include_str!("../release-notes.md")
            .replace("{{source_bundle}}", &bundle)
            .replace("{{commit}}", &commit),
    );
    fs::write(out.join("RELEASE-NOTES.md"), release_notes)?;
    sums(&out, &files(&out)?, "SHA256SUMS")?;

    let dest = build.join(format!(
        "{}-{version}",
        if review { "review" } else { "release" }
    ));
    let previous = staging.path().join("previous");
    if dest.exists() {
        fs::rename(&dest, &previous)?;
    }
    if let Err(err) = fs::rename(&out, &dest) {
        if previous.exists() {
            fs::rename(&previous, &dest)?;
        }
        bail!("could not install staged bundle: {err}");
    }
    println!("Staged {} from {commit}.", dest.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn console_deferral_requires_matching_beta_version_owner_and_reason() {
        let mut state = json!({
            "channel":"beta","version":"1.2.3-beta.1","licenseCleared":true,
            "localRegressionPassed":true,"catalogLinksVerified":true,"betaLimitationsDocumented":true
        });
        let mut deferral = json!({"version":"1.2.3-beta.1","authorizedByOwner":true,"reason":"pending console check"});
        state["betaConsoleCheckDeferred"] = deferral.clone();
        assert!(blockers(&state).is_empty());
        for (key, bad) in [
            ("version", json!("1.2.2")),
            ("authorizedByOwner", json!(false)),
            ("reason", json!(" ")),
        ] {
            let original = deferral[key].take();
            deferral[key] = bad;
            state["betaConsoleCheckDeferred"] = deferral.clone();
            assert_eq!(blockers(&state), ["betaConsoleSmokePassed"]);
            deferral[key] = original;
        }
        state["channel"] = json!("stable");
        assert!(blockers(&state).contains(&"consoleTestPassed"));
    }
}
