use super::wire::{WireArchives, integer, string, varint};
use super::*;

const REVISION: u64 = 1_796_000_001;

pub const CASES: &[Case] = &[
    (
        "protobuf_startup_page_metadata_and_selected_downloads",
        startup,
    ),
    ("protobuf_refresh_is_atomic_and_keeps_saved_jobs", refresh),
];

fn archives(server: &Fixture, revision: u64, change_route: bool) -> Result<WireArchives> {
    let mut index = Vec::new();
    string(&mut index, 1, "456");
    string(&mut index, 2, "ps5");
    string(&mut index, 3, "A package fixture");
    string(
        &mut index,
        4,
        "https://pspkg.com/ps5/package-fixture-456.html",
    );
    integer(&mut index, 5, 2);
    let mut game = Vec::new();
    string(&mut game, 1, "package-fixture");
    string(&mut game, 2, "A package fixture");
    string(&mut game, 3, "2026-10-10");
    integer(&mut game, 4, 93);
    varint(&mut game, 5 * 8 + 5);
    game.extend(12.5_f32.to_le_bytes());
    string(&mut game, 8, index);
    string(&mut game, 9, "PPSA10001");
    string(&mut game, 10, "https://images.example.org/cover.png");
    string(&mut game, 11, "https://images.example.org/screenshot.png");
    string(&mut game, 12, "https://images.example.org/fallback.png");
    string(&mut game, 13, "2026-11-01");
    string(&mut game, 14, "2026-11-02");
    let mut key = Vec::new();
    integer(&mut key, 1, 2);
    string(&mut key, 2, "package-fixture");
    string(&mut key, 3, "ps5");
    let mut link = Vec::new();
    let file = if change_route {
        "changed.pkg"
    } else {
        "base.pkg"
    };
    string(&mut link, 1, server.url(&format!("/{file}")));
    string(&mut link, 2, "A package Part 2.pkg");
    integer(&mut link, 3, 300);
    string(&mut link, 4, "1.02");
    string(&mut link, 5, "pkg");
    string(&mut link, 6, "orbit-v8");
    string(&mut link, 7, "ok_head");
    integer(&mut link, 8, REVISION);
    string(&mut link, 9, "content-length");
    string(&mut link, 10, "old.pkg");
    string(&mut link, 11, "1.01");
    let mut release = Vec::new();
    string(&mut release, 1, &key);
    string(&mut release, 2, "package-fixture");
    string(&mut release, 3, &link);
    let mut addon = Vec::new();
    string(&mut addon, 1, key);
    string(&mut addon, 2, "addon-fixture");
    string(&mut addon, 3, "An addon fixture");
    string(&mut addon, 4, [1, 3]);
    let mut addon_link = Vec::new();
    string(&mut addon_link, 1, server.url("/extra.pkg"));
    integer(&mut addon_link, 3, 50);
    integer(&mut addon_link, 12, 1);
    string(&mut addon, 5, addon_link);
    let mut franchise = Vec::new();
    string(&mut franchise, 1, "Archive Collection");
    string(&mut franchise, 2, "A package fixture");
    WireArchives::new(
        revision,
        [&[game], &[release], &[addon], &[franchise]],
        1,
        1,
        1,
    )
}

fn open(suite: &Suite, directory: &Path, server: &Fixture) -> Result<Driver> {
    suite.driver_with(
        directory,
        &[
            (
                "ORBIT_TEST_CATALOG_MANIFEST_URL",
                &server.url("/data/manifest.json"),
            ),
            ("ORBIT_TEST_CATALOG_NO_COOLDOWN", "1"),
        ],
    )
}

fn settled(service: &Driver) -> Value {
    let start = Instant::now();
    loop {
        let status = call!(service, "catalog-status");
        if status["busy"] == false && status["checkedAt"].as_i64().unwrap() > 0 {
            return status;
        }
        assert!(start.elapsed() < Duration::from_secs(10));
        thread::sleep(Duration::from_millis(15));
    }
}

fn startup(suite: &Suite) -> Result<()> {
    let server = Fixture::new()?;
    let directory = tempfile::tempdir()?;
    server.download("/data/manifest.json", Reply::new(503, []));
    let service = open(suite, directory.path(), &server)?;
    let first = settled(&service);
    assert_eq!(first["revision"], 0);
    assert_eq!(first["cached"], false);
    assert!(text(&first["error"]).contains("503"));
    assert_eq!(call!(service, "catalogue"), json!([]));

    archives(&server, REVISION, false)?.serve(&server);
    assert_eq!(call!(service, "catalog-refresh"), 202);
    let status = settled(&service);
    assert_eq!(status["revision"], REVISION);
    assert_eq!(status["gameCount"], 1);
    assert_eq!(status["addonCount"], 1);
    let browse = call!(service, "catalogue");
    let [row] = rows(&browse) else {
        panic!("expected one game")
    };
    assert_eq!(row["gameId"], "package-fixture");
    assert_eq!(row["catalogueOnly"], true);
    assert_eq!(row["collections"], json!(["Archive Collection"]));
    assert_eq!(row["downloadFormats"], json!(["PKG"]));
    assert_eq!(
        row["downloadFacets"],
        json!([["PKG", "", "remote", "127.0.0.1", 1]])
    );
    assert_eq!(row["sizeEstimateBytes"], 300);
    assert!(row.get("cover").is_none());
    assert!(row.get("thumbnailUrls").is_none());
    assert!(row.get("url").is_none());
    let summary = call!(service, "catalog-page", ids = row["id"]);
    assert_eq!(
        summary["games"][0]["cover"],
        "/api/v1/art/package-fixture/cover"
    );
    assert_eq!(
        summary["games"][0]["coverFallback"],
        "https://images.example.org/fallback.png"
    );
    assert_eq!(
        summary["games"][0]["insights"]["metacritic"]["checkedAt"],
        "2026-11-01"
    );
    assert!(summary["games"][0].get("thumbnailUrls").is_none());
    assert_eq!(server.paths().len(), 6);

    let details = call!(service, "catalog-detail", id = row["id"]);
    assert_eq!(details["pspkgIndexed"], true);
    assert_eq!(details["pspkg"][0]["id"], "pspkg-ps5-456");
    assert_eq!(
        details["thumbnailUrls"],
        json!(["https://images.example.org/screenshot.png"])
    );
    let choice = &details["releases"][0];
    assert_eq!(choice["sizeBytes"], 300);
    assert_eq!(choice["version"], "1.02");
    assert_eq!(choice["fileName"], "A package Part 2.pkg");
    assert_eq!(choice["catalogueSources"], json!(["orbit-v8"]));
    assert_eq!(choice["alternateFileNames"], json!(["old.pkg"]));
    assert!(choice.get("url").is_none());
    assert_eq!(
        call!(service, "catalog-choice", id = choice["id"])["url"],
        server.url("/base.pkg")
    );

    let addons = call!(service, "catalog-addons");
    assert_eq!(addons[0]["baseGameId"], "package-fixture");
    assert_eq!(addons[0]["addonTypes"], json!(["dlc", "fix"]));
    let option = call!(service, "catalog-detail", id = addons[0]["id"]);
    assert_eq!(option["releases"][0]["fileSizeIsEstimate"], true);
    assert_eq!(option["releases"][0]["sizeBytes"], 0);
    assert_eq!(option["releases"][0]["sizeEstimateBytes"], 50);
    assert_eq!(server.paths().len(), 6);
    Ok(())
}

fn refresh(suite: &Suite) -> Result<()> {
    let server = Fixture::new()?;
    let directory = tempfile::tempdir()?;
    let base = archives(&server, REVISION, false)?;
    base.serve(&server);
    let service = open(suite, directory.path(), &server)?;
    assert_eq!(settled(&service)["revision"], REVISION);
    let anchor = call!(service, "catalogue")[0]["id"].clone();
    let details = call!(service, "catalog-detail", id = anchor);
    let choice = &details["releases"][0]["id"];
    assert_eq!(call!(service, "save-job", id = choice), 0);
    let persisted = directory.path().join("catalogue.pb.cache");
    let cache = fs::read(&persisted)?;

    let next = archives(&server, REVISION + 1, true)?;
    next.serve(&server);
    // First fail an archive digest, then pass all digests with a foreign header.
    server.download("/data/games.pb.gz", Reply::new(200, &base.files[0]));
    assert_eq!(call!(service, "catalog-refresh"), 202);
    assert_eq!(settled(&service)["revision"], REVISION);
    assert_eq!(fs::read(&persisted)?, cache);

    let mut mixed = archives(&server, REVISION + 1, true)?;
    mixed.files[3] = base.files[3].clone();
    mixed.update_digests();
    mixed.serve(&server);
    assert_eq!(call!(service, "catalog-refresh"), 202);
    let rejected = settled(&service);
    assert_eq!(rejected["revision"], REVISION);
    assert!(text(&rejected["error"]).contains("different revisions"));
    assert_eq!(call!(service, "catalog-detail", id = anchor), details);
    assert_eq!(fs::read(&persisted)?, cache);

    next.serve(&server);
    assert_eq!(call!(service, "catalog-refresh"), 202);
    assert_eq!(settled(&service)["revision"], REVISION + 1);
    assert_eq!(call!(service, "catalog-choice", id = choice), Value::Null);
    assert_eq!(call!(service, "catalogue")[0]["id"], anchor);
    assert_eq!(call!(service, "jobs")[0]["releaseId"], *choice);
    drop(service);

    let offline = suite.driver(directory.path())?;
    assert_eq!(call!(offline, "catalog-status")["revision"], REVISION + 1);
    assert_eq!(call!(offline, "jobs")[0]["releaseId"], *choice);
    assert_eq!(call!(offline, "resave-state"), 0);
    let saved = load(directory.path().join("state.json"))?;
    assert_eq!(saved["jobs"][0]["release"]["url"], server.url("/base.pkg"));
    Ok(())
}

/* Opt-in smoke test for the .pb.gz files produced by orbit-store. Run with
 * ORBIT_CATALOG_DATA and ORBIT_TEST_HOST_BINARY pointing to local artifacts. */
pub(super) fn real_http() -> Result<()> {
    use std::{net::TcpListener, sync::mpsc};
    let data = PathBuf::from(env::var_os("ORBIT_CATALOG_DATA").context(
        "Set ORBIT_CATALOG_DATA to the directory containing the packaged Protobuf archives.",
    )?);
    let executable = PathBuf::from(
        env::var_os("ORBIT_TEST_HOST_BINARY")
            .context("Set ORBIT_TEST_HOST_BINARY to the native build/orbit-test executable.")?,
    );
    let data_server = Fixture::new()?;
    for name in [
        "manifest.json",
        "games.pb.gz",
        "release_locations.pb.gz",
        "addons.pb.gz",
        "franchises.pb.gz",
    ] {
        data_server.download(
            format!("/data/{name}"),
            Reply::new(200, fs::read(data.join(name))?),
        );
    }
    let manifest = load(data.join("manifest.json"))?;
    let revision = manifest["packagedAtUnixSeconds"]
        .as_u64()
        .context("manifest revision")?;

    struct Host {
        child: Child,
        pid: u32,
        base: String,
        token: String,
        client: reqwest::blocking::Client,
    }

    impl Host {
        fn start(path: &Path, state: &Path, storage: &Path, server: &Fixture) -> Result<Self> {
            let port = TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
            let timed = cfg!(target_os = "macos") && env::var_os("ORBIT_TEST_HOST_TIME").is_some();
            let mut command = if timed {
                let mut time = Command::new("/usr/bin/time");
                time.args([
                    "-l",
                    "sh",
                    "-c",
                    "printf 'Host PID: %s\\n' \"$$\"; exec \"$@\"",
                    "orbit-host",
                ])
                .arg(path);
                time
            } else {
                Command::new(path)
            };
            let mut child = command
                .arg("--state")
                .arg(state)
                .arg("--storage")
                .arg(storage)
                .arg("--port")
                .arg(port.to_string())
                .env(
                    "ORBIT_TEST_CATALOG_MANIFEST_URL",
                    server.url("/data/manifest.json"),
                )
                .env("ORBIT_TEST_URL", server.url("/base.pkg"))
                .env("ORBIT_TEST_SIZE", "300")
                .stdout(Stdio::piped())
                .spawn()
                .with_context(|| format!("starting {}", path.display()))?;
            let output = child.stdout.take().context("host output")?;
            let (lines, receive) = mpsc::channel();
            thread::spawn(move || {
                for result in BufReader::new(output).lines() {
                    let Ok(line) = result else { break };
                    let _ = lines.send(line);
                }
            });
            let mut host = Self {
                pid: child.id(),
                child,
                base: format!("http://127.0.0.1:{port}/api/v1"),
                token: String::new(),
                client: reqwest::blocking::Client::builder()
                    .no_proxy()
                    .timeout(Duration::from_secs(3))
                    .build()?,
            };
            let start = Instant::now();
            let code = loop {
                let remaining = Duration::from_secs(8).saturating_sub(start.elapsed());
                let line = receive
                    .recv_timeout(remaining)
                    .context("waiting for host pairing code")?;
                if let Some(pid) = line.strip_prefix("Host PID: ") {
                    host.pid = pid.parse()?;
                }
                if let Some(code) = line.strip_prefix("Pairing code: ") {
                    break code.to_owned();
                }
            };
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match host.get("system") {
                    Ok(_) => break,
                    Err(error) => {
                        ensure!(
                            Instant::now() < deadline && host.child.try_wait()?.is_none(),
                            "host HTTP listener did not open: {error:#}"
                        );
                        thread::sleep(Duration::from_millis(25));
                    }
                }
            }
            let pair = host.post("pair", json!({"code":code}))?;
            host.token = pair["token"].as_str().context("pairing token")?.to_owned();
            Ok(host)
        }

        fn get(&self, route: &str) -> Result<Value> {
            let response = self
                .client
                .get(format!("{}/{}", self.base, route))
                .bearer_auth(&self.token)
                .send()?;
            let status = response.status();
            let value: Value = response.json()?;
            ensure!(status.is_success(), "GET {route}: HTTP {status} {value}");
            Ok(value)
        }

        fn post(&self, route: &str, request: Value) -> Result<Value> {
            let response = self
                .client
                .post(format!("{}/{}", self.base, route))
                .bearer_auth(&self.token)
                .json(&request)
                .send()?;
            let status = response.status();
            let value: Value = response.json()?;
            ensure!(status.is_success(), "POST {route}: HTTP {status} {value}");
            Ok(value)
        }

        fn public_provider(&self, route: &str, image: bool) -> Result<String> {
            let deadline = Instant::now() + Duration::from_secs(60);
            loop {
                let response = self
                    .client
                    .get(format!("{}/{route}", self.base))
                    .bearer_auth(&self.token)
                    .send()?;
                if response.status().as_u16() == 202 && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(500));
                    continue;
                }
                ensure!(
                    response.status().as_u16() == 200,
                    "HTTP {}",
                    response.status()
                );
                if image {
                    ensure!(response.headers()["Cache-Control"] == "no-store");
                    let mime = response.headers()["Content-Type"].to_str()?.to_string();
                    let size = response.bytes()?.len();
                    ensure!(mime.starts_with("image/") && size > 0);
                    return Ok(format!("{mime}, {size} bytes"));
                }
                let result: Value = response.json()?;
                return Ok(result["version"]
                    .as_str()
                    .context("missing version")?
                    .to_owned());
            }
        }

        fn revision(&self, expected: u64) -> Result<Value> {
            let deadline = Instant::now() + Duration::from_secs(12);
            loop {
                let status = self.get("catalog/updates")?;
                if status["revision"] == expected {
                    return Ok(status);
                }
                ensure!(
                    Instant::now() < deadline,
                    "host failed to publish revision {expected}: {status}"
                );
                thread::sleep(Duration::from_millis(25));
            }
        }
    }

    impl Drop for Host {
        fn drop(&mut self) {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            let _ = Command::new("kill")
                .args(["-TERM", &self.pid.to_string()])
                .status();
            let deadline = Instant::now() + Duration::from_secs(4);
            while Instant::now() < deadline {
                if self.child.try_wait().ok().flatten().is_some() {
                    return;
                }
                thread::sleep(Duration::from_millis(20));
            }
            let _ = Command::new("kill")
                .args(["-KILL", &self.pid.to_string()])
                .status();
            let _ = self.child.wait();
        }
    }

    let directory = tempfile::tempdir()?;
    let downloads = tempfile::tempdir()?;
    let host = Host::start(
        &executable,
        directory.path(),
        downloads.path(),
        &data_server,
    )?;
    let status = host.revision(revision)?;
    ensure!(
        status["gameCount"] == manifest["counts"]["games"],
        "game count differs from the manifest"
    );
    ensure!(
        status["addonCount"] == manifest["counts"]["addons"],
        "add-on count differs from the manifest"
    );
    let games = host.get("catalog")?;
    let addons = host.get("addons")?;
    let game = rows(&games)
        .iter()
        .find(|g| {
            g["downloadCount"].as_u64().unwrap_or(0) > 0
                && g["pspkgIndexCount"].as_u64().unwrap_or(0) > 0
                && g["collections"]
                    .as_array()
                    .is_some_and(|groups| !groups.is_empty())
        })
        .context("packaged game with ordinary choices, a PSPKG index, and a collection")?;
    let id = text(&game["id"]);
    ensure!(
        game.get("cover").is_none() && game.get("url").is_none(),
        "browse row contains private or page-scoped metadata"
    );
    let metadata = host.get(&format!("catalog/metadata?ids={id}"))?;
    ensure!(metadata["games"][0]["id"] == id, "game page lookup failed");
    let detail = host.get(&format!("community-title?release={id}"))?;
    ensure!(
        detail["pspkgIndexed"] == true && !rows(&detail["pspkg"]).is_empty(),
        "missing PSPKG listing"
    );
    ensure!(
        rows(&detail["releases"])
            .iter()
            .all(|r| r.get("url").is_none() && r.get("browserUrl").is_none()),
        "private file route exposed"
    );
    let addon = rows(&addons)
        .iter()
        .find(|a| a["downloadCount"].as_u64().unwrap_or(0) > 0)
        .context("packaged add-on with choices")?;
    let detail = host.get(&format!("community-title?release={}", text(&addon["id"])))?;
    ensure!(
        !rows(&detail["releases"]).is_empty()
            && detail["releases"][0]["addonId"] == addon["addonId"],
        "missing add-on choices or context"
    );
    println!(
        "real archives revision {revision}: {} browse rows, {} add-ons",
        rows(&games).len(),
        rows(&addons).len()
    );
    drop(host);
    if let Ok(game_id) = env::var("ORBIT_TEST_PUBLIC_GAME") {
        // The test binary only dials loopback. The desktop binary reads its verified snapshot.
        let public_host = Host::start(
            Path::new("build/orbit-host"),
            directory.path(),
            downloads.path(),
            &data_server,
        )?;
        public_host.revision(revision)?;
        let row = rows(&games)
            .iter()
            .find(|row| row["gameId"] == game_id)
            .context("public provider test game")?;
        let platform = text(&row["platform"]);
        let release = text(&row["id"]);
        public_host.get(&format!("community-title?release={release}"))?;
        let mut failures = Vec::new();
        for (label, route) in [
            (
                "cover",
                format!("art/{game_id}/cover?catalogueOnly=1&request=public-cover"),
            ),
            (
                "thumbnail",
                format!("art/{game_id}/thumbnail?catalogueOnly=1&request=public-thumbnail"),
            ),
            (
                "version",
                format!(
                    "game-version?gameId={game_id}&platform={platform}&releaseId={release}&request=public-version"
                ),
            ),
        ] {
            match public_host.public_provider(&route, label != "version") {
                Ok(result) => println!("{game_id} {label}: {result}"),
                Err(error) => failures.push(format!("{label}: {error:#}")),
            }
        }
        ensure!(failures.is_empty(), "{game_id}: {}", failures.join(", "));
    }
    let fixture = Fixture::new()?;
    archives(&fixture, REVISION, false)?.serve(&fixture);
    let mut file = SAMPLE_PKG.to_vec();
    file.resize(300, 0);
    fixture.download(
        "/base.pkg",
        Reply::new(200, file).header("Content-Type", "application/octet-stream"),
    );
    let directory = tempfile::tempdir()?;
    let host = Host::start(&executable, directory.path(), downloads.path(), &fixture)?;
    host.revision(REVISION)?;
    let games = host.get("catalog")?;
    let id = text(&games[0]["id"]);
    let options = host.get(&format!("community-title?release={id}"))?;
    let choice = &options["releases"][0];
    ensure!(
        choice["directAvailable"] == true && choice.get("url").is_none(),
        "fixture download route is not private"
    );
    let storage = host.get("storage")?;
    let drives = if storage.is_array() {
        &storage
    } else {
        &storage["drives"]
    };
    let drive_id = rows(drives)
        .first()
        .context("fixture storage unavailable")?["id"]
        .clone();
    let job = host.post(
        "downloads",
        json!({"releaseId": choice["id"], "storageId": drive_id, "delivery":"direct"}),
    )?;
    ensure!(job["id"].is_string(), "fixture package was not queued");
    let state = load(directory.path().join("state.json"))?;
    ensure!(
        state["jobs"][0]["release"]["url"] == fixture.url("/base.pkg"),
        "queued release did not pin the private wire link"
    );
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        let jobs = host.get("downloads")?;
        let job = &jobs[0];
        if job["status"] == "complete" {
            break;
        }
        ensure!(
            Instant::now() < deadline && job["status"] != "error" && job["status"] != "cancelled",
            "queued fixture never completed: {job}"
        );
        thread::sleep(Duration::from_millis(25));
    }
    ensure!(
        fixture.paths().iter().any(|path| path == "/base.pkg"),
        "private file route was never used"
    );
    println!("queued an ordinary Protobuf choice through the native downloads API");
    Ok(())
}
