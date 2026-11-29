use anyhow::{Context, Result, ensure};
use reqwest::blocking::Client;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    env, fs,
    io::{Cursor, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

fn package() -> Vec<u8> {
    [b"\x7fFIH".to_vec(), b"test".repeat(1023)].concat()
}
fn pfs() -> Vec<u8> {
    [2u64.to_le_bytes(), 20130315u64.to_le_bytes()].concat()
}
#[derive(Default)]
struct Provider {
    homebrew: PathBuf,
    games: Vec<Value>,
    installs: Vec<Value>,
    stream: Value,
    stream_bytes: Vec<u8>,
    artwork: BTreeMap<String, Vec<u8>>,
    icon: Vec<u8>,
    icon_requests: Vec<String>,
    archive: Vec<u8>,
    ufs: Vec<u8>,
}
struct Reply {
    code: u16,
    data: Vec<u8>,
    headers: Vec<(String, String)>,
}
impl Reply {
    fn body(code: u16, data: impl Into<Vec<u8>>) -> Self {
        Self {
            code,
            data: data.into(),
            headers: Vec::new(),
        }
    }
    fn json(code: u16, value: Value) -> Self {
        Self::body(code, value.to_string()).header("Content-Type", "application/json")
    }
    fn header(mut self, name: &str, v: &str) -> Self {
        self.headers.push((name.into(), v.into()));
        self
    }
}
impl Provider {
    fn get(&mut self, req: &Request) -> Result<Reply> {
        let target = req.url();
        let path = target.split('?').next().unwrap();
        if target.starts_with("/api/v1/games/icon?") {
            self.icon_requests.push(target.into());
            return Ok(Reply::body(200, self.icon.clone()).header("Content-Type", "image/png"));
        }
        if let Some(data) = self.artwork.get(path) {
            return Ok(Reply::body(200, data.clone()));
        }
        let data = match path {
            "/image.zip" => self.archive.clone(),
            "/remote-image" => self.ufs.clone(),
            "/game.pkg" | "/disc.ffpkg" | "/part.bin" | "/replacement.bin" => package(),
            _ if path == format!("/orbit-package/{}.pkg", "f".repeat(64)) => package(),
            _ => return Ok(Reply::body(404, Vec::new())),
        };
        let length = data.len();
        let mut first = 0;
        let mut last = length - 1;
        let mut status = 200;
        if let Some(range) = req.headers().iter().find(|h| h.field.equiv("Range")) {
            let (a, b) = range
                .value
                .as_str()
                .strip_prefix("bytes=")
                .and_then(|s| s.split_once('-'))
                .context("invalid fixture range")?;
            first = a.parse()?;
            if !b.is_empty() {
                last = last.min(b.parse()?);
            }
            status = 206;
        }
        if path == "/part.bin" && (status != 206 || last > first) {
            return Ok(Reply::body(410, Vec::new()));
        }
        if first > last {
            return Ok(Reply::body(416, Vec::new()));
        }
        let mut reply = Reply::body(status, data[first..=last].to_vec())
            .header("Content-Type", "application/octet-stream")
            .header("ETag", "\"file\"");
        if status == 206 {
            reply = reply.header("Content-Range", &format!("bytes {first}-{last}/{length}"));
        }
        if path == "/remote-image" {
            reply = reply.header(
                "Content-Disposition",
                "attachment; filename=\"remote-disc\"",
            );
        }
        Ok(reply)
    }
    fn post(&mut self, path: &str, raw: Vec<u8>) -> Result<Reply> {
        let package = package();
        let body = if path.ends_with("/chunk") {
            Value::Null
        } else {
            serde_json::from_slice(&raw)?
        };
        let mut status = 200;
        let result = match path {
            "/api/v1/version" => {
                json!({"status":0,"api_version":1,"shadowmount_version":"1.7","capabilities":["list_games","rescan","add_manual_source","pkg_install","pkg_browser_stream"]})
            }
            "/api/v1/games" => json!({"status":0,"games":self.games,"count":self.games.len()}),
            "/api/v1/scan" => {
                let image = self.homebrew.join("disc.ffpkg");
                if image.exists() {
                    self.games = vec![
                        json!({"title_id":"PPSA99999","title_name":"Test game","path":image,"runtime_path":"","image_type":"ufs","platform":"ps5","source_type":"image","installed":true,"mounted":false,"source_available":true}),
                    ];
                }
                json!({"status":0})
            }
            "/api/v1/packages/install" => {
                self.installs.push(body["path"].clone());
                status = 202;
                json!({"status":0,"job_id":12})
            }
            "/api/v1/packages/stream" => {
                self.stream = body;
                status = 202;
                json!({"status":0,"job_id":13,"token":"b".repeat(32)})
            }
            "/api/v1/packages/stream/request" => {
                json!({"status":0,"id":if self.stream_bytes==package{0}else{14},"offset":0,"size":package.len()})
            }
            "/api/v1/packages/stream/chunk" => {
                self.stream_bytes = raw;
                json!({"status":0})
            }
            "/api/v1/games/storage/status" => {
                let stream = body["job_id"] == 13;
                let complete = !stream || self.stream_bytes == package;
                let source = if stream {
                    &self.stream["name"]
                } else {
                    self.installs.last().context("missing install")?
                };
                json!({"status":0,"job_id":body["job_id"],"operation":"install","state":if complete{"completed"}else{"installing"},"source_type":if stream{"stream"}else{"pkg"},"total_bytes":package.len(),"processed_bytes":if complete{package.len()}else{0},"source":source})
            }
            _ => {
                status = 404;
                json!({"status":1,"error":"fixture route missing"})
            }
        };
        Ok(Reply::json(status, result))
    }
}
struct Fixture {
    provider: Arc<Mutex<Provider>>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
    port: u16,
}
impl Fixture {
    fn start(homebrew: &Path) -> Result<Self> {
        let server = Server::http("127.0.0.1:0").map_err(|e| anyhow::anyhow!("{e}"))?;
        let port = server
            .server_addr()
            .to_ip()
            .context("missing provider port")?
            .port();
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        zip.start_file(
            "game.ffpfs",
            zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored),
        )?;
        zip.write_all(&pfs())?;
        let archive = zip.finish()?.into_inner();
        let mut ufs = vec![0; 65536 + 1372];
        ufs.extend_from_slice(&0x19540119u32.to_le_bytes());
        ufs.extend_from_slice(b"data");
        let provider = Arc::new(Mutex::new(Provider {
            homebrew: homebrew.into(),
            archive,
            ufs,
            ..Default::default()
        }));
        let state = provider.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let quit = stop.clone();
        let worker = thread::spawn(move || {
            while !quit.load(Ordering::Relaxed) {
                let Ok(Some(mut req)) = server.recv_timeout(Duration::from_millis(60)) else {
                    continue;
                };
                let target = req.url().split('?').next().unwrap().to_owned();
                let result = if req.method() == &Method::Post {
                    let mut raw = Vec::new();
                    if req.as_reader().read_to_end(&mut raw).is_err() {
                        continue;
                    }
                    state.lock().unwrap().post(&target, raw)
                } else {
                    state.lock().unwrap().get(&req)
                };
                let reply = result.unwrap_or_else(|e| Reply::body(500, e.to_string()));
                let mut response = Response::from_data(reply.data)
                    .with_status_code(StatusCode(reply.code))
                    .with_chunked_threshold(usize::MAX);
                for (k, v) in reply.headers {
                    response.add_header(Header::from_bytes(k, v).unwrap());
                }
                let _ = req.respond(response);
            }
        });
        Ok(Self {
            provider,
            stop,
            worker: Some(worker),
            port,
        })
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
#[track_caller]
fn wait<T>(mut f: impl FnMut() -> Result<Option<T>>) -> Result<T> {
    let caller = std::panic::Location::caller();
    let end = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(v) = f()? {
            return Ok(v);
        }
        ensure!(
            Instant::now() < end,
            "timed out waiting for Orbit at {caller}"
        );
        thread::sleep(Duration::from_millis(100));
    }
}
struct Service {
    child: Child,
    client: Client,
    url: String,
    token: String,
}
impl Service {
    fn start(dir: &Path, fixture: &Fixture, port: u16, icons: bool) -> Result<Self> {
        let host = format!("http://127.0.0.1:{}", fixture.port);
        let log = fs::File::options()
            .create(true)
            .append(true)
            .open(dir.join("orbit.log"))?;
        let mut cmd = Command::new(
            env::var_os("ORBIT_TEST_BINARY").unwrap_or_else(|| "build/orbit-test".into()),
        );
        cmd.arg("--port")
            .arg(port.to_string())
            .arg("--storage")
            .arg(dir.join("drive"))
            .arg("--state")
            .arg(dir.join("state"))
            .env("ORBIT_TEST_LIBRARY_PORT", fixture.port.to_string())
            .env("ORBIT_TEST_URL", format!("{host}/game.pkg"))
            .env(
                "ORBIT_TEST_CATALOG_MANIFEST_URL",
                format!("{host}/data/manifest.json"),
            )
            .env(
                "ORBIT_TEST_SIZE",
                if icons { 1 } else { package().len() }.to_string(),
            );
        if icons {
            cmd.env("ORBIT_TEST_ART_ORIGIN", &host);
        }
        let mut service = Self {
            client: Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(15))
                .build()?,
            url: format!("http://127.0.0.1:{port}"),
            token: String::new(),
            child: cmd
                .stdout(log.try_clone()?)
                .stderr(log)
                .spawn()
                .context("starting Orbit host test binary")?,
        };
        service.token = wait(|| {
            ensure!(
                service.child.try_wait()?.is_none(),
                "Orbit exited: {}",
                fs::read_to_string(dir.join("orbit.log")).unwrap_or_default()
            );
            Ok(service
                .call("/session", None)
                .ok()
                .and_then(|v| v["token"].as_str().map(str::to_string)))
        })?;
        Ok(service)
    }
    fn call(&self, path: &str, body: Option<Value>) -> Result<Value> {
        let url = format!("{}/api/v1{path}", self.url);
        let req = if let Some(body) = body {
            self.client.post(url).json(&body)
        } else {
            self.client.get(url)
        };
        Ok(req
            .bearer_auth(&self.token)
            .send()?
            .error_for_status()?
            .json()?)
    }
    fn job(&self, id: &Value, status: &str) -> Result<Option<Value>> {
        let jobs = self.call("/downloads", None)?;
        let job = jobs
            .as_array()
            .context("missing jobs")?
            .iter()
            .find(|j| j["id"] == *id);
        if let Some(job) = job {
            ensure!(
                status != "complete" || job["status"] != "error",
                "download {} failed: {}",
                job["filename"],
                job["error"]
            );
        }
        Ok(job.filter(|j| j["status"] == status).cloned())
    }
    fn record(&self, id: &Value, status: &str) -> Result<Option<Value>> {
        Ok(self.call("/installations", None)?["downloads"]
            .as_array()
            .context("missing installations")?
            .iter()
            .find(|r| {
                r["origin"] == *id
                    && r["packages"]
                        .as_array()
                        .is_some_and(|p| p.iter().any(|v| v["state"] == status))
            })
            .cloned())
    }
    fn registered(&self, id: &Value) -> Result<Option<Value>> {
        Ok(self
            .job(id, "complete")?
            .filter(|v| v["installation"]["shadowMount"] == "registered"))
    }
    fn stop(&mut self) -> Result<()> {
        if self.child.try_wait()?.is_some() {
            return Ok(());
        }
        // Let the service flush its queue before the restart check.
        Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()?;
        wait(|| Ok(self.child.try_wait()?))?;
        Ok(())
    }
}
impl Drop for Service {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}
fn str_at<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value[key]
        .as_str()
        .with_context(|| format!("missing {key}"))
}

pub fn links() -> Result<()> {
    let directory = tempfile::tempdir()?;
    links_in(directory.path()).with_context(|| {
        let log = fs::read_to_string(directory.path().join("orbit.log")).unwrap_or_default();
        format!("link integration failed\n{log}")
    })
}

fn links_in(root: &Path) -> Result<()> {
    use crate::catalog_tests::wire::{WireArchives, integer, string};
    let home = root.join("drive/homebrew");
    fs::create_dir_all(&home)?;
    let provider = Fixture::start(&home)?;
    let port = TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port();
    let origin = format!("http://127.0.0.1:{}", provider.port);
    let mut game = Vec::new();
    string(&mut game, 1, "ufs-fixture");
    string(&mut game, 2, "UFS provider fixture");
    string(&mut game, 9, "PPSA99998");
    let mut key = Vec::new();
    integer(&mut key, 1, 2);
    string(&mut key, 2, "ufs-fixture");
    string(&mut key, 3, "ps5");
    let mut link = Vec::new();
    string(&mut link, 1, format!("{origin}/remote-image"));
    let mut group = Vec::new();
    string(&mut group, 1, key);
    string(&mut group, 2, "ufs-fixture");
    string(&mut group, 3, link);
    let archive = WireArchives::new(1, [&[game], &[group], &[], &[]], 0, 1, 0)?;
    provider
        .provider
        .lock()
        .unwrap()
        .artwork
        .extend(archive.http_files());
    let mut service = Service::start(root, &provider, port, false)?;
    let old = service
        .client
        .post(format!("{}/api/v1/downloads/direct", service.url))
        .bearer_auth(&service.token)
        .json(&json!({"url":format!("{origin}/game.pkg"),"storageId":"desktop"}))
        .send()?;
    ensure!(old.status() == 404);
    let urls =
        ["game.pkg", "disc.ffpkg", "part.bin", "image.zip"].map(|name| format!("{origin}/{name}"));
    service.call("/links", Some(json!({"urls":urls,"storageId":"desktop"})))?;
    let checked = || {
        let b = service.call("/links", None)?;
        Ok((b["state"] == "done").then(|| b["items"].clone()))
    };
    let items = wait(checked)?;
    let jobs: Vec<_> = items
        .as_array()
        .context("invalid link response")?
        .iter()
        .map(|i| i["jobId"].clone())
        .collect();
    ensure!(jobs.len() == 4 && jobs.iter().all(|id| !id.is_null() && id != ""));
    ensure!(wait(|| service.job(&jobs[0], "complete"))?["sourceId"] == "link");
    let pkg = wait(|| service.record(&jobs[0], "ready"))?;
    ensure!(pkg["available"] == true);
    service.call(
        "/installations",
        Some(
            json!({"action":"install","downloadId":pkg["id"],"packageId":pkg["packages"][0]["id"]}),
        ),
    )?;
    wait(|| service.record(&jobs[0], "installed"))?;
    ensure!(provider.provider.lock().unwrap().installs == vec![json!(home.join("game.pkg"))]);
    let space = service.call(
        "/space",
        Some(json!({"action":"list","storageId":"desktop"})),
    )?;
    ensure!(
        space["storageId"] == "desktop"
            && space["leftovers"]
                .as_array()
                .is_some_and(|a| a.iter().any(|i| i["kind"] == "package"))
    );
    ensure!(
        wait(|| service.registered(&jobs[1])).context("checking ShadowMount registration")?["format"]
            == "FFPKG"
    );
    ensure!(
        wait(|| service.job(&jobs[3], "complete")).context("checking extracted archive")?["detectedFormat"]
            == "FFPFS"
            && fs::read(home.join("game.ffpfs"))? == pfs()
    );
    wait(|| service.job(&jobs[2], "error"))?;
    service.call(
        &format!(
            "/downloads/{}/replace-link",
            jobs[2].as_str().context("missing job ID")?
        ),
        Some(json!({"url":format!("{origin}/replacement.bin")})),
    )?;
    wait(checked)?;
    let job = wait(|| service.job(&jobs[2], "complete"))?;
    ensure!(
        fs::read(home.join(job["output"].as_str().unwrap_or(str_at(&job, "filename")?)))?
            == package()
    );
    let release = wait(|| {
        Ok(service
            .call("/catalog", None)?
            .as_array()
            .context("invalid catalogue")?
            .iter()
            .find(|r| r["title"] == "UFS provider fixture")
            .cloned())
    })?;
    let details = service.call(
        &format!("/community-title?release={}", str_at(&release, "id")?),
        None,
    )?;
    let choices = details["releases"]
        .as_array()
        .context("no release choices")?;
    ensure!(choices.len() == 1);
    let remote = service.call(
        "/downloads",
        Some(json!({"releaseId":choices[0]["id"],"storageId":"desktop","delivery":"direct"})),
    )?;
    ensure!(
        wait(|| service.job(&remote["id"], "complete"))?["format"] == "FFPKG"
            && fs::read(home.join("remote-disc.ffpkg"))? == provider.provider.lock().unwrap().ufs
    );
    let stream = json!("e".repeat(32));
    service.call("/installations/stream",Some(json!({"streamId":stream,"token":"f".repeat(64),"filename":"stream.fpkg","port":provider.port,"sizeBytes":package().len()})))?;
    wait(|| service.record(&stream, "installed"))?;
    {
        let state = provider.provider.lock().unwrap();
        ensure!(state.stream_bytes == package() && state.stream["name"] == "stream.pkg");
    }
    service.stop()?;
    let path = root.join("state/state.json");
    let mut queue: Value = serde_json::from_slice(&fs::read(&path)?)?;
    queue["jobs"]
        .as_array_mut()
        .context("missing saved jobs")?
        .iter_mut()
        .find(|j| j["id"] == jobs[1])
        .context("missing saved disc")?["release"]["format"] = "File".into();
    fs::write(path, serde_json::to_vec(&queue)?)?;
    let service = Service::start(root, &provider, port, false)?;
    ensure!(wait(|| service.registered(&jobs[1]))?["format"] == "FFPKG");
    ensure!(
        service
            .job(&jobs[3], "complete")?
            .context("missing archive job")?["detectedFormat"]
            == "FFPFS"
    );
    ensure!(
        service
            .job(&remote["id"], "complete")?
            .context("missing remote job")?["filename"]
            == "remote-disc.ffpkg"
    );
    wait(|| service.job(&jobs[2], "complete"))?;
    ensure!(service.record(&jobs[0], "installed")?.is_some());
    println!("Link queue, install, stream and restart passed");
    Ok(())
}
pub fn icons() -> Result<()> {
    use crate::catalog_tests::wire::{WireArchives, string};
    use base64::{Engine, engine::general_purpose::STANDARD};
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    fs::create_dir(dir.join("drive"))?;
    let fixture = Fixture::start(&dir.join("drive/homebrew"))?;
    let icon=STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGMQUDAAAACkAGE0Zn1yAAAAAElFTkSuQmCC")?;
    let games = [
        ("working-cover", "PPSA01111", "/art/working.png"),
        ("missing-cover", "PPSA02222", "/art/missing.png"),
        ("broken-cover", "PPSA03333", "/art/broken.png"),
    ];
    let game_rows = games.map(|(id, title_id, path)| {
        let mut wire = Vec::new();
        string(&mut wire, 1, id);
        string(&mut wire, 2, id);
        string(&mut wire, 9, title_id);
        string(&mut wire, 10, format!("https://assets.example.com{path}"));
        string(&mut wire, 11, format!("https://assets.example.com{path}"));
        wire
    });
    let archive = WireArchives::new(1, [&game_rows, &[], &[], &[]], 0, 0, 0)?;
    {
        let mut state = fixture.provider.lock().unwrap();
        state.icon = icon.clone();
        state.artwork.extend(archive.http_files());
        for (name, id, _) in games {
            state.games.push(json!({"title_id":id,"title_name":name,"path":format!("/data/game-{id}"),"runtime_path":"","image_type":"","platform":"ps5","source_type":"folder","installed":true,"mounted":false,"source_available":true,"icon_url":format!("/api/v1/games/icon?title_id={id}&v=1-abc")}));
        }
        for (id, url) in [
            ("TEST00001", ""),
            ("TEST00002", "/api/v1/games/icon?title_id=TEST00001"),
        ] {
            let mut game = state.games[0].clone();
            game["title_id"] = id.into();
            game["icon_url"] = url.into();
            state.games.push(game);
        }
    }
    let port = TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port();
    let service = Service::start(dir, &fixture, port, true)?;
    let get = |path: &str| {
        service
            .client
            .get(format!("{}{path}", service.url))
            .bearer_auth(&service.token)
            .send()
    };
    let catalogue = wait(|| {
        let catalog = service.call("/catalog", None)?;
        let ready = catalog.as_array().is_some_and(|rows| {
            games
                .iter()
                .all(|(id, _, _)| rows.iter().any(|row| row["gameId"] == *id))
        });
        Ok(ready.then_some(catalog))
    })?;
    ensure!(
        catalogue
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row.get("cover").is_none())
    );
    let library = wait(|| {
        let reply = service.call("/library", Some(json!({})))?;
        let rows = reply["games"].as_array().context("missing library games")?;
        Ok((rows.len() == 5).then(|| {
            rows.iter()
                .map(|g| (g["titleId"].as_str().unwrap_or("").to_string(), g.clone()))
                .collect::<BTreeMap<_, _>>()
        }))
    })?;
    for (_, id, _) in games {
        let pattern = regex::Regex::new(&format!(
            r"^/api/v1/art/{}/icon\?v=[0-9a-f]{{16}}$",
            regex::escape(id)
        ))?;
        ensure!(pattern.is_match(str_at(
            library.get(id).context("missing inventory item")?,
            "icon"
        )?));
    }
    for id in ["TEST00001", "TEST00002"] {
        let game = library.get(id).context("missing test game")?;
        ensure!(game.get("icon").is_none() && game["cover"] == "/orbit.svg");
    }
    let load_art = |path: &str| -> Result<Vec<u8>> {
        wait(|| {
            let response = get(path)?.error_for_status()?;
            ensure!(response.headers()["Cache-Control"] == "no-store");
            if response.status() != reqwest::StatusCode::OK {
                return Ok(None);
            }
            ensure!(response.headers()["Content-Type"] == "image/png");
            let body = response.bytes()?;
            Ok((!body.is_empty()).then(|| body.to_vec()))
        })
    };
    let cover = |id| load_art(&format!("/api/v1/art/{id}/cover"));
    let png = b"\x89PNG\r\n\x1a\ncatalogue fixture";
    let updated = b"\x89PNG\r\n\x1a\nupdated fixture";
    let [(working, _, path), (missing, missing_id, _), (broken, _, _)] = games;
    fixture
        .provider
        .lock()
        .unwrap()
        .artwork
        .insert(path.into(), png.to_vec());
    ensure!(cover(working)? == png);
    fixture
        .provider
        .lock()
        .unwrap()
        .artwork
        .insert(path.into(), updated.to_vec());
    ensure!(cover(working)? == updated);
    ensure!(load_art(&format!("/api/v1/art/{working}/thumbnail?catalogueOnly=1"))? == updated);
    ensure!(fixture.provider.lock().unwrap().icon_requests.is_empty());
    ensure!(cover(missing)? == icon);
    ensure!(load_art(str_at(&library[missing_id], "icon")?)? == icon);
    {
        let mut state = fixture.provider.lock().unwrap();
        let expected = format!("/api/v1/games/icon?title_id={missing_id}&size=cover");
        ensure!(state.icon_requests == [expected.clone(), expected]);
        state.icon = b"unusable image".to_vec();
    }
    ensure!(cover(broken)? == fs::read("launcher/sce_sys/icon0.png")?);
    ensure!(get("/api/v1/art/FAKE99999/icon")?.status() == 404);
    println!("Live catalogue, ShadowMount icon and bundled artwork fallback passed");
    Ok(())
}
