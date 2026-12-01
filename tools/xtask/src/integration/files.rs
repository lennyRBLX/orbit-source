use std::{
    fs::{self, File, FileTimes},
    os::unix::fs::symlink,
    path::Path,
    time::{Duration, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use super::{Service, wait};

fn action(service: &Service, input: Value) -> Result<Value> {
    service.call("/files/action", Some(input))
}

fn operation(service: &Service, request: Value) -> Result<Value> {
    let started = action(service, request)?;
    let id = started["operation"]["id"]
        .as_str()
        .context("file operation ID missing")?;
    wait(|| {
        let status = service.call("/files/status", None)?;
        let operation = &status["operation"];
        ensure!(
            operation["id"] == id,
            "another file operation replaced {id}"
        );
        Ok(matches!(
            operation["state"].as_str(),
            Some("complete" | "failed" | "cancelled")
        )
        .then(|| operation.clone()))
    })
}

pub(super) fn check(service: &Service, home: &Path) -> Result<()> {
    let source = home.join("Files source");
    let destination = home.join("Files destination");
    let unowned = home.join("outside files source.txt");
    fs::create_dir_all(source.join("nested"))?;
    fs::write(&unowned, b"unrelated")?;
    let payload = b"source bytes";
    let source_file = source.join("nested/data.txt");
    fs::write(&source_file, payload)?;
    let modified = UNIX_EPOCH + Duration::new(1_234_567_890, 123_456_789);
    File::open(&source_file)?.set_times(FileTimes::new().set_modified(modified))?;
    let modified = fs::metadata(&source_file)?.modified()?;
    symlink(&unowned, source.join("linked file"))?;

    let list = service.call(
        "/files/list",
        Some(json!({"storageId":"desktop", "path":"homebrew/Files source"})),
    )?;
    let rows = list["entries"]
        .as_array()
        .context("directory rows missing")?;
    ensure!(rows.len() == 1 && rows[0]["name"] == "nested");

    action(
        service,
        json!({"action":"folder","storageId":"desktop","path":"homebrew","name":"Files destination"}),
    )?;
    let copy = json!({"action":"copy", "storageId":"desktop", "path":"homebrew/Files source",
                      "toStorageId":"desktop", "toPath":"homebrew/Files destination"});
    let rejected = operation(service, copy.clone())?;
    ensure!(
        rejected["state"] == "failed" && !destination.join("Files source").exists(),
        "{rejected}"
    );

    let measure = operation(
        service,
        json!({"action":"measure", "storageId":"desktop", "path":"homebrew/Files source"}),
    )?;
    ensure!(
        measure["state"] == "complete" && measure["sizeBytes"] == payload.len(),
        "{measure}"
    );
    fs::remove_file(source.join("linked file"))?;
    fs::create_dir(destination.join("Files source"))?;
    let stale = destination.join(".orbit-copy-files-0123456789abcdef");
    fs::create_dir(&stale)?;
    fs::write(stale.join("incomplete"), b"staged bytes")?;
    let copied = operation(service, copy)?;
    ensure!(
        copied["state"] == "complete" && copied["name"] == "Files source (2)",
        "{copied}"
    );
    ensure!(copied["processedBytes"] == payload.len());
    ensure!(!stale.exists());
    let copied_file = destination.join("Files source (2)/nested/data.txt");
    ensure!(fs::read(&copied_file)? == payload);
    ensure!(fs::metadata(copied_file)?.modified()? == modified);
    ensure!(source_file.exists() && destination.join("Files source").exists());
    ensure!(
        !destination
            .read_dir()?
            .any(|entry| entry.is_ok_and(|entry| entry
                .file_name()
                .to_string_lossy()
                .starts_with(".orbit-copy-")))
    );

    action(
        service,
        json!({"action":"rename","storageId":"desktop","path":"homebrew/Files destination/Files source (2)",
                           "name":"Files renamed"}),
    )?;
    let moved = operation(
        service,
        json!({"action":"move","storageId":"desktop","path":"homebrew/Files destination/Files renamed",
                                          "toStorageId":"desktop","toPath":"homebrew"}),
    )?;
    ensure!(
        moved["state"] == "complete" && home.join("Files renamed/nested/data.txt").exists(),
        "{moved}"
    );
    ensure!(!destination.join("Files renamed").exists());
    symlink(&unowned, home.join("Files renamed/link"))?;
    let deleted = operation(
        service,
        json!({"action":"delete","storageId":"desktop","path":"homebrew/Files renamed"}),
    )?;
    ensure!(
        deleted["state"] == "complete" && !home.join("Files renamed").exists(),
        "{deleted}"
    );
    ensure!(fs::read(unowned)? == b"unrelated");
    Ok(())
}
