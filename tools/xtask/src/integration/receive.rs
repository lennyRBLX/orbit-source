use std::{fs, net::TcpListener, os::unix::fs::PermissionsExt};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{Fixture, Service, wait};

fn sha256(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

fn status(service: &Service, state: &str, offset: usize) -> Result<Value> {
    wait(|| {
        let value = service.call("/receive", None)?;
        ensure!(
            value["state"] != "error",
            "receiver failed: {}",
            value["error"]
        );
        Ok((value["state"] == state && value["offset"] == offset).then_some(value))
    })
}

fn send_chunk(
    service: &Service,
    id: &str,
    offset: usize,
    bytes: &[u8],
    digest: &str,
) -> Result<reqwest::blocking::Response> {
    Ok(service
        .client
        .post(format!("{}/api/v1/receive/chunk", service.url))
        .bearer_auth(&service.token)
        .header("Content-Type", "application/octet-stream")
        .header("X-Orbit-Transfer", id)
        .header("X-Orbit-Offset", offset.to_string())
        .header("X-Orbit-SHA256", digest)
        .body(bytes.to_vec())
        .send()?)
}

fn chunk(service: &Service, id: &str, offset: usize, bytes: &[u8]) -> Result<()> {
    send_chunk(service, id, offset, bytes, &sha256(bytes))?
        .error_for_status()
        .context("sending checked receiver chunk")?;
    Ok(())
}

fn check_window(service: &Service, id: &str) -> Result<()> {
    let first = send_chunk(service, id, 0, b"a", &"0".repeat(64))?
        .error_for_status()?
        .json::<Value>()?;
    ensure!(
        first["acceptedOffset"] == 1 && first["offset"] == 0,
        "{first}"
    );
    for offset in 1..4 {
        chunk(service, id, offset, b"x")?;
    }
    let full = send_chunk(service, id, 4, b"x", &sha256(b"x"))?;
    ensure!(
        full.status() == 429,
        "the active write counted outside the receiver window"
    );
    let rejected = wait(|| {
        let value = service.call("/receive", None)?;
        Ok((value["state"] == "error").then_some(value))
    })?;
    ensure!(
        rejected["error"] == "Chunk checksum did not match. Retry this chunk.",
        "{rejected}"
    );
    ensure!(
        rejected["acceptedOffset"] == 0
            && rejected["offset"] == 0
            && rejected["bufferedChunks"] == 0,
        "{rejected}"
    );
    service.call("/receive/resume", Some(json!({"id":id})))?;
    status(service, "ready", 0)?;
    Ok(())
}

fn claim(service: &mut Service, id: &str, bundle: &str, offset: usize) -> Result<()> {
    let original = service.token.clone();
    let session = service.call("/session", None)?;
    let code = super::str_at(&session, "pairCode")?;
    let paired = service.call("/pair", Some(json!({"code":code})))?;
    let claimant = super::str_at(&paired, "token")?.to_owned();
    ensure!(claimant != original);
    service.token = claimant;

    let foreign = wait(|| {
        let status = service.call("/receive", None)?;
        Ok((status["canRecoverPairing"] == true).then_some(status))
    })?;
    ensure!(
        foreign["state"] == "other-client" && foreign["bundleState"] == "other-client",
        "{foreign}"
    );
    ensure!(
        foreign.get("filename").is_none() && foreign.get("bundle").is_none(),
        "{foreign}"
    );
    let ticket = super::str_at(&foreign, "recoveryTicket")?;
    let wrong_code = if code == "000000" { "000001" } else { "000000" };
    let denied = service
        .client
        .post(format!("{}/api/v1/receive/recover", service.url))
        .bearer_auth(&service.token)
        .json(&json!({"action":"inspect","confirmed":true,"ticket":ticket,"code":wrong_code}))
        .send()?;
    ensure!(denied.status() == 403);
    let reviewed = service.call(
        "/receive/recover",
        Some(json!({"action":"inspect","confirmed":true,"ticket":ticket,"code":code})),
    )?;
    ensure!(
        reviewed["id"] == id && reviewed["offset"] == offset && reviewed["bundle"]["id"] == bundle,
        "{reviewed}"
    );
    let claimed = service.call(
        "/receive/recover",
        Some(json!({"action":"claim","confirmed":true,"ticket":ticket,"code":code,"id":id,"bundle":bundle})),
    )?;
    ensure!(
        claimed["recoveryProofRequired"] == true && claimed["offset"] == offset,
        "{claimed}"
    );
    let old = service
        .client
        .get(format!("{}/api/v1/receive", service.url))
        .bearer_auth(original)
        .send()?
        .error_for_status()?
        .json::<Value>()?;
    ensure!(
        old["state"] == "other-client" && old.get("filename").is_none(),
        "{old}"
    );
    Ok(())
}

fn disk_identity(service: &Service, homebrew: &std::path::Path) -> Result<()> {
    let file = "e".repeat(32);
    let bytes = b"original bytes";
    let changed = b"modified bytes";
    service.call(
        "/receive",
        Some(json!({"id":file, "filename":"standalone.ELF",
                   "storageId":"desktop", "size":bytes.len()})),
    )?;
    status(service, "ready", 0)?;
    chunk(service, &file, 0, bytes)?;
    status(service, "ready", bytes.len())?;
    let partial = homebrew.join(format!(".orbit-zero-{file}.part"));

    fs::write(&partial, changed)?;
    service.call(
        "/receive/finish",
        Some(json!({"id":file, "sha256":sha256(bytes)})),
    )?;
    let rejected = wait(|| {
        let value = service.call("/receive", None)?;
        Ok((value["state"] == "error").then_some(value))
    })?;
    ensure!(
        rejected["error"] == "Complete-file checksum did not match. The partial file was retained.",
        "{rejected}"
    );
    ensure!(fs::read(&partial)? == changed);
    ensure!(!homebrew.join("standalone.ELF").exists());

    let original = homebrew.join("keep-partial");
    fs::rename(&partial, &original)?;
    fs::write(&partial, bytes)?;
    service.call("/receive/cancel", Some(json!({"id":file})))?;
    let rejected = wait(|| {
        let value = service.call("/receive", None)?;
        Ok((value["state"] == "error").then_some(value))
    })?;
    ensure!(
        rejected["error"] == "The partial file changed; it was not deleted.",
        "{rejected}"
    );
    ensure!(fs::read(&partial)? == bytes && fs::read(original)? == changed);
    Ok(())
}

pub(super) fn resume_bundle(fixture: &Fixture) -> Result<()> {
    let root = tempfile::tempdir()?;
    let homebrew = root.path().join("drive/homebrew");
    fs::create_dir_all(&homebrew)?;
    let port = TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port();
    let folder = "b".repeat(32);
    let file = "f".repeat(32);
    let prefix = b"saved bytes";
    let tail = b" and remaining bytes";
    let bytes = [prefix.as_slice(), tail.as_slice()].concat();
    let mut service = Service::start_with(
        root.path(),
        fixture,
        port,
        false,
        &[
            ("ORBIT_TEST_RECEIVE_DELAY_MS", "1500"),
            ("ORBIT_TEST_RECEIVE_RECOVERY_IDLE_MS", "100"),
        ],
    )?;
    service.call(
        "/receive/bundle",
        Some(
            json!({"action":"open", "bundle":folder, "name":"Receiver fixture",
                    "storageId":"desktop", "totalBytes":bytes.len()}),
        ),
    )?;
    let begin = json!({"id":file, "bundle":folder, "directory":"nested",
                       "filename":"app.ELF", "storageId":"desktop", "size":bytes.len()});
    let mut unsafe_begin = begin.clone();
    unsafe_begin["directory"] = json!("../outside");
    let rejected = service
        .client
        .post(format!("{}/api/v1/receive", service.url))
        .bearer_auth(&service.token)
        .json(&unsafe_begin)
        .send()?;
    ensure!(
        rejected.status() == 400,
        "receiver accepted a traversing destination"
    );

    service.call("/receive", Some(begin.clone()))?;
    status(&service, "ready", 0)?;
    let repeated = service.call("/receive", Some(begin.clone()))?;
    ensure!(repeated["state"] == "ready" && repeated["offset"] == 0);
    let mut conflicting = begin;
    conflicting["filename"] = json!("different.ELF");
    let rejected = service
        .client
        .post(format!("{}/api/v1/receive", service.url))
        .bearer_auth(&service.token)
        .json(&conflicting)
        .send()?;
    ensure!(
        rejected.status() == 409,
        "receiver reassigned an active transfer ID"
    );
    check_window(&service, &file)?;
    chunk(&service, &file, 0, prefix)?;
    status(&service, "ready", prefix.len())?;
    claim(&mut service, &file, &folder, prefix.len())?;
    let published = homebrew.join("Receiver fixture");
    ensure!(
        !published.exists(),
        "receiver exposed its staging directory"
    );
    service.stop()?;

    let token = service.token.clone();
    let mut service = Service::start(root.path(), fixture, port, false)?;
    service.token = token;
    let restored = status(&service, "ready", prefix.len())?;
    ensure!(restored["bundle"]["id"] == folder && restored["recoveryProofRequired"] == true);
    service.call(
        "/receive/resume",
        Some(json!({"id":file, "prefixBytes":prefix.len(), "prefixSha256":sha256(prefix)})),
    )?;
    status(&service, "ready", prefix.len())?;
    chunk(&service, &file, prefix.len(), tail)?;
    status(&service, "ready", bytes.len())?;
    service.call(
        "/receive/finish",
        Some(json!({"id":file, "sha256":sha256(&bytes)})),
    )?;
    let complete = status(&service, "complete", bytes.len())?;
    ensure!(complete["bundle"]["files"] == 1);
    ensure!(
        !published.exists(),
        "receiver exposed the file before folder commit"
    );
    // Simulate a power loss after publishing the file but before saving the bundle count.
    service.stop()?;
    let journal_path = root.path().join("state/receive-bundle.json");
    let mut journal: Value = serde_json::from_slice(&fs::read(&journal_path)?)?;
    journal["files"] = json!(0);
    journal["bytes"] = json!(0);
    journal["last"] = json!("");
    fs::write(journal_path, serde_json::to_vec(&journal)?)?;
    let token = service.token.clone();
    let mut service = Service::start(root.path(), fixture, port, false)?;
    service.token = token;
    let reconciled = status(&service, "complete", bytes.len())?;
    ensure!(
        reconciled["bundle"]["files"] == 1 && reconciled["bundle"]["bytes"] == bytes.len(),
        "{reconciled}"
    );

    let commit = json!({"action":"commit", "bundle":folder, "files":1, "totalBytes":bytes.len()});
    fs::create_dir(&published)?;
    let sentinel = published.join("keep");
    fs::write(&sentinel, b"existing folder")?;
    let occupied = service
        .client
        .post(format!("{}/api/v1/receive/bundle", service.url))
        .bearer_auth(&service.token)
        .json(&commit)
        .send()?;
    ensure!(
        occupied.status() == 409,
        "receiver overwrote an existing destination"
    );
    ensure!(fs::read(&sentinel)? == b"existing folder");
    fs::remove_file(sentinel)?;
    fs::remove_dir(&published)?;
    let committed = service.call("/receive/bundle", Some(commit))?;
    ensure!(committed["bundle"]["state"] == "complete");
    let file = published.join("nested/app.ELF");
    ensure!(fs::read(&file)? == bytes, "published receiver bytes differ");
    ensure!(fs::metadata(file)?.permissions().mode() & 0o777 == 0o755);
    disk_identity(&service, &homebrew)?;
    service.stop()?;
    Ok(())
}
