use anyhow::{Context, Result, ensure};
use reqwest::blocking::Client;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    env, fs,
    io::{Cursor, Read, Write},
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
    /// `/big.pkg`'s length, for the freeing-installation test.
    big_len: usize,
    /// A large stream installation: the installer's copy, written to the
    /// same drive as Orbit's downloads, and its outstanding ranges.
    big_stream: Option<BigStream>,
    big_target: Option<PathBuf>,
    /// The fake installer fails once it has written this much.
    big_fail_after: Option<u64>,
    query: String,
}
struct BigStream {
    file: fs::File,
    size: u64,
    plan: std::collections::VecDeque<(u64, u64)>,
    pending: BTreeMap<i64, u64>,
    next_id: i64,
    written: u64,
    error: String,
}
impl BigStream {
    /// The header, a region near the end, then the body in 1 MiB ranges.
    fn new(file: fs::File, size: u64) -> Self {
        const MIB: u64 = 1024 * 1024;
        let mut plan = std::collections::VecDeque::new();
        plan.push_back((0, 64 * 1024));
        let tail = size - 4 * MIB;
        let mut at = tail;
        while at < size {
            plan.push_back((at, MIB.min(size - at)));
            at += MIB;
        }
        let mut at = 64 * 1024;
        while at < tail {
            plan.push_back((at, MIB.min(tail - at)));
            at += MIB;
        }
        Self {
            file,
            size,
            plan,
            pending: BTreeMap::new(),
            next_id: 1,
            written: 0,
            error: String::new(),
        }
    }
}
/// Generate the selected range from absolute offsets as the socket drains.
struct GeneratedBody {
    next: usize,
    end: usize,
    byte: fn(usize) -> u8,
}
impl std::io::Read for GeneratedBody {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let length = out.len().min(self.end - self.next);
        for (i, byte) in out[..length].iter_mut().enumerate() {
            *byte = (self.byte)(self.next + i);
        }
        self.next += length;
        Ok(length)
    }
}
fn big_response(req: &Request, length: usize) -> Response<GeneratedBody> {
    let (mut first, mut last, mut status) = (0, length - 1, 200);
    if let Some((a, b)) = req
        .headers()
        .iter()
        .find(|h| h.field.equiv("Range"))
        .and_then(|h| h.value.as_str().strip_prefix("bytes=").map(str::to_owned))
        .and_then(|r| r.split_once('-').map(|(a, b)| (a.to_owned(), b.to_owned())))
    {
        first = a.parse().unwrap_or(0);
        if let Ok(b) = b.parse::<usize>() {
            last = last.min(b);
        }
        status = 206;
    }
    let mut headers = vec![
        Header::from_bytes("Content-Type", "application/octet-stream").unwrap(),
        Header::from_bytes("ETag", "\"big\"").unwrap(),
    ];
    if status == 206 {
        headers.push(
            Header::from_bytes("Content-Range", format!("bytes {first}-{last}/{length}")).unwrap(),
        );
    }
    let body = GeneratedBody { next: first, end: last + 1, byte: big_byte };
    Response::new(StatusCode(status), headers, body, Some(last + 1 - first), None)
        .with_chunked_threshold(usize::MAX)
}
fn big_byte(offset: usize) -> u8 {
    b"\x7fFIH"
        .get(offset)
        .copied()
        .unwrap_or_else(|| ((offset / 4093) ^ (offset * 31)) as u8)
}
struct Reply {
    code: u16,
    data: Box<dyn Read + Send>,
    length: usize,
    headers: Vec<(String, String)>,
}
impl Reply {
    fn body(code: u16, data: impl Into<Vec<u8>>) -> Self {
        let data = data.into();
        Self::reader(code, data.len(), Cursor::new(data))
    }
    fn reader(code: u16, length: usize, data: impl Read + Send + 'static) -> Self {
        Self {
            code,
            length,
            data: Box::new(data),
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
        let generated;
        let data = match path {
            "/parallel.pkg" => None,
            "/image.zip" => Some(&self.archive),
            "/protected.zip" => Some(&self.protected_archive),
            "/remote-image" => Some(&self.ufs),
            "/game.pkg" | "/disc.ffpkg" | "/part.bin" | "/replacement.bin"
            | "/pspkg-provider/vikingfile.com/d/TESTTOKEN/provider.pkg" => {
                generated = package();
                Some(&generated)
            }
            _ if path == format!("/orbit-package/{}.pkg", "f".repeat(64)) => {
                generated = package();
                Some(&generated)
            }
            _ => return Ok(Reply::body(404, Vec::new())),
        };
        let length = data.map_or(PARALLEL_BYTES, Vec::len);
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
        let reply = if let Some(data) = data {
            Reply::body(status, &data[first..=last])
        } else {
            if status == 206 && first < last {
                self.parallel_ranges.push((first, last));
            }
            Reply::reader(status, last + 1 - first, GeneratedBody {
                next: first,
                end: last + 1,
                byte: parallel_byte,
            })
        };
        let mut reply = reply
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
                let size = body["size"].as_u64().unwrap_or(0);
                if size > package.len() as u64 {
                    let target = self.big_target.clone().context("no installer target")?;
                    let file = fs::File::options()
                        .create(true)
                        .truncate(true)
                        .read(true)
                        .write(true)
                        .open(target)?;
                    self.big_stream = Some(BigStream::new(file, size));
                }
                self.stream = body;
                status = 202;
                json!({"status":0,"job_id":13,"token":"b".repeat(32)})
            }
            "/api/v1/packages/stream/request" if self.big_stream.is_some() => {
                let big = self.big_stream.as_mut().unwrap();
                // Up to four ranges outstanding, like ShadowMountPlus.
                match (big.pending.len() < 4).then(|| big.plan.pop_front()).flatten() {
                    Some((offset, size)) => {
                        let id = big.next_id;
                        big.next_id += 1;
                        big.pending.insert(id, offset);
                        json!({"status":0,"id":id,"offset":offset,"size":size})
                    }
                    None => json!({"status":0,"id":0,"offset":0,"size":0}),
                }
            }
            "/api/v1/packages/stream/chunk" if self.big_stream.is_some() => {
                use std::os::unix::fs::FileExt;
                let big = self.big_stream.as_mut().unwrap();
                let id: i64 = self
                    .query
                    .split('&')
                    .find_map(|pair| pair.strip_prefix("id="))
                    .context("chunk without id")?
                    .parse()?;
                let offset = big.pending.remove(&id).context("unknown range")?;
                // The installer writes what it receives to the same drive.
                if let Err(error) = big.file.write_all_at(&raw, offset) {
                    big.error = format!("installer write failed at {offset}: {error}");
                } else {
                    big.written += raw.len() as u64;
                }
                if self.big_fail_after.is_some_and(|limit| big.written >= limit) && big.error.is_empty() {
                    big.error = "simulated installer failure".into();
                }
                json!({"status":0})
            }
            "/api/v1/packages/stream/request" => {
                json!({"status":0,"id":if self.stream_bytes==package{0}else{14},"offset":0,"size":package.len()})
            }
            "/api/v1/packages/stream/chunk" => {
                self.stream_bytes = raw;
                json!({"status":0})
            }
            "/api/v1/games/storage/status" if self.big_stream.is_some() => {
                let big = self.big_stream.as_ref().unwrap();
                let state = if !big.error.is_empty() {
                    "failed"
                } else if big.written >= big.size {
                    "completed"
                } else {
                    "installing"
                };
                json!({"status":0,"job_id":body["job_id"],"operation":"install","state":state,"source_type":"stream","total_bytes":big.size,"processed_bytes":big.written,"source":self.stream["name"],"error":big.error})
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
                let query = req.url().split_once('?').map_or("", |(_, q)| q).to_owned();
                if target.starts_with("/big") && target.ends_with(".pkg") && req.method() != &Method::Post {
                    let length = state.lock().unwrap().big_len;
                    let response = big_response(&req, length);
                    // Large bodies are sent from their own thread.
                    thread::spawn(move || {
                        let _ = req.respond(response);
                    });
                    continue;
                }
                let result = if req.method() == &Method::Post {
                    let mut raw = Vec::new();
                    if req.as_reader().read_to_end(&mut raw).is_err() {
                        continue;
                    }
                    let mut state = state.lock().unwrap();
                    state.query = query;
                    state.post(&target, raw)
                } else {
                    state.lock().unwrap().get(&req)
                };
                let reply = result.unwrap_or_else(|e| Reply::body(500, e.to_string()));
                let mut response = Response::new(
                    StatusCode(reply.code), Vec::new(), reply.data, Some(reply.length), None,
                )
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
    let ranges = fixture.provider.lock().unwrap().parallel_ranges.len();
    ensure!(ranges > 1, "expected multiple range requests, saw {ranges}");
    let mut file = fs::File::open(home.join("parallel.pkg"))?;
    let mut buf = [0; 64 * 1024];
    let mut offset = 0;
    while offset < PARALLEL_BYTES {
        let size = buf.len().min(PARALLEL_BYTES - offset);
        file.read_exact(&mut buf[..size])?;
        ensure!(
            buf[..size].iter().enumerate().all(|(i, &byte)| byte == parallel_byte(offset+i)),
            "parallel response bytes were written out of order"
        );
        offset += size;
    }
    ensure!(file.read(&mut buf[..1])? == 0, "unexpected trailing parallel response bytes");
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

pub fn links() -> Result<()> {
    let directory = tempfile::tempdir()?;
    links_in(directory.path()).with_context(|| {
        let log = fs::read_to_string(directory.path().join("orbit.log")).unwrap_or_default();
        format!("link integration failed\n{log}")
    })
}

/// Install a downloaded package larger than the drive's free space, on a real
/// small drive (`ORBIT_RECLAIM_VOLUME`). The fake installer writes its copy to
/// the same drive, so the installation only fits if Orbit frees the package
/// as the installer reads it.
pub fn reclaim() -> Result<()> {
    let volume = PathBuf::from(
        env::var_os("ORBIT_RECLAIM_VOLUME").context("set ORBIT_RECLAIM_VOLUME to a small mounted volume")?,
    );
    let root = volume.join("run");
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root)?;
    let result = reclaim_in(&volume, &root);
    result.with_context(|| {
        let log = fs::read_to_string(root.join("orbit.log")).unwrap_or_default();
        format!("freeing installation failed\n{log}")
    })
}

fn free_space(path: &Path) -> Result<u64> {
    let output = Command::new("df").arg("-k").arg(path).output()?;
    let text = String::from_utf8(output.stdout)?;
    let line = text.lines().nth(1).context("df output")?;
    let available: u64 = line.split_whitespace().nth(3).context("df column")?.parse()?;
    Ok(available * 1024)
}

const MIB: u64 = 1024 * 1024;

/// Wait up to five minutes.
fn long<T>(what: &str, mut check: impl FnMut() -> Result<Option<T>>) -> Result<T> {
    let end = Instant::now() + Duration::from_secs(300);
    loop {
        if let Some(value) = check()? {
            return Ok(value);
        }
        ensure!(Instant::now() < end, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(200));
    }
}

/// Download `name` from the fixture and wait for its package check.
fn download_big(service: &Service, origin: &str, name: &str) -> Result<(Value, Value)> {
    service.call(
        "/links",
        Some(json!({"urls":[format!("{origin}/{name}")],"storageId":"desktop"})),
    )?;
    let items = long("the link check", || {
        let b = service.call("/links", None)?;
        Ok((b["state"] == "done").then(|| b["items"].clone()))
    })?;
    let job = items[0]["jobId"].clone();
    ensure!(!job.is_null() && job != "", "link not queued: {items}");
    long("the download", || service.job(&job, "complete"))?;
    let record = long("the package check", || service.record(&job, "ready"))?;
    Ok((job, record))
}

fn install_big(service: &Service, record: &Value) -> Result<()> {
    service.call(
        "/installations",
        Some(json!({"action":"install","downloadId":record["id"],"packageId":record["packages"][0]["id"]})),
    )?;
    Ok(())
}

/// The package's state and message once it is not installing any more.
fn settled(service: &Service, job: &Value) -> Result<Option<Value>> {
    let record = service.call("/installations", None)?["downloads"]
        .as_array()
        .context("missing installations")?
        .iter()
        .find(|r| r["origin"] == *job)
        .cloned()
        .context("missing record")?;
    let package = record["packages"][0].clone();
    Ok((!matches!(package["state"].as_str(), Some("installing" | "queued"))).then_some(package))
}

fn reclaim_in(volume: &Path, root: &Path) -> Result<()> {
    let home = root.join("drive/homebrew");
    fs::create_dir_all(&home)?;
    let provider = Fixture::start(&home)?;
    let target = volume.join("installed-app.pkg");
    let _ = fs::remove_file(&target);
    let room = free_space(volume)?;
    // The package takes all but 900 MiB of the drive: room for Orbit's
    // safety margins, far from room for a second copy.
    let size = ((room - 900 * MIB) / MIB * MIB + 4321) as usize;
    {
        let mut fake = provider.provider.lock().unwrap();
        fake.big_len = size;
        fake.big_target = Some(target.clone());
    }
    let origin = format!("http://127.0.0.1:{}", provider.port);
    let port = TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port();
    let mut service = Service::start(root, &provider, port, false)?;
    let gone = |name: &str| {
        !home.join(name).exists() && !home.join(format!("{name}.orbit-installing")).exists()
    };

    // 1. The installer fails after Orbit started freeing the package.
    provider.provider.lock().unwrap().big_fail_after = Some(size as u64 * 2 / 3);
    let (job, record) = download_big(&service, &origin, "big.pkg")?;
    install_big(&service, &record)?;
    let failed = long("the failed installation", || settled(&service, &job))?;
    ensure!(failed["state"] == "blocked", "expected blocked, got {failed}");
    ensure!(
        failed["message"].as_str().is_some_and(|m| m.contains("Download it again")),
        "unexpected message {}",
        failed["message"]
    );
    ensure!(gone("big.pkg"), "the used package was left after the failure");
    provider.provider.lock().unwrap().big_stream = None;
    let _ = fs::remove_file(&target);
    println!("1/3 a failure after freeing removed the used package");

    // 2. Orbit stops abruptly while freeing; the next start cleans up.
    provider.provider.lock().unwrap().big_fail_after = None;
    let (job, record) = download_big(&service, &origin, "big3.pkg")?;
    install_big(&service, &record)?;
    long("freeing to start", || {
        Ok(home.join("big3.pkg.orbit-installing").exists().then_some(()))
    })?;
    let _ = service.child.kill();
    let _ = service.child.wait();
    drop(service);
    let port = TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port();
    service = Service::start(root, &provider, port, false)?;
    let recovered = long("recovery after the restart", || settled(&service, &job))?;
    ensure!(recovered["state"] == "blocked", "expected blocked, got {recovered}");
    ensure!(gone("big3.pkg"), "the used package was left after the restart");
    provider.provider.lock().unwrap().big_stream = None;
    let _ = fs::remove_file(&target);
    println!("2/3 a restart during freeing cleaned up");

    // 3. A complete installation.
    let (job, record) = download_big(&service, &origin, "big2.pkg")?;
    let before = free_space(volume)?;
    ensure!(
        before < size as u64,
        "the drive has room for a second copy ({} MiB free, package {} MiB)",
        before / MIB,
        size as u64 / MIB
    );
    install_big(&service, &record)?;
    let mut lowest = before;
    let installed = long("the installation", || {
        lowest = lowest.min(free_space(volume)?);
        settled(&service, &job)
    })?;
    if installed["state"] != "installed" {
        let fake = provider.provider.lock().unwrap();
        let (written, error) = fake
            .big_stream
            .as_ref()
            .map_or((0, String::new()), |big| (big.written, big.error.clone()));
        anyhow::bail!(
            "installation failed: {} (installer wrote {} MiB; {error})",
            installed["message"],
            written / MIB
        );
    }
    {
        let fake = provider.provider.lock().unwrap();
        let big = fake.big_stream.as_ref().context("no stream installation")?;
        ensure!(big.error.is_empty(), "{}", big.error);
        ensure!(big.written == size as u64);
    }
    // The installer's copy is the package, byte for byte.
    ensure!(fs::metadata(&target)?.len() == size as u64, "the copy has the wrong size");
    {
        use std::io::Read;
        let mut copy = std::io::BufReader::new(fs::File::open(&target)?);
        let mut piece = vec![0; MIB as usize];
        let mut at = 0;
        while at < size {
            let length = (MIB as usize).min(size - at);
            copy.read_exact(&mut piece[..length])?;
            ensure!(
                piece[..length].iter().enumerate().all(|(i, &b)| b == big_byte(at + i)),
                "the installer's copy differs from the package near {at}"
            );
            at += length;
        }
    }
    ensure!(gone("big2.pkg"), "the used package was left behind");
    ensure!(
        installed["message"]
            .as_str()
            .is_some_and(|m| m.contains("used to make room")),
        "unexpected message {}",
        installed["message"]
    );
    println!(
        "3/3 installed: package {} MiB, free before {} MiB, lowest free {} MiB",
        size as u64 / MIB,
        before / MIB,
        lowest / MIB
    );
    let _ = fs::remove_file(&target);
    println!("Freeing installation passed");
    Ok(())
}

fn links_in(root: &Path) -> Result<()> {
    use crate::catalog_tests::wire::{WireArchives, integer, string};
    let home = root.join("drive/homebrew");
    fs::create_dir_all(&home)?;
    let provider = Fixture::start(&home)?;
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
    // Orbit streams the downloaded package to the installer itself.
    {
        let fake = provider.provider.lock().unwrap();
        ensure!(fake.installs.is_empty(), "the package went through packages/install");
        ensure!(fake.stream["name"] == "game.pkg" && fake.stream["size"] == package().len());
        ensure!(fake.stream_bytes == package(), "the installer received other bytes");
    }
    ensure!(fs::read(home.join("game.pkg"))? == package(), "the package changed");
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
    ensure!(unauthorized.status() != 401);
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
    let tokenless = service
        .client
        .get(format!("{}/api/v1/system?activity=bundle", service.url))
        .send()?
        .error_for_status()?
        .json::<Value>()?;
    ensure!(tokenless["paired"] == true && tokenless.get("activity").is_some());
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
    ensure!(unpaired_titles.status() == 200);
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
    check_parallel_download(&service, &provider, &home)
        .context("checking parallel range downloads")?;
    let favorite = json!({"gameId": "ufs-fixture", "favorite": true});
    ensure!(service.call("/favorites", Some(favorite))? == json!(["ufs-fixture"]));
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
    println!("Link queue, install, history, space cleanup and restart passed");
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
    // Check the recovered listener without expanding every activity poll.
    let diagnostics = service.call("/diagnostics", None)?;
    ensure!(
        diagnostics["receiveSocketBuffer"]
            .as_u64()
            .unwrap_or_default()
            > 0
    );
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
