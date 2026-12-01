use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};
use tempfile::{TempDir, tempdir};

struct Fixture {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
    root: TempDir,
}

impl Fixture {
    fn new(executable: &Path) -> Result<Self> {
        let root = tempdir()?;
        let mut child = Command::new(executable)
            .arg(root.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .with_context(|| format!("starting {}", executable.display()))?;
        Ok(Self {
            input: child.stdin.take(),
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
            root,
        })
    }

    #[track_caller]
    fn call(&mut self, op: &str, mut request: Value) -> Value {
        request["op"] = json!(op);
        let writer = self.input.as_mut().unwrap();
        writeln!(writer, "{request}").expect("writing library fixture request");
        writer.flush().expect("flushing library fixture request");
        let mut line = String::new();
        self.output
            .read_line(&mut line)
            .expect("reading library fixture response");
        serde_json::from_str(&line).unwrap_or_else(|error| {
            panic!("library fixture {op}: invalid response {line:?}: {error}")
        })
    }

    fn path(&self, filename: &str) -> PathBuf {
        self.root.path().join(filename)
    }

    fn finish(mut self) -> Result<()> {
        self.input.take();
        ensure!(self.child.wait()?.success(), "library fixture failed");
        Ok(())
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn build() -> Value {
    json!({
        "id": "new-build", "title": "Fixture", "title_id": "PPSA12345", "platform": "ps5",
        "source": "archive", "format": "exFAT", "remote_version": "1.10", "remote_edition": "Standard"
    })
}

fn inventory(path: impl AsRef<Path>, version: &str) -> Value {
    json!({
        "path": path.as_ref(), "titleId": "PPSA12345", "title": "Fixture", "platform": "ps5",
        "edition": "Standard", "version": version, "format": "exFAT", "onDrive": true,
        "installed": true
    })
}

fn version_matching(f: &mut Fixture) {
    let game = inventory("selected", "1.9");
    for (updates, expected) in [
        (json!({}), json!("1.10")),
        (json!({"remote_edition": "Deluxe"}), Value::Null),
        (json!({"platform": "ps4"}), Value::Null),
        (json!({"title_id": "PPSA12346"}), Value::Null),
        (json!({"filename": "PPSA12346-v1.10.exfat"}), Value::Null),
        (json!({"remote_version": "1.10 or 2"}), Value::Null),
        (json!({"remote_version": ""}), Value::Null),
        (
            json!({"remote_version": "", "filename": "fixture-v1.1-v1.2.exfat"}),
            Value::Null,
        ),
        (
            json!({"format": "PKG", "remote_label": "Update v1.10"}),
            Value::Null,
        ),
        (
            json!({"format": "PKG", "remote_label": "Base v1.10"}),
            json!("1.10"),
        ),
        (json!({"remote_version": "1.8"}), json!("1.8")),
    ] {
        let mut release = build();
        release
            .as_object_mut()
            .unwrap()
            .extend(updates.as_object().unwrap().clone());
        assert_eq!(
            f.call("match", json!({"games": [game], "release": release})),
            expected,
            "{updates}"
        );
    }
    assert!(
        f.call("compare", json!({"a": "1.8", "b": "1.9"}))
            .as_i64()
            .unwrap()
            < 0
    );

    f.call("configure", json!({"catalog": build()}));
    for (index, filename) in ["fixture-v1.10.exfat", ""].into_iter().enumerate() {
        f.call("configure", json!({"cachedFilename": filename}));
        let result = f.call("choices", json!({"games": [game], "requestMetadata": true}));
        assert_eq!(result[0]["availableVersion"], "1.10");
        let snapshot = f.call("snapshot", json!({}));
        assert_eq!(snapshot["metadataRequests"], index + 1);
        assert_eq!(snapshot["jobCount"], 0);
        assert_eq!(snapshot["writes"], 0);

        let equivalent = inventory("selected", "01.010.00");
        let result = f.call(
            "choices",
            json!({"games": [equivalent], "requestMetadata": false}),
        );
        assert!(result[0].get("availableVersion").is_none());
        assert_eq!(result[0]["versions"].as_array().unwrap().len(), 1);
        assert_eq!(f.call("snapshot", json!({}))["metadataRequests"], index + 1);
    }
    let result = f.call(
        "choices",
        json!({"games": [inventory("selected", "")], "requestMetadata": true}),
    );
    assert!(result[0].get("versions").is_none());

    let mut archived = build();
    archived["id"] = json!("archive-build");
    archived["remote_version"] = json!("1.12");
    archived["remote_catalog_id"] = json!("protobuf");
    f.call("configure", json!({"archivedRelease": archived}));
    let result = f.call("choices", json!({"games": [game], "requestMetadata": true}));
    assert_eq!(result[0]["availableVersion"], "1.12");
    assert_eq!(
        result[0]["versions"][1],
        json!({"releaseId": "archive-build", "version": "1.12", "format": "exFAT", "provider": "protobuf"}),
    );
}

fn recovery(f: &mut Fixture) -> Result<()> {
    let selected = f.path("selected");
    let other = f.path("other");
    let save = f.path("save");
    for file in [&selected, &other, &save] {
        fs::write(file, b"fixture")?;
    }
    let job = json!({
        "id": "replacement", "release": build(), "status": "paused", "autoInstall": true,
        "phase": "removal", "path": selected, "from": "2.0", "target": "1.10", "edition": "Standard"
    });
    assert_eq!(f.call("set-job", job.clone()), true);
    assert_eq!(f.call("save", json!({})), 0);
    f.call("configure", json!({"rejectSave": true}));
    assert_eq!(f.call("cancel", json!({"id": "replacement"})), 503);
    let unchanged = f.call("snapshot", json!({}));
    assert_eq!(unchanged["phase"], "removal");
    assert_eq!(unchanged["status"], "paused");
    assert_eq!(unchanged["autoInstall"], true);
    f.call("configure", json!({"rejectSave": false}));
    assert_eq!(f.call("cancel", json!({"id": "replacement"})), 202);
    assert_eq!(f.call("replacement", json!({})), Value::Null);
    let cancelled = f.call("snapshot", json!({}));
    assert_eq!(cancelled["status"], "cancelled");
    assert_eq!(cancelled["autoInstall"], false);
    assert!(selected.is_file());

    assert_eq!(f.call("set-job", job), true);
    assert_eq!(f.call("save", json!({})), 0);
    assert_eq!(f.call("pin-source", json!({"name": "selected"})), 0);
    let old = inventory(&selected, "2.0");
    let other_copy = inventory(&other, "2.0");
    assert_eq!(
        f.call(
            "source-shared",
            json!({"games": [old, old], "uniqueTitle": false})
        ),
        true
    );
    for unique in [false, true] {
        assert_eq!(
            f.call(
                "source-shared",
                json!({"games": [old, other_copy], "uniqueTitle": unique})
            ),
            unique
        );
    }
    assert_ne!(f.call("remove", json!({"name": "other"})), 0);
    assert_eq!(f.call("remove", json!({"name": "selected"})), 0);
    assert!(!selected.exists());

    f.call("reload", json!({}));
    assert_eq!(
        f.call("reconcile", json!({"games": [old, other_copy]}))["phase"],
        "removal"
    );
    f.call("configure", json!({"connected": false}));
    assert_eq!(
        f.call("reconcile", json!({"games": []}))["phase"],
        "removed"
    );
    f.call("configure", json!({"connected": true, "rejectSave": true}));
    assert_eq!(
        f.call("reconcile", json!({"games": []}))["phase"],
        "removed"
    );
    let disconnected = f.call("replacement", json!({}));
    assert_eq!(disconnected["id"], "replacement");
    assert_eq!(disconnected["path"], json!(selected));
    assert_eq!(disconnected["status"], "paused");
    assert_eq!(disconnected["phase"], "removed");
    assert_eq!(disconnected["native"], false);
    assert_eq!(disconnected["error"], "Reconnect the selected drive first.");
    f.call("configure", json!({"rejectSave": false}));
    let transfer = f.call("reconcile", json!({"games": []}));
    assert_eq!(transfer["phase"], "transfer");
    assert_eq!(transfer["status"], "queued");

    f.call("reload", json!({}));
    fs::write(&selected, b"new copy")?;
    assert_eq!(
        f.call("reconcile", json!({"games": []}))["writes"],
        transfer["writes"]
    );
    f.call("status", json!({"status": "complete"}));
    assert_eq!(
        f.call("reconcile", json!({"games": []}))["phase"],
        "install"
    );

    f.call(
        "configure",
        json!({"receipt": {"shadowMount": "registered", "path": "/target/fixture"}}),
    );
    for (path, version) in [("/other/fixture", "1.10"), ("/target/fixture", "1.9")] {
        assert_ne!(
            f.call("reconcile", json!({"games": [inventory(path, version)]}))["phase"],
            ""
        );
    }
    assert_eq!(
        f.call(
            "reconcile",
            json!({"games": [inventory("/target/fixture", "01.010")]})
        )["phase"],
        ""
    );
    assert_eq!(fs::read(selected)?, b"new copy");
    assert_eq!(fs::read(other)?, b"fixture");
    assert_eq!(fs::read(save)?, b"fixture");
    Ok(())
}

fn native_removal(f: &mut Fixture) -> Result<()> {
    let title = f.path("PPSA12345");
    fs::create_dir(&title)?;
    let package = title.join("app.pkg");
    let mut release = build();
    release["format"] = json!("PKG");
    assert_eq!(
        f.call(
            "set-job",
            json!({
                "id": "native-job", "release": release, "status": "paused", "native": true,
                "phase": "removal", "path": title, "target": "1.10", "edition": "Standard"
            })
        ),
        true
    );
    fs::write(&package, b"fixture")?;
    assert_eq!(
        f.call("reconcile", json!({"games": []}))["phase"],
        "removal"
    );

    fs::remove_file(package)?;
    let mut game = inventory(&title, "1.9");
    game["format"] = json!("PKG");
    game["onDrive"] = json!(false);
    assert_eq!(
        f.call("reconcile", json!({"games": [game]}))["phase"],
        "removal"
    );
    assert_eq!(
        f.call("reconcile", json!({"games": []}))["phase"],
        "transfer"
    );
    Ok(())
}

pub(super) fn run(executable: &Path) -> Result<()> {
    let mut fixture = Fixture::new(executable)?;
    version_matching(&mut fixture);
    recovery(&mut fixture)?;
    native_removal(&mut fixture)?;
    fixture.finish()?;
    println!("Library version matching, cancellation, exact-copy removal and recovery passed");
    Ok(())
}
