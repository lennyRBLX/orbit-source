mod announcements;
mod files;
mod receive;
mod support;

pub use announcements::announcements;
pub use support::support;

use anyhow::{Context, Result, ensure};
use reqwest::blocking::Client;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    env, fs,
    io::{Cursor, Write},
    net::{SocketAddr, TcpListener},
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
const PARALLEL_BYTES: usize = 32 * 1024 * 1024 + 128;

fn parallel_byte(offset: usize) -> u8 {
    b"\x7fFIH"
        .get(offset)
        .copied()
        .unwrap_or_else(|| ((offset / 7919) ^ offset) as u8)
}

fn pfs() -> Vec<u8> {
    [2u64.to_le_bytes(), 20130315u64.to_le_bytes()].concat()
}

struct ObservedRequest {
    path: String,
    peer: SocketAddr,
    authorization: Option<String>,
    cookie: bool,
}

#[derive(Default)]
struct Provider {
    homebrew: PathBuf,
    announcement_reply: Option<(u16, Vec<u8>)>,
    announcement_requests: usize,
    funding_reply: Option<(u16, Vec<u8>)>,
    funding_requests: usize,
    games: Vec<Value>,
    installs: Vec<Value>,
    stream: Value,
    stream_bytes: Vec<u8>,
    artwork: BTreeMap<String, Vec<u8>>,
    icon: Vec<u8>,
    icon_requests: Vec<String>,
    requests: Vec<ObservedRequest>,
    archive: Vec<u8>,
    protected_archive: Vec<u8>,
    ufs: Vec<u8>,
    parallel_ranges: Vec<(usize, usize)>,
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
        if path == "/announcements.json" {
            self.announcement_requests += 1;
            return Ok(match self.announcement_reply.as_ref() {
                Some((code, body)) => Reply::body(*code, body.clone()),
                None => Reply::body(404, Vec::new()),
            });
        }
        if path == "/funding.yml" {
            self.funding_requests += 1;
            return Ok(match self.funding_reply.as_ref() {
                Some((code, body)) => Reply::body(*code, body.clone()),
                None => Reply::body(404, Vec::new()),
            });
        }
        if path.starts_with("/art/") || path == "/api/v1/games/icon" {
            self.requests.push(ObservedRequest {
                path: path.into(),
                peer: *req.remote_addr().context("missing fixture peer")?,
                authorization: req
                    .headers()
                    .iter()
                    .find(|h| h.field.equiv("Authorization"))
                    .map(|h| h.value.as_str().into()),
                cookie: req.headers().iter().any(|h| h.field.equiv("Cookie")),
            });
        }
        if target.starts_with("/api/v1/games/icon?") {
            self.icon_requests.push(target.into());
            return Ok(Reply::body(200, self.icon.clone()).header("Content-Type", "image/png"));
        }
        if let Some(data) = self.artwork.get(path) {
            return Ok(Reply::body(200, data.clone()));
        }
        if path == "/art/broken-thumbnail.png" || path == "/art/missing.png" {
            return Ok(
                Reply::body(404, Vec::new()).header("Set-Cookie", "fixture-art=ignored; Path=/")
            );
        }
        let data = match path {
            "/parallel.pkg" => None,
            "/image.zip" => Some(self.archive.clone()),
            "/protected.zip" => Some(self.protected_archive.clone()),
            "/remote-image" => Some(self.ufs.clone()),
            "/game.pkg" | "/disc.ffpkg" | "/part.bin" | "/replacement.bin"
            | "/pspkg-provider/vikingfile.com/d/TESTTOKEN/provider.pkg" => Some(package()),
            _ if path == format!("/orbit-package/{}.pkg", "f".repeat(64)) => Some(package()),
            _ => return Ok(Reply::body(404, Vec::new())),
        };
        let length = data.as_ref().map_or(PARALLEL_BYTES, Vec::len);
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
        let bytes = if let Some(data) = data {
            data[first..=last].to_vec()
        } else {
            if status == 206 && first < last {
                self.parallel_ranges.push((first, last));
            }
            (first..=last).map(parallel_byte).collect()
        };
        let mut reply = Reply::body(status, bytes)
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
        let image_zip = |filename: &str, password: Option<&str>| -> Result<Vec<u8>> {
            let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
            let mut options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            if let Some(password) = password {
                options = options.with_aes_encryption(zip::AesMode::Aes256, password);
            }
            zip.start_file(filename, options)?;
            zip.write_all(&pfs())?;
            Ok(zip.finish()?.into_inner())
        };
        let archive = image_zip("game.ffpfs", None)?;
        let password = orbit_archive::CATALOG_PASSWORDS[0].to_str()?;
        let protected_archive = image_zip("protected.ffpfs", Some(password))?;
        let mut ufs = vec![0; 65536 + 1372];
        ufs.extend_from_slice(&0x19540119u32.to_le_bytes());
        ufs.extend_from_slice(b"data");
        let provider = Arc::new(Mutex::new(Provider {
            homebrew: homebrew.into(),
            archive,
            protected_archive,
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
        Self::start_with(dir, fixture, port, icons, &[])
    }
    fn start_with(
        dir: &Path,
        fixture: &Fixture,
        port: u16,
        icons: bool,
        environment: &[(&str, &str)],
    ) -> Result<Self> {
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
                "ORBIT_TEST_ANNOUNCEMENTS_URL",
                format!("{host}/announcements.json"),
            )
            .env("ORBIT_TEST_SUPPORT_URL", format!("{host}/funding.yml"))
            .env(
                "ORBIT_TEST_CATALOG_MANIFEST_URL",
                format!("{host}/data/manifest.json"),
            )
            .env(
                "ORBIT_TEST_SIZE",
                if icons { 1 } else { package().len() }.to_string(),
            );
        cmd.envs(environment.iter().copied());
        if icons {
            cmd.env("ORBIT_TEST_ART_ORIGIN", &host)
                .env("ORBIT_TEST_HTTP_DROP_LISTENER", "1");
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

fn check_http_request_boundary(service: &Service) -> Result<()> {
    let url = format!("{}/api/v1/receive/chunk", service.url);
    let request = || {
        service
            .client
            .post(&url)
            .header("Content-Type", "application/octet-stream")
            .body(vec![0; 4097])
    };

    let anonymous = request().send()?;
    ensure!(
        anonymous.status() == 413,
        "unauthenticated upload exceeded its body limit"
    );
    let authenticated = request()
        .bearer_auth(&service.token)
        .header("X-Orbit-Transfer", "0".repeat(32))
        .header("X-Orbit-Offset", "0")
        .header("X-Orbit-SHA256", "0".repeat(64))
        .send()?;
    ensure!(
        authenticated.status() == 409
            && authenticated.json::<Value>()?["error"] == "This is not your active transfer.",
        "authorized binary upload did not reach receiver validation"
    );

    let receive = format!("{}/api/v1/receive", service.url);
    let old_proof = service
        .client
        .get(&receive)
        .header("X-Orbit-Previous-Pairing", "0".repeat(64))
        .send()?;
    ensure!(
        old_proof.status() == 401,
        "a former pairing secret authorized a request"
    );
    let bad_proof = service
        .client
        .get(&receive)
        .bearer_auth(&service.token)
        .header("X-Orbit-Previous-Pairing", "bad")
        .send()?;
    ensure!(
        bad_proof.status() == 400,
        "the receiver accepted an invalid pairing proof"
    );

    let cross_origin = request()
        .bearer_auth(&service.token)
        .header("Origin", "https://example.com")
        .send()?;
    ensure!(
        cross_origin.status() == 403,
        "cross-origin upload reached the receiver"
    );

    let sources: Value = service
        .client
        .get(format!("{}/api/v1/sources", service.url))
        .send()?
        .error_for_status()?
        .json()?;
    ensure!(sources["acknowledged"] == true && sources["noticeVersion"] == 1);
    ensure!(
        sources["enabled"] == json!(["vikingfile", "archive", "akirabox", "datanodes", "remote"])
    );
    ensure!(
        sources["options"]
            .as_array()
            .context("missing source options")?
            .iter()
            .all(|source| source["downloadReady"] == true)
    );

    let unknown = format!("{}/api/v1/unknown-fixture", service.url);
    ensure!(service.client.get(&unknown).send()?.status() == 401);
    ensure!(
        service
            .client
            .get(&unknown)
            .bearer_auth(&service.token)
            .send()?
            .status()
            == 404
    );
    let malformed = service.client.post(&unknown).json(&json!([])).send()?;
    ensure!(
        malformed.status() == 400
            && malformed.json::<Value>()?["error"] == "Expected a JSON object."
    );
    let invalid_action = service
        .client
        .post(format!("{}/api/v1/library/actions", service.url))
        .bearer_auth(&service.token)
        .json(&json!({"action": "preview-version"}))
        .send()?;
    ensure!(
        invalid_action.status() == 400
            && invalid_action.json::<Value>()?["error"]
                == "Expected a supported action and its current Library identifiers."
    );
    Ok(())
}

fn check_http_pairing(service: &Service) -> Result<()> {
    let session = service.call("/session", None)?;
    let code = str_at(&session, "pairCode")?;
    let paired = service.call("/pair", Some(json!({"code": code})))?;
    let new_token = str_at(&paired, "token")?;
    ensure!(new_token.len() == 64 && new_token != service.token);
    let system: Value = service
        .client
        .get(format!("{}/api/v1/system", service.url))
        .bearer_auth(new_token)
        .send()?
        .error_for_status()?
        .json()?;
    ensure!(system["paired"] == true);

    let wrong = if code == "000000" { "000001" } else { "000000" };
    let pair = || service.client.post(format!("{}/api/v1/pair", service.url));
    for _ in 0..5 {
        ensure!(pair().json(&json!({"code": wrong})).send()?.status() == 403);
    }
    ensure!(pair().json(&json!({"code": code})).send()?.status() == 429);
    Ok(())
}

fn check_http_file_serving(service: &Service, homebrew: &Path) -> Result<()> {
    let name = "Résumé 100%.txt";
    let path = homebrew.join(name);
    fs::write(&path, b"0123456789")?;
    let ticket = service.call(
        "/files/link",
        Some(json!({"storageId":"desktop","path":format!("homebrew/{name}")})),
    )?;
    let url = format!("{}{}", service.url, str_at(&ticket, "url")?);
    let request = || service.client.get(&url);
    let complete = request().send()?.error_for_status()?;
    ensure!(complete.headers()["cache-control"] == "no-store");
    ensure!(
        complete.headers()["content-disposition"]
            .to_str()?
            .contains("filename*=UTF-8''R%C3%A9sum%C3%A9%20100%25.txt")
    );
    ensure!(complete.bytes()?.as_ref() == b"0123456789");
    for (requested, content_range, bytes) in [
        ("bytes=2-5", "bytes 2-5/10", b"2345".as_slice()),
        ("bytes=-3", "bytes 7-9/10", b"789".as_slice()),
    ] {
        let partial = request().header("Range", requested).send()?;
        ensure!(partial.status() == 206 && partial.headers()["content-range"] == content_range);
        ensure!(partial.bytes()?.as_ref() == bytes);
    }
    let out_of_bounds = request().header("Range", "bytes=10-").send()?;
    ensure!(
        out_of_bounds.status() == 416 && out_of_bounds.headers()["content-range"] == "bytes */10"
    );
    fs::write(path, b"file was changed")?;
    ensure!(request().send()?.status() == 409);

    check_http_gzip(service, &service.url)
}

fn check_http_gzip(service: &Service, url: &str) -> Result<()> {
    use std::io::Read;
    let plain = service
        .client
        .get(url)
        .header("Accept-Encoding", "identity")
        .send()?
        .error_for_status()?;
    ensure!(plain.headers()["cache-control"] == "no-store");
    let plain = plain.bytes()?;
    let compressed = service
        .client
        .get(url)
        .header("Accept-Encoding", "gzip")
        .send()?
        .error_for_status()?;
    ensure!(compressed.headers()["content-encoding"] == "gzip");
    ensure!(compressed.headers()["vary"] == "Accept-Encoding");
    let compressed = compressed.bytes()?;
    let mut decoded = Vec::new();
    flate2::read::GzDecoder::new(compressed.as_ref()).read_to_end(&mut decoded)?;
    ensure!(decoded.as_slice() == plain.as_ref());
    Ok(())
}

fn check_settings(service: &Service, root: &Path) -> Result<()> {
    let downloads = "/settings/downloads";
    let original = service.call(downloads, None)?;
    let patch = json!({"concurrentDownloads": 2, "downloadRetries": 4});
    let post = |route: &str, body: &Value| {
        service
            .client
            .post(format!("{}/api/v1{route}", service.url))
            .bearer_auth(&service.token)
            .json(body)
            .send()
    };

    let blocked = root.join("state/state.tmp");
    fs::create_dir(&blocked)?;
    let failure = post(downloads, &patch);
    fs::remove_dir(blocked)?;
    ensure!(failure?.status() == 503);
    ensure!(service.call(downloads, None)? == original);
    ensure!(post(downloads, &json!({"downloadConnections": 1.5}))?.status() == 400);
    ensure!(post(downloads, &json!({"downloadRetryDelay": 0}))?.status() == 400);
    let changed = service.call(downloads, Some(patch))?;
    ensure!(changed["concurrentDownloads"] == 2 && changed["downloadRetries"] == 4);
    let system = service.call("/system", None)?;
    ensure!(system["concurrentDownloads"] == 2 && system["downloadRetries"] == 4);
    ensure!(service.call(downloads, Some(original.clone()))? == original);

    let notifications = "/settings/notifications";
    let original = service.call(notifications, None)?;
    ensure!(post(notifications, &json!({"events": {"unknownEvent": true}}))?.status() == 400);
    let enabled = original["console"]
        .as_bool()
        .context("missing notification setting")?;
    let changed = service.call(
        notifications,
        Some(json!({"downloadNotifications": !enabled})),
    )?;
    ensure!(changed["console"] == !enabled);
    ensure!(service.call("/system", None)?["notificationEvents"] == original["events"]);
    service.call(notifications, Some(json!({"console": enabled})))?;

    for (route, key) in [
        ("/settings/installation", "deletePackages"),
        ("/settings/extraction", "deleteArchives"),
    ] {
        let original = service.call(route, None)?;
        let enabled = original[key].as_bool().context("missing boolean setting")?;
        ensure!(post(route, &json!({key: 1}))?.status() == 400);
        ensure!(service.call(route, Some(json!({key: !enabled})))?[key] == !enabled);
        ensure!(service.call(route, Some(original.clone()))? == original);
    }
    Ok(())
}

fn check_favorites(service: &Service, root: &Path) -> Result<()> {
    let favorite = |value: bool| json!({"gameId": "ufs-fixture", "favorite": value});
    ensure!(service.call("/favorites", Some(favorite(true)))? == json!(["ufs-fixture"]));

    let blocked = root.join("state/state.tmp");
    fs::create_dir(&blocked)?;
    let removal = service
        .client
        .post(format!("{}/api/v1/favorites", service.url))
        .bearer_auth(&service.token)
        .json(&favorite(false))
        .send();
    fs::remove_dir(blocked)?;
    ensure!(removal?.status() == 503);
    ensure!(service.call("/favorites", None)? == json!(["ufs-fixture"]));
    Ok(())
}

fn check_queue_admission(service: &Service, home: &Path, origin: &str) -> Result<()> {
    let initial = service.call("/downloads", None)?;
    let partial = home.join("game.pkg.part");
    fs::write(&partial, b"existing partial")?;
    service.call(
        "/links",
        Some(json!({"urls":[format!("{origin}/game.pkg")], "storageId":"desktop"})),
    )?;
    let items = wait(|| {
        let batch = service.call("/links", None)?;
        Ok((batch["state"] == "done").then(|| batch["items"].clone()))
    })?;
    ensure!(
        items[0]["state"] == "failed"
            && items[0]["message"]
                == "A destination or partial file already exists. Orbit will not overwrite it.",
        "{items}"
    );
    ensure!(fs::read(&partial)? == b"existing partial");
    ensure!(service.call("/downloads", None)? == initial);
    fs::remove_file(partial)?;
    Ok(())
}

fn check_queue_actions(
    service: &Service,
    first: &Value,
    second: &Value,
    queue_path: &Path,
) -> Result<()> {
    let action = |id: &Value, command: &str| {
        service.call(
            &format!("/downloads/{}/{command}", id.as_str().unwrap()),
            Some(json!({})),
        )
    };
    let order = |document: &Value| -> Result<Vec<Value>> {
        Ok(document
            .as_array()
            .context("downloads are not an array")?
            .iter()
            .filter(|job| job["id"] == *first || job["id"] == *second)
            .map(|job| job["id"].clone())
            .collect())
    };
    ensure!(order(&service.call("/downloads", None)?)? == [first.clone(), second.clone()]);
    ensure!(order(&action(second, "move-up")?)? == [second.clone(), first.clone()]);
    let saved: Value = serde_json::from_slice(&fs::read(queue_path)?)?;
    let saved_order = |id: &Value| {
        saved["jobs"]
            .as_array()?
            .iter()
            .find(|job| job["id"] == *id)?["order"]
            .as_u64()
    };
    ensure!(
        saved_order(second).context("missing reordered job")?
            < saved_order(first).context("missing displaced job")?
    );
    action(second, "cancel")?;
    ensure!(service.job(second, "cancelled")?.is_some());
    let preview = service.call(
        "/history",
        Some(json!({"action": "preview", "ids": [second]})),
    )?;
    ensure!(preview["downloads"][0]["id"] == *second);
    let remounted: Value = serde_json::from_slice(&fs::read(queue_path)?)?;
    let item = remounted["jobs"]
        .as_array()
        .context("missing remounted queue")?
        .iter()
        .find(|job| job["id"] == *second)
        .context("missing remounted job")?;
    ensure!(
        item["inode"].as_str().is_some_and(|inode| inode != "0"),
        "the matching drive marker did not restore the pinned inode"
    );
    action(second, "forget")?;
    ensure!(order(&service.call("/downloads", None)?)? == [first.clone()]);
    Ok(())
}

fn check_parallel_download(service: &Service, fixture: &Fixture, home: &Path) -> Result<()> {
    let path = format!("http://127.0.0.1:{}/parallel.pkg", fixture.port);
    service.call(
        "/links",
        Some(json!({"urls": [path], "storageId": "desktop"})),
    )?;
    let id = wait(|| {
        let result = service.call("/links", None)?;
        if result["state"] != "done" {
            return Ok(None);
        }
        let id = result["items"][0]["jobId"].clone();
        ensure!(id.is_string(), "parallel download was not queued: {result}");
        Ok(Some(id))
    })?;
    wait(|| service.job(&id, "complete"))?;
    let ranges = &fixture.provider.lock().unwrap().parallel_ranges;
    ensure!(
        ranges.len() > 1,
        "expected multiple range requests, saw {ranges:?}"
    );
    let data = fs::read(home.join("parallel.pkg"))?;
    ensure!(data.len() == PARALLEL_BYTES);
    ensure!(
        data.into_iter()
            .enumerate()
            .all(|(offset, actual)| actual == parallel_byte(offset)),
        "parallel response bytes were written out of order"
    );
    Ok(())
}

fn check_download_history(
    service: &Service,
    home: &Path,
    keep: &Value,
    delete: &Value,
) -> Result<()> {
    let post = |body: Value| {
        service
            .client
            .post(format!("{}/api/v1/history", service.url))
            .bearer_auth(&service.token)
            .json(&body)
            .send()
    };
    let absent = |id: &Value| {
        let rows = service.call("/downloads", None)?;
        Ok(rows
            .as_array()
            .context("missing history rows")?
            .iter()
            .all(|job| job["id"] != *id)
            .then_some(()))
    };

    ensure!(service.call("/history", None)?["preference"] == "ask");
    let duplicate = post(json!({"action":"preview", "ids":[delete, delete]}))?;
    ensure!(duplicate.status() == 400);
    let unknown = post(json!({"action":"preview", "ids":["missing-fixture"]}))?;
    ensure!(unknown.status() == 409);

    let kept = wait(|| service.job(keep, "complete"))?;
    let kept_path = home.join(
        kept["output"]
            .as_str()
            .unwrap_or(str_at(&kept, "filename")?),
    );
    ensure!(kept_path.is_file());
    let reply = post(json!({"action":"remove", "choice":"keep", "remember":true, "ids":[keep]}))?;
    ensure!(reply.status() == 200 && reply.json::<Value>()?["preference"] == "keep");
    ensure!(absent(keep)?.is_some() && kept_path.is_file());

    let preview = post(json!({"action":"preview", "ids":[delete]}))?.error_for_status()?;
    let row = preview.json::<Value>()?["downloads"][0].clone();
    ensure!(row["id"] == *delete && row["deleteAllowed"] == true);
    let path = PathBuf::from(str_at(&row["files"][0], "path")?);
    ensure!(path.is_file() && path.parent() == Some(home));
    let reply = post(json!({"action":"remove", "choice":"delete", "ids":[delete]}))?;
    ensure!(reply.status() == 202 && reply.json::<Value>()?["preference"] == "keep");
    wait(|| absent(delete))?;
    ensure!(!path.exists());
    Ok(())
}

fn check_storage(service: &Service, home: &Path, state_dir: &Path) -> Result<()> {
    let storage = service.call("/storage", None)?;
    let [drive] = storage
        .as_array()
        .context("missing storage entries")?
        .as_slice()
    else {
        anyhow::bail!("expected one desktop drive");
    };
    ensure!(drive["id"] == "desktop" && Path::new(str_at(drive, "path")?) == home);
    let value = |key: &str| {
        drive[key]
            .as_f64()
            .with_context(|| format!("missing {key}"))
    };
    ensure!(value("projectedFreeBytes")? == value("freeBytes")? - value("pendingBytes")?);

    let prefer = |id: &str| {
        service
            .client
            .post(format!("{}/api/v1/storage/preferred", service.url))
            .bearer_auth(&service.token)
            .json(&json!({"storageId": id}))
            .send()
    };
    ensure!(prefer("missing-drive")?.status() == 409);
    ensure!(
        prefer("desktop")?.error_for_status()?.json::<Value>()?["preferredStorage"] == "desktop"
    );
    let blocked = state_dir.join("state.tmp");
    fs::create_dir(&blocked)?;
    let skipped = prefer("");
    fs::remove_dir(blocked)?;
    ensure!(skipped?.status() == 503);
    ensure!(service.call("/system", None)?["preferredStorage"] == "desktop");
    Ok(())
}

fn check_diagnostics(service: &Service, root: &Path) -> Result<()> {
    let snapshot = service.call("/diagnostics", None)?;
    let events = snapshot["events"]
        .as_array()
        .context("missing diagnostic events")?;
    let limit = snapshot["eventLimit"]
        .as_u64()
        .context("missing diagnostic event limit")?;
    ensure!(!events.is_empty() && events.len() as u64 <= limit);
    ensure!(snapshot["platform"] == "desktop");

    let folder = root.join("drive/orbit-diagnostics");
    let elsewhere = root.join("diagnostics-redirect");
    fs::create_dir(&elsewhere)?;
    std::os::unix::fs::symlink(&elsewhere, &folder)?;
    let request = json!({"storageId":"desktop", "client":{
        "app":"Fixture", "version":"1.2.3", "language":"en-US",
        "interface":"https://example.invalid/private-token", "token":"do-not-export"
    }});
    let rejected = service
        .client
        .post(format!("{}/api/v1/diagnostics/export", service.url))
        .bearer_auth(&service.token)
        .json(&request)
        .send()?;
    ensure!(rejected.status() == 503 && fs::read_dir(&elsewhere)?.next().is_none());
    fs::remove_file(&folder)?;

    let first = service.call("/diagnostics/export", Some(request.clone()))?;
    let second = service.call("/diagnostics/export", Some(request))?;
    ensure!(first["storageId"] == "desktop" && first["path"] != second["path"]);
    let file = Path::new(str_at(&first, "path")?);
    ensure!(file.parent() == Some(folder.as_path()));
    let bytes = fs::read_to_string(file)?;
    ensure!(!bytes.contains("private-token") && !bytes.contains("do-not-export"));
    let report: Value = serde_json::from_str(&bytes)?;
    ensure!(report["report"] == "orbit-diagnostics");
    ensure!(report["client"] == json!({"app":"Fixture","version":"1.2.3","language":"en-US"}));
    ensure!(report["previousStart"]["phase"].is_string());
    ensure!(report["service"]["events"].is_array());
    Ok(())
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
    receive::resume_bundle(&provider).context("checking durable receiver folder restart")?;
    let port = TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port();
    let origin = format!("http://127.0.0.1:{}", provider.port);
    let fixture_release = |id: &str, title: &str, title_id: &str, path: &str| {
        let mut game = Vec::new();
        string(&mut game, 1, id);
        string(&mut game, 2, title);
        string(&mut game, 9, title_id);
        let mut key = Vec::new();
        integer(&mut key, 1, 2);
        string(&mut key, 2, id);
        string(&mut key, 3, "ps5");
        let mut link = Vec::new();
        string(&mut link, 1, format!("{origin}{path}"));
        let mut group = Vec::new();
        string(&mut group, 1, key);
        string(&mut group, 2, id);
        string(&mut group, 3, link);
        (game, group)
    };
    let (ufs_game, ufs_group) = fixture_release(
        "ufs-fixture",
        "UFS provider fixture",
        "PPSA99998",
        "/remote-image",
    );
    let archive = WireArchives::new(1, [&[ufs_game], &[ufs_group], &[], &[]], 0, 1, 0)?;
    provider
        .provider
        .lock()
        .unwrap()
        .artwork
        .extend(archive.http_files());
    let captured = format!("{origin}/pspkg-provider/vikingfile.com/d/TESTTOKEN/provider.pkg");
    let mut service = Service::start_with(
        root,
        &provider,
        port,
        false,
        &[("ORBIT_TEST_CAPTURE_URL", &captured)],
    )?;
    check_http_request_boundary(&service)?;
    check_http_pairing(&service)?;
    check_http_file_serving(&service, &home)?;
    files::check(&service, &home).context("checking Files tree and publish operations")?;
    check_settings(&service, root).context("checking settings validation and rollback")?;
    check_queue_admission(&service, &home, &origin)
        .context("checking queue destination admission")?;
    let old = service
        .client
        .post(format!("{}/api/v1/downloads/direct", service.url))
        .bearer_auth(&service.token)
        .json(&json!({"url":format!("{origin}/game.pkg"),"storageId":"desktop"}))
        .send()?;
    ensure!(old.status() == 404);
    let urls = [
        "game.pkg",
        "disc.ffpkg",
        "part.bin",
        "image.zip",
        "protected.zip",
    ]
    .map(|name| format!("{origin}/{name}"));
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
    ensure!(jobs.len() == 5 && jobs.iter().all(|id| !id.is_null() && id != ""));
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
    ensure!(
        wait(|| service.job(&jobs[4], "complete")).context("checking password-protected ZIP")?["detectedFormat"]
            == "FFPFS"
            && fs::read(home.join("protected.ffpfs"))? == pfs()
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
    check_http_gzip(&service, &format!("{}/api/v1/catalog", service.url))?;
    let release_id = str_at(&release, "id")?;
    let page = service.call(&format!("/catalog/metadata?ids={release_id}"), None)?;
    ensure!(page["games"][0]["gameId"] == "ufs-fixture");
    let ids = [release_id; 33].join(",");
    for route in ["catalog/metadata", "community-metadata", "community-titles"] {
        let rejected = service
            .client
            .get(format!("{}/api/v1/{route}?ids={ids}", service.url))
            .bearer_auth(&service.token)
            .send()?;
        ensure!(rejected.status() == 400);
    }
    let unauthorized = service
        .client
        .get(format!("{}/api/v1/community-metadata", service.url))
        .send()?;
    ensure!(unauthorized.status() == 401);
    let details = service.call(
        &format!("/community-title?release={}", str_at(&release, "id")?),
        None,
    )?;
    let batch = service.call(
        &format!("/community-titles?ids={release_id},unknown,{release_id}"),
        None,
    )?;
    ensure!(batch["titles"] == json!({ (release_id): details }));
    let activity = service.call("/system?activity=bundle", None)?;
    for (field, route) in [
        ("downloads", "/downloads"),
        ("storage", "/storage"),
        ("favorites", "/favorites"),
        ("browser", "/browser"),
        ("bundle", "/bundles"),
    ] {
        let bundled = &activity["activity"][field];
        let separate = service.call(route, None)?;
        ensure!(
            *bundled == separate,
            "{field} activity differs: bundled {bundled}; separate {separate}"
        );
    }
    ensure!(service.call("/system?activity=1", None)?["activity"].get("bundle").is_none());
    let public = service
        .client
        .get(format!("{}/api/v1/system?activity=bundle", service.url))
        .send()?
        .error_for_status()?
        .json::<Value>()?;
    ensure!(public.get("activity").is_none());
    let provider_page = format!("{origin}/pspkg-provider/vikingfile.com/f/TESTTOKEN");
    service.call(
        "/links",
        Some(json!({"urls":[provider_page],"storageId":"desktop"})),
    )?;
    let provider_items = wait(checked)?;
    let provider_job = provider_items[0]["jobId"].clone();
    ensure!(provider_items[0]["state"] == "queued" && provider_job.is_string());
    ensure!(wait(|| service.job(&provider_job, "complete"))?["sourceId"] == "link");
    let unpaired_titles = service
        .client
        .get(format!("{}/api/v1/community-titles?ids={release_id}", service.url))
        .send()?;
    ensure!(unpaired_titles.status() == 401);
    let choices = details["releases"]
        .as_array()
        .context("no release choices")?;
    ensure!(choices.len() == 1);
    let disconnected = service
        .client
        .post(format!("{}/api/v1/downloads", service.url))
        .bearer_auth(&service.token)
        .json(
            &json!({"releaseId":choices[0]["id"],"storageId":"missing-drive","delivery":"direct"}),
        )
        .send()?;
    ensure!(
        disconnected.status() == 409
            && disconnected.json::<Value>()?["error"]
                == "Selected storage is not connected or writable."
    );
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
    check_parallel_download(&service, &provider, &home)
        .context("checking parallel range downloads")?;
    check_favorites(&service, root).context("checking favourites and write rollback")?;
    service.stop()?;
    let path = root.join("state/state.json");
    let mut queue: Value = serde_json::from_slice(&fs::read(&path)?)?;
    queue["jobs"]
        .as_array_mut()
        .context("missing saved jobs")?
        .iter_mut()
        .find(|j| j["id"] == jobs[1])
        .context("missing saved disc")?["release"]["format"] = "File".into();
    fs::write(&path, serde_json::to_vec(&queue)?)?;
    let mut service = Service::start(root, &provider, port, false)?;
    ensure!(service.call("/favorites", None)? == json!(["ufs-fixture"]));
    ensure!(
        service.call(
            "/favorites",
            Some(json!({
                "gameId": "ufs-fixture", "favorite": false
            }))
        )? == json!([])
    );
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
    service.stop()?;
    let mut queue: Value = serde_json::from_slice(&fs::read(&path)?)?;
    let stored = queue["jobs"].as_array_mut().context("missing saved jobs")?;
    for (id, order) in [(&jobs[1], 100), (&jobs[3], 101)] {
        let job = stored
            .iter_mut()
            .find(|job| job["id"] == *id)
            .context("missing queue fixture")?;
        job["status"] = json!("paused");
        job["order"] = json!(order);
        if id == &jobs[3] {
            ensure!(
                job["driveMark"]
                    .as_str()
                    .is_some_and(|mark| mark.len() == 32)
            );
            job["inode"] = json!("0");
        }
    }
    fs::write(&path, serde_json::to_vec(&queue)?)?;
    let service = Service::start(root, &provider, port, false)?;
    check_queue_actions(&service, &jobs[1], &jobs[3], &path)?;
    ensure!(
        home.join("game.ffpfs").is_file(),
        "forget removed a completed file"
    );
    // A rejected state write must restore the completed slot and its ID.
    fs::remove_file(home.join("remote-disc.ffpkg"))?;
    let blocked = root.join("state/state.tmp");
    fs::create_dir(&blocked)?;
    let failure = service
        .client
        .post(format!("{}/api/v1/downloads", service.url))
        .bearer_auth(&service.token)
        .json(&json!({"releaseId":choices[0]["id"],"storageId":"desktop","delivery":"direct"}))
        .send()?;
    fs::remove_dir(&blocked)?;
    ensure!(
        failure.status() == 503
            && failure.json::<Value>()?["error"] == "Could not persist the queue."
    );
    ensure!(
        service.job(&remote["id"], "complete")?.is_some(),
        "failed queue commit replaced the existing job"
    );
    check_download_history(&service, &home, &jobs[4], &jobs[2])
        .context("checking download history and file removal")?;
    let clear = |status: &str| {
        service
            .client
            .post(format!("{}/api/v1/downloads/clear-history", service.url))
            .bearer_auth(&service.token)
            .json(&json!({"status": status}))
            .send()
    };
    ensure!(clear("paused")?.status() == 400);
    fs::create_dir(&blocked)?;
    let rejected = clear("complete");
    fs::remove_dir(blocked)?;
    ensure!(rejected?.status() == 503);
    ensure!(service.job(&jobs[0], "complete")?.is_some());
    let cleared: Value = clear("complete")?.error_for_status()?.json()?;
    ensure!(
        cleared
            .as_array()
            .context("missing jobs after clearing history")?
            .iter()
            .all(|job| job["status"] != "complete")
    );
    ensure!(home.join("game.pkg").is_file());
    let space = service.call(
        "/space",
        Some(json!({"action":"list","storageId":"desktop"})),
    )?;
    let item = space["leftovers"]
        .as_array()
        .context("missing leftovers")?
        .iter()
        .find(|item| item["kind"] == "package" && item["name"] == "game.pkg")
        .context("installed package was not offered for cleanup")?;
    let delete = |ids: Value| {
        service
            .client
            .post(format!("{}/api/v1/space", service.url))
            .bearer_auth(&service.token)
            .json(&json!({"action":"delete","storageId":"desktop","ids": ids}))
            .send()
    };
    ensure!(delete(json!([item["id"], item["id"]]))?.status() == 400);
    ensure!(delete(json!(["package:missing"]))?.status() == 409);
    ensure!(delete(json!([item["id"]]))?.status() == 202);
    let cleanup = wait(|| {
        let status = service.call("/space", None)?;
        Ok((status["state"] != "deleting").then_some(status))
    })?;
    ensure!(cleanup["state"] == "done" && cleanup["done"] == 1 && cleanup["failed"] == 0);
    ensure!(cleanup["freedBytes"] == item["sizeBytes"] && !home.join("game.pkg").exists());
    check_storage(&service, &home, &root.join("state"))
        .context("checking storage listing and preference rollback")?;
    check_diagnostics(&service, root).context("checking diagnostic filtering and export")?;
    println!("Link queue, install, stream, history, space cleanup, diagnostics and restart passed");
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
        if id == "working-cover" {
            string(
                &mut wire,
                11,
                "https://assets.example.com/art/broken-thumbnail.png",
            );
            string(
                &mut wire,
                11,
                "https://assets.example.com/art/thumbnail.png",
            );
        }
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
    let system = service.call("/system", None)?;
    ensure!(system["receiveSocketBuffer"].as_u64().unwrap_or_default() > 0);
    let diagnostics = service.call("/diagnostics", None)?;
    let events = diagnostics["events"]
        .as_array()
        .context("missing HTTP lifecycle diagnostics")?;
    let stages: Vec<_> = events
        .iter()
        .filter(|event| event["phase"] == "listener-recovery")
        .map(|event| event["status"].as_str().unwrap_or_default())
        .collect();
    ensure!(
        stages == ["started", "ok"],
        "HTTP worker did not recover its listener"
    );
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
    let gif = STANDARD.decode("R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7")?;
    fixture
        .provider
        .lock()
        .unwrap()
        .artwork
        .insert("/art/thumbnail.png".into(), gif.clone());
    wait(|| {
        let response =
            get(&format!("/api/v1/art/{working}/thumbnail?catalogueOnly=1"))?.error_for_status()?;
        if response.status() != reqwest::StatusCode::OK {
            return Ok(None);
        }
        ensure!(response.headers()["Content-Type"] == "image/gif" && response.bytes()? == gif);
        Ok(Some(()))
    })?;
    ensure!(fixture.provider.lock().unwrap().icon_requests.is_empty());
    ensure!(cover(missing)? == icon);
    ensure!(load_art(str_at(&library[missing_id], "icon")?)? == icon);
    {
        let mut state = fixture.provider.lock().unwrap();
        let expected = format!("/api/v1/games/icon?title_id={missing_id}&size=cover");
        ensure!(state.icon_requests == [expected.clone(), expected]);
        let peer = |path: &str| -> Result<SocketAddr> {
            state
                .requests
                .iter()
                .find(|r| r.path == path)
                .map(|r| r.peer)
                .with_context(|| format!("missing fixture request for {path}"))
        };
        ensure!(
            peer("/art/broken-thumbnail.png")? == peer("/art/thumbnail.png")?,
            "thumbnail fallback used two TCP connections"
        );
        ensure!(
            peer("/art/missing.png")? != peer("/api/v1/games/icon")?,
            "public artwork and loopback icon shared a TCP connection"
        );
        ensure!(
            state
                .requests
                .iter()
                .all(|r| !r.cookie && r.authorization.is_none())
        );
        state.icon = b"unusable image".to_vec();
    }
    ensure!(cover(broken)? == fs::read("launcher/sce_sys/icon0.png")?);
    ensure!(get("/api/v1/art/FAKE99999/icon")?.status() == 404);
    println!(
        "Thumbnail fallback used one TCP connection; loopback icons used a separate pool, and neither sent cookies or authorization"
    );
    Ok(())
}
