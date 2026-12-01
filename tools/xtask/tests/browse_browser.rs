use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    env, fs,
    io::{BufRead, BufReader},
    net::TcpStream,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use tiny_http::{Header, Method, Request, Response, Server};
use tungstenite::{Message, WebSocket, stream::MaybeTlsStream};

const THUMBNAIL: &str = "/api/v1/art/game-00/thumbnail";
const KEY_ART: &str = "/api/v1/art/game-00/key-art";
const DETAIL_THUMBNAIL: &str = "/api/v1/art/game-00/detail-thumbnail";
const BACKGROUND: &str = "/api/v1/art/game-00/background";
const BUNDLED_GAME: &str = "grand-theft-auto-vi";
const BUNDLED_DESKTOP: &str = "/game-art/grand-theft-auto-vi-desktop.jpg";
const BUNDLED_MOBILE: &str = "/game-art/grand-theft-auto-vi-mobile.jpg";
const BUNDLED_GAME_FALLBACK: &str = "/api/v1/art/grand-theft-auto-vi/key-art";
const PREVIEWS: [&str; 2] = [
    "/api/v1/art/game-00/preview-0",
    "/api/v1/art/game-00/preview-1",
];
const FULL_PREVIEWS: [&str; 2] = [
    "/api/v1/art/game-00/preview-full-0",
    "/api/v1/art/game-00/preview-full-1",
];
const LOGO: &str = "/api/v1/art/game-00/text-logo";
const SQUARE_THUMBNAIL: &str = "/api/v1/art/game-01/thumbnail";
const SQUARE_FALLBACK: &str = "https://assets.example.com/game-01/banner.png";
const FALLBACK: &str = "https://assets.example.com/game-64/banner.png";
const ORDINARY: &str = "ppsa04029-ffpfsc";
const DLC: &str = "fixture-dlc-release";

fn anchor(index: usize) -> String {
    format!("pc-{index:020}")
}

fn game_id(index: usize) -> String {
    format!("game-{index:02}")
}

fn cover(index: usize) -> String {
    format!("/api/v1/art/{}/cover", game_id(index))
}

fn catalogue_row(index: usize) -> Value {
    let mut row = json!({
        "id": anchor(index), "gameId": game_id(index), "title": format!("Fixture Game {index:02}"),
        "platform": "ps5", "titleId": format!("PPSA{}", 10000 + index),
        "releaseDate": (index == 0).then_some("2025-01-01"),
        "catalogueOnly": true, "downloadCount": usize::from(index != 64),
        "pspkgIndexCount": match index { 0 => 2, 1 | 100 => 0, _ => 1 },
        "downloadFormats": if index == 64 { vec![] } else { vec!["PKG"] },
        "downloadSources": if index == 64 { vec![] } else { vec!["remote"] },
        "sourceId": "remote", "format": "Unknown",
    });
    if index <= 1 {
        row["collections"] = json!(["Fixture Franchise"]);
    }
    if index == 1 {
        row["platform"] = json!("ps4");
        row["titleId"] = json!("CUSA10001");
    }
    if index == 65 {
        row["title"] = json!("Fixture Game 00");
        row["platform"] = json!("ps4");
        row["titleId"] = json!("CUSA10065");
        row["releaseDate"] = json!("2025-01-01");
    }
    if index == 100 {
        row["gameId"] = json!("fixture-dlc");
        row["title"] = json!("Fixture DLC");
        row["titleId"] = json!("PPSA10000");
        row["addonId"] = row["gameId"].clone();
        row["addonType"] = json!("content-pack");
        row["baseGameId"] = json!(game_id(0));
        row["baseGameTitle"] = json!("Fixture Game 00");
    }
    if index <= 1 {
        row["textLogo"] = json!(format!("/api/v1/art/{}/text-logo", game_id(index)));
    }
    if index == 0 {
        row["themeColor"] = json!("#672D9B");
    }
    if let Some(score) = [88, 75, 74, 50, 49, 0].get(index) {
        row["insights"] = json!({"metacritic": {"score": score}});
    }
    if index == 1 || index == 64 {
        row["heroFallback"] = json!(if index == 1 {
            SQUARE_FALLBACK
        } else {
            FALLBACK
        });
    }
    row
}

fn release(index: usize) -> Value {
    let mut row = catalogue_row(index);
    let file = if index == 100 {
        "fixture-dlc.pkg"
    } else {
        "fixture-1.04.pkg"
    };
    row.as_object_mut().unwrap().extend(
        json!({
            "id": if index == 100 { DLC } else { ORDINARY }, "catalogueOnly": false,
            "sizeBytes": 2048, "provider": "Fixture ordinary", "directAvailable": true,
            "format": "PKG", "gameVersion": "1.04", "filename": file,
            "cover": "", "hero": "", "artworkLayout": "ambient",
        })
        .as_object()
        .unwrap()
        .clone(),
    );
    if index == 65 {
        row["id"] = json!("fixture-ps4");
        row["provider"] = json!("Fixture PS4");
        row["filename"] = json!("fixture-ps4.pkg");
    }
    row
}

#[derive(Default)]
struct Traffic {
    startup: u8,
    catalogue_revision: u32,
    remote_generation: u32,
    catalogue_unavailable: bool,
    console_browser: bool,
    bundled_key_art: bool,
    fail_next_title: bool,
    omit_first_game: bool,
    second_drive_free: u64,
    cross_platform: bool,
    system_polls: usize,
    catalogue_requests: usize,
    metadata: Vec<Vec<String>>,
    details: Vec<usize>,
    versions: Vec<String>,
    artwork: Vec<String>,
    pspkg: Vec<Value>,
    favorites: Vec<String>,
    bundles: Vec<Value>,
    delayed_details_finished: bool,
    delayed_page_finished: bool,
    failed_page: bool,
    failed_artwork: Vec<&'static str>,
}

struct Fixture {
    origin: String,
    traffic: Arc<Mutex<Traffic>>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Fixture {
    fn start(directory: PathBuf) -> Result<Self> {
        let server = Server::http("127.0.0.1:0").map_err(|err| anyhow::anyhow!(err))?;
        let origin = format!("http://{}", server.server_addr());
        let traffic = Arc::new(Mutex::new(Traffic::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let traces = Arc::clone(&traffic);
        let worker_stop = Arc::clone(&stop);
        let worker = thread::spawn(move || {
            while !worker_stop.load(Ordering::Relaxed) {
                if let Ok(Some(request)) = server.recv_timeout(Duration::from_millis(30)) {
                    let traffic = Arc::clone(&traces);
                    let directory = directory.clone();
                    thread::spawn(move || {
                        Self::respond(request, &directory, &traffic)
                            .expect("serving browser fixture")
                    });
                }
            }
        });
        Ok(Self {
            origin,
            traffic,
            stop,
            worker: Some(worker),
        })
    }

    fn inspect<T>(&self, get: impl FnOnce(&Traffic) -> T) -> T {
        get(&self.traffic.lock().unwrap())
    }

    fn set_startup(&self, startup: u8) {
        self.traffic.lock().unwrap().startup = startup;
    }

    fn respond(mut request: Request, directory: &Path, traces: &Mutex<Traffic>) -> Result<()> {
        let url = reqwest::Url::parse(&format!("http://fixture{}", request.url()))?;
        let path = url.path();
        let query = |key: &str| {
            url.query_pairs()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.into_owned())
        };
        let mut code = 200;
        let value = match path {
            "/api/v1/system" => {
                let mut state = traces.lock().unwrap();
                state.system_polls += 1;
                let catalogue = match state.startup {
                    2 => "failed",
                    4 => "ready",
                    _ => "loading",
                };
                json!({
                    "version": "fixture", "instanceId": "browser-test", "paired": true,
                    "platform": if state.console_browser { "ps5" } else { "fixture" },
                    "localSessionAvailable": state.console_browser,
                    "catalogueRevision": state.catalogue_revision + 1, "remoteGeneration": state.remote_generation + 1,
                    "stateHealthy": true, "bundleProtocol": 1,
                    "startupComplete": state.startup != 0, "catalogueStartup": catalogue,
                    "catalogueStartupError": "Could not connect to the catalogue.",
                    "catalogueRetryAvailable": true,
                })
            }
            "/api/v1/catalog/startup" if request.method() == &Method::Post => {
                traces.lock().unwrap().startup = 3;
                code = 202;
                json!({})
            }
            "/api/v1/catalog" => {
                let (cross_platform, omit_first_game, unavailable, bundled_key_art) = {
                    let mut state = traces.lock().unwrap();
                    state.catalogue_requests += 1;
                    (
                        state.cross_platform,
                        state.omit_first_game,
                        state.catalogue_unavailable,
                        state.bundled_key_art,
                    )
                };
                thread::sleep(Duration::from_millis(500));
                if unavailable {
                    code = 503;
                    json!({"error": "Fixture catalogue temporarily unavailable"})
                } else {
                    let mut rows = (usize::from(omit_first_game)..65 + usize::from(cross_platform))
                        .map(catalogue_row)
                        .collect::<Vec<_>>();
                    if bundled_key_art && !omit_first_game {
                        rows[0]["gameId"] = json!(BUNDLED_GAME);
                        rows[0]["title"] = json!("Grand Theft Auto VI");
                    }
                    json!(rows)
                }
            }
            "/api/v1/session" => json!({"token": "fixture-session"}),
            "/api/v1/addons" => json!([catalogue_row(100)]),
            "/api/v1/catalog/metadata" => {
                let ids = query("ids")
                    .context("metadata request missing ids")?
                    .split(',')
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                let first_failure = {
                    let mut state = traces.lock().unwrap();
                    state.metadata.push(ids.clone());
                    let fail = ids[0] == anchor(64) && !state.failed_page;
                    state.failed_page |= fail;
                    fail
                };
                if ids[0] == anchor(32) {
                    thread::sleep(Duration::from_millis(600));
                    traces.lock().unwrap().delayed_page_finished = true;
                }
                if first_failure {
                    code = 503;
                    json!({"error": "Fixture temporarily unavailable"})
                } else {
                    json!({"games": ids.iter().map(|id| {
                        let n: usize = id[3..].parse().unwrap();
                        json!({"id": id, "cover": cover(n), "insights": {"metacritic": {"score": 88}}})
                    }).collect::<Vec<_>>()})
                }
            }
            "/api/v1/community-title" => {
                let id = query("release").context("title request missing release")?;
                let index: usize = id[3..].parse()?;
                let (first, fail, revision) = {
                    let mut state = traces.lock().unwrap();
                    state.details.push(index);
                    (
                        state.details.len() == 1,
                        std::mem::take(&mut state.fail_next_title),
                        state.catalogue_revision,
                    )
                };
                if fail {
                    request.respond(Response::from_string(r#"{"error":"Please wait…"}"#).with_status_code(503))?;
                    return Ok(());
                }
                if first {
                    thread::sleep(Duration::from_millis(450));
                    traces.lock().unwrap().delayed_details_finished = true;
                }
                let mut listings = Vec::new();
                if index != 100 {
                    let platform = if index == 65 { "ps4" } else { "ps5" };
                    listings.push(json!({
                        "id": format!("pspkg-{platform}-{index}"),
                        "title": format!("Fixture PSPKG {index}"),
                        "titleIdMatch": true,
                    }));
                }
                if index == 0 {
                    listings.push(json!({
                        "id": "pspkg-ps5-0-deluxe",
                        "title": "Fixture Game 00: Special Deluxe Complete Edition for PlayStation 5",
                        "titleIdMatch": false,
                    }));
                }
                let mut detail = json!({
                    "releases": if index == 64 { vec![] } else { vec![release(index)] },
                    "pspkgIndexed": index != 1 && !listings.is_empty(), "pspkg": listings,
                });
                if index == 0 {
                    detail.as_object_mut().unwrap().extend(
                        json!({
                            "releaseDate": "2025-01-01",
                            "backgroundUrl": BACKGROUND,
                            "keyArt": KEY_ART,
                            "thumbnailUrl": DETAIL_THUMBNAIL,
                            "previewUrls": PREVIEWS,
                            "themeColor": "#672D9B",
                            "developerName": if revision == 0 { "Fixture Studio" } else { "Updated Studio" },
                            "maturityLabel": "ESRB Teen",
                            "playStationRating": 4.75,
                            "playStationRatingCount": 1240,
                            "insights": {"metacritic": {"score": 88, "url": "https://www.metacritic.com/game/fixture-game/"}},
                        })
                        .as_object()
                        .unwrap()
                        .clone(),
                    );
                }
                detail
            }
            "/api/v1/game-version" => {
                if let Some(game) = query("gameId") {
                    traces.lock().unwrap().versions.push(game);
                }
                json!({"version": "2.13", "titleId": "PPSA10000"})
            }
            "/api/v1/browser" => {
                if request.method() == &Method::Post {
                    let body: Value = serde_json::from_reader(request.as_reader())?;
                    if body["action"] == "pspkg-links" {
                        traces.lock().unwrap().pspkg.push(body);
                    }
                }
                let state = traces.lock().unwrap();
                match state.pspkg.last().filter(|_| state.cross_platform) {
                    Some(request) => json!({"available": true, "active": false,
                        "pspkgGameId": request["gameId"], "pspkgReleaseId": request["releaseId"]}),
                    None => json!({"available": true, "active": false}),
                }
            }
            "/api/v1/bundles" => {
                if request.method() == &Method::Post {
                    let body: Value = serde_json::from_reader(request.as_reader())?;
                    traces.lock().unwrap().bundles.push(body);
                }
                json!({"id": "", "state": "idle", "items": [], "message": ""})
            }
            "/api/v1/storage" => {
                let mut drives = vec![json!({"id": "drive", "label": "Drive", "path": "/drive",
                    "freeBytes": 1e12, "totalBytes": 2e12, "projectedFreeBytes": 1e12, "pendingBytes": 0})];
                let second = traces.lock().unwrap().second_drive_free;
                if second > 0 {
                    drives.push(json!({"id": "second", "label": "Other drive", "path": "/second",
                        "freeBytes": second, "totalBytes": 2e12, "projectedFreeBytes": second, "pendingBytes": 0}));
                }
                json!(drives)
            }
            "/api/v1/downloads" => json!([{
                "id": "archived-job", "gameId": game_id(0), "releaseId": "old-package",
                "titleId": "PPSA10000", "title": "Archive download", "filename": "game-00.pkg",
                "format": "PKG", "status": "paused", "storageId": "drive", "received": 1, "total": 2,
                "error": "", "path": "", "retryAt": 0, "speed": 0, "verification": "",
            }, {
                "id": "retired-game-job", "gameId": "retired-game-id", "releaseId": "old-edition",
                "titleId": "PPSA10063", "title": "Old edition", "filename": "game-63.pkg",
                "format": "PKG", "status": "paused", "storageId": "drive", "received": 1, "total": 2,
                "error": "", "path": "", "retryAt": 0, "speed": 0, "verification": "",
            }]),
            "/api/v1/favorites" => {
                let mut state = traces.lock().unwrap();
                if request.method() == &Method::Post {
                    let body: Value = serde_json::from_reader(request.as_reader())?;
                    let game = body["gameId"]
                        .as_str()
                        .context("favorite needs a game ID")?;
                    state.favorites.retain(|id| id != game);
                    if body["favorite"] == true {
                        state.favorites.push(game.to_owned());
                    }
                }
                json!(state.favorites)
            }
            "/api/v1/art/game-01/text-logo" => {
                traces.lock().unwrap().artwork.push(path.to_owned());
                code = 404;
                json!({"error": "No logo"})
            }
            "/api/v1/art/game-64/thumbnail" => {
                traces.lock().unwrap().artwork.push(path.to_owned());
                code = 404;
                json!({"error": "No thumbnail"})
            }
            path if traces.lock().unwrap().failed_artwork.contains(&path) => {
                traces.lock().unwrap().artwork.push(path.to_owned());
                code = 502;
                json!({"error": "Artwork could not be loaded"})
            }
            path if path.starts_with("/api/v1/art/")
                || (path == "/api/v1/artwork"
                    && matches!(query("src").as_deref(), Some(FALLBACK | SQUARE_FALLBACK))) =>
            {
                use base64::{Engine, engine::general_purpose::STANDARD};
                let png = STANDARD.decode(match path {
                    DETAIL_THUMBNAIL =>
                        "iVBORw0KGgoAAAANSUhEUgAAAAQAAAACCAIAAADwyuo0AAAAEElEQVR4nGOQDJgGRwzIHABjygf5PnQ7RQAAAABJRU5ErkJggg==",
                    BACKGROUND =>
                        "iVBORw0KGgoAAAANSUhEUgAAAAUAAAACCAIAAAAfCIEKAAAAEElEQVR4nGOQDJiGjBjQ+ACangn3KhbE9QAAAABJRU5ErkJggg==",
                    path if matches!(path, THUMBNAIL | KEY_ART | BUNDLED_GAME_FALLBACK | LOGO | "/api/v1/artwork")
                        || PREVIEWS.contains(&path) || FULL_PREVIEWS.contains(&path) =>
                        "iVBORw0KGgoAAAANSUhEUgAAAAMAAAACCAIAAAASFvFNAAAAEElEQVR4nGOQDG2BIAY4CwA2SgWtUoAJMwAAAABJRU5ErkJggg==",
                    _ =>
                        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGMQUDAAAACkAGE0Zn1yAAAAAElFTkSuQmCC",
                })?;
                traces.lock().unwrap().artwork.push(path.to_owned());
                let _ = request.respond(
                    Response::from_data(png)
                        .with_header(Header::from_bytes("Content-Type", "image/png").unwrap())
                        .with_header(Header::from_bytes("Cache-Control", "no-store").unwrap()),
                );
                return Ok(());
            }
            path if path.starts_with("/api/") => json!({}),
            path => {
                let name = if path == "/" {
                    "index.html"
                } else {
                    path.trim_start_matches('/')
                };
                let relative = Path::new(name);
                if relative
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_)))
                    && let Ok(file) = fs::File::open(directory.join(relative))
                {
                    let mime = mime_guess::from_path(relative).first_or_octet_stream();
                    let mut response = Response::from_file(file)
                        .with_header(Header::from_bytes("Content-Type", mime.as_ref()).unwrap());
                    if matches!(path, BUNDLED_DESKTOP | BUNDLED_MOBILE) {
                        response.add_header(Header::from_bytes("Cache-Control", "no-store").unwrap());
                    }
                    let _ = request.respond(response);
                } else {
                    let _ = request.respond(Response::empty(404));
                }
                return Ok(());
            }
        };
        let _ = request.respond(
            Response::from_string(value.to_string())
                .with_status_code(code)
                .with_header(Header::from_bytes("Content-Type", "application/json").unwrap()),
        );
        Ok(())
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.worker.take().unwrap().join().unwrap();
    }
}

struct FirefoxProcess(Child);

impl Drop for FirefoxProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Browser {
    socket: WebSocket<MaybeTlsStream<TcpStream>>,
    sequence: u64,
    context: String,
    _firefox: FirefoxProcess,
}

impl Browser {
    fn start(directory: &Path) -> Result<Self> {
        let default = if cfg!(target_os = "macos") {
            "/Applications/Firefox.app/Contents/MacOS/firefox"
        } else {
            "firefox"
        };
        let binary = env::var_os("ORBIT_TEST_FIREFOX").unwrap_or(default.into());
        let profile = directory.join("firefox-profile");
        fs::create_dir(&profile)?;
        let mut firefox = FirefoxProcess(
            Command::new(binary)
                .args(["--headless", "--no-remote", "--profile"])
                .arg(&profile)
                .args(["--remote-debugging-port", "0", "about:blank"])
                .stderr(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()
                .context("starting headless Firefox")?,
        );
        let stderr = firefox.0.stderr.take().unwrap();
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let mut sender = Some(sender);
            for line in BufReader::new(stderr).lines().map_while(|line| line.ok()) {
                if let Some(address) = line.strip_prefix("WebDriver BiDi listening on ")
                    && let Some(sender) = sender.take()
                {
                    let _ = sender.send(format!("{address}/session"));
                }
            }
        });
        let endpoint = receiver
            .recv_timeout(Duration::from_secs(10))
            .context("waiting for Firefox WebDriver BiDi")?;
        let (mut socket, _) = tungstenite::connect(endpoint)?;
        if let MaybeTlsStream::Plain(stream) = socket.get_mut() {
            stream.set_read_timeout(Some(Duration::from_secs(6)))?;
            stream.set_write_timeout(Some(Duration::from_secs(6)))?;
        }
        let mut browser = Self {
            socket,
            sequence: 0,
            context: String::new(),
            _firefox: firefox,
        };
        browser.command("session.new", json!({"capabilities": {}}))?;
        browser.context =
            browser.command("browsingContext.getTree", json!({}))?["contexts"][0]["context"]
                .as_str()
                .context("Firefox context missing")?
                .to_owned();
        Ok(browser)
    }

    fn command(&mut self, method: &str, params: Value) -> Result<Value> {
        self.sequence += 1;
        self.socket.send(Message::Text(
            json!({"id": self.sequence, "method": method, "params": params})
                .to_string()
                .into(),
        ))?;
        loop {
            let Message::Text(message) = self.socket.read()? else {
                continue;
            };
            let reply: Value = serde_json::from_str(&message)?;
            if reply["id"] != self.sequence {
                continue;
            }
            ensure!(reply["type"] != "error", "Firefox {method}: {reply}");
            return Ok(reply["result"].clone());
        }
    }

    fn evaluate(&mut self, expression: &str) -> Result<Value> {
        let response = self.command(
            "script.evaluate",
            json!({
                "expression": expression, "target": {"context": self.context}, "awaitPromise": true,
            }),
        )?;
        ensure!(response["type"] == "success", "{expression}: {response}");
        Ok(response["result"]["value"].clone())
    }

    fn click(&mut self, selector: &str) -> Result<()> {
        self.evaluate(&format!(
            "document.querySelector({}).click()",
            json!(selector)
        ))?;
        Ok(())
    }

    fn text(&mut self, selector: &str, expected: &str) -> Result<bool> {
        Ok(self.evaluate(&format!(
            "document.querySelector({})?.textContent.includes({})",
            json!(selector),
            json!(expected)
        ))? == true)
    }

    fn artwork(&mut self, selector: &str, width: u32) -> Result<bool> {
        Ok(self.evaluate(&format!(
            "(() => {{ const image = document.querySelector({}); return image?.naturalWidth === {} && image.currentSrc.startsWith('blob:'); }})()",
            json!(selector), width,
        ))? == true)
    }

    fn focus(&mut self, selector: &str) -> Result<()> {
        self.evaluate(&format!(
            "document.querySelector({}).focus()",
            json!(selector)
        ))?;
        Ok(())
    }

    fn move_mouse(&mut self, x: i64, y: i64) -> Result<()> {
        self.command(
            "input.performActions",
            json!({"context": self.context, "actions": [{
                "type": "pointer", "id": "mouse", "parameters": {"pointerType": "mouse"},
                "actions": [{"type": "pointerMove", "origin": "viewport", "x": x, "y": y}]
            }]}),
        )?;
        Ok(())
    }

    fn press_mouse(&mut self) -> Result<()> {
        self.command(
            "input.performActions",
            json!({"context": self.context, "actions": [{
                "type": "pointer", "id": "mouse", "parameters": {"pointerType": "mouse"},
                "actions": [{"type": "pointerDown", "button": 0}, {"type": "pointerUp", "button": 0}]
            }]}),
        )?;
        Ok(())
    }

    fn hover(&mut self, selector: &str) -> Result<()> {
        let point: [i64; 2] = serde_json::from_str(
            self.evaluate(&format!(
                r#"(() => {{
                    const element = document.querySelector({});
                    element.scrollIntoView({{block: "center", behavior: "instant"}});
                    const rect = element.getBoundingClientRect();
                    return JSON.stringify([Math.round(rect.x + rect.width / 2), Math.round(rect.y + rect.height / 2)]);
                }})()"#,
                json!(selector),
            ))?
            .as_str()
            .context("hover target position")?,
        )?;
        self.move_mouse(point[0], point[1])
    }

    fn key(&mut self, value: &str) -> Result<()> {
        self.command(
            "input.performActions",
            json!({"context": self.context, "actions": [
                {"type": "key", "id": "keyboard", "actions": [
                    {"type": "keyDown", "value": value}, {"type": "keyUp", "value": value}
                ]}
            ]}),
        )?;
        Ok(())
    }

    fn tiles(&mut self) -> Result<u64> {
        self.evaluate("document.querySelectorAll('#browse-results .game-tile').length")?
            .as_u64()
            .context("counting Browse tiles")
    }

    fn scroll_browse(&mut self) -> Result<Value> {
        self.evaluate("document.querySelector('#browse-results .game-tile:last-child').scrollIntoView({block: 'end'})")
    }
}

fn wait(description: &str, mut ready: impl FnMut() -> Result<bool>) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready()? {
        ensure!(
            Instant::now() < deadline,
            "timed out waiting for {description}"
        );
        thread::sleep(Duration::from_millis(45));
    }
    Ok(())
}

fn build_frontend(directory: &Path) -> Result<()> {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    fs::copy(source.join("index.html"), directory.join("index.html"))?;
    fs::copy(source.join("public/orbit.svg"), directory.join("orbit.svg"))?;
    let ratings = directory.join("ratings");
    fs::create_dir(&ratings)?;
    for badge in ["esrb-teen.svg", "metacritic.svg"] {
        fs::copy(source.join("public/ratings").join(badge), ratings.join(badge))?;
    }
    let platforms = directory.join("platforms");
    fs::create_dir(&platforms)?;
    for badge in ["ps4.svg", "ps5.svg"] {
        fs::copy(source.join("public/platforms").join(badge), platforms.join(badge))?;
    }
    let build = Command::new("deno")
        .current_dir(&source)
        .args([
            "bundle",
            "--frozen",
            "--platform",
            "browser",
            "--unstable-sloppy-imports",
            "--external=*.woff2",
            "--code-splitting",
            "--outdir",
        ])
        .arg(directory.join("assets"))
        .arg("src/main.tsx")
        .output()?;
    ensure!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    Ok(())
}

#[test]
#[ignore = "requires local Firefox; run with --ignored"]
fn details_keep_open_choices_and_artwork_through_service_and_catalogue_refreshes() -> Result<()> {
    let output = tempfile::tempdir()?;
    let directory = output.path();
    build_frontend(directory)?;
    let fixture = Fixture::start(directory.to_path_buf())?;
    fixture.set_startup(4);
    let mut browser = Browser::start(directory)?;
    browser.command(
        "browsingContext.navigate",
        json!({"context": browser.context, "url": format!("{}/?game=game-00", fixture.origin), "wait": "complete"}),
    )?;
    wait("initial game details and backdrop", || {
        Ok(browser.text(".game-detail-facts", "Fixture Studio")?
            && browser.artwork(".backdrop-layer.wide.active img", 3)?)
    })?;
    browser.click(".hub-primary")?;
    browser.focus("[data-setting='source']")?;
    browser.evaluate(
        r#"window.openGame = document.querySelector(".product");
           window.openSheet = document.querySelector(".game-sheet");
           window.detailTop = window.openGame.offsetTop;
           window.detailArt = document.querySelector(".backdrop-layer.wide.active img").currentSrc"#,
    )?;
    let details_unchanged = r#"Boolean(window.openGame && window.openSheet &&
        window.openGame === document.querySelector(".product") &&
        window.openSheet === document.querySelector(".game-sheet") &&
        window.openGame.offsetTop === window.detailTop &&
        document.activeElement === window.openSheet.querySelector("[data-setting='source']") &&
        window.detailArt === document.querySelector(".backdrop-layer.wide.active img")?.currentSrc)"#;
    fixture.set_startup(1);
    wait("restart notice", || {
        browser.text(".connection-error[role=status]", "Opening Orbit Store")
    })?;
    assert_eq!(browser.evaluate(details_unchanged)?, true);
    {
        let mut traffic = fixture.traffic.lock().unwrap();
        traffic.startup = 4;
        traffic.catalogue_revision = 1;
        traffic.fail_next_title = true;
    }
    wait("first request for the updated title", || {
        Ok(fixture.inspect(|traffic| traffic.details.len() >= 2))
    })?;
    assert!(browser.text(".game-detail-facts", "Fixture Studio")?);
    assert_eq!(browser.evaluate(details_unchanged)?, true);
    wait("title retry publishes new metadata", || {
        browser.text(".game-detail-facts", "Updated Studio")
    })?;
    assert_eq!(browser.evaluate(details_unchanged)?, true);
    assert!(browser.text("[data-setting='storage'] strong", "Drive")?);
    fixture.traffic.lock().unwrap().second_drive_free = 1_500_000_000_000;
    let polls = fixture.inspect(|traffic| traffic.system_polls);
    wait("system poll after drive space changes", || {
        Ok(fixture.inspect(|traffic| traffic.system_polls > polls))
    })?;
    browser.click("[data-setting='storage']")?;
    wait("new drive appears in the storage choices", || {
        browser.text(".game-sheet-storage", "Other drive")
    })?;
    assert!(browser.text(".game-sheet-storage [aria-pressed='true']", "Drive")?);
    browser.click(".sheet-back")?;
    browser.focus("[data-setting='source']")?;
    browser.evaluate(r#"window.openSheet = document.querySelector(".game-sheet")"#)?;
    let previous_catalogue_requests = {
        let mut traffic = fixture.traffic.lock().unwrap();
        traffic.catalogue_revision = 2;
        traffic.omit_first_game = true;
        traffic.catalogue_requests
    };
    wait("request for the catalogue without the open title", || {
        Ok(fixture.inspect(|traffic| traffic.catalogue_requests > previous_catalogue_requests))
    })?;
    wait("removed title notice", || {
        Ok(browser.evaluate(r#"[...document.querySelectorAll('.connection-error[role=status]')]
            .some(notice => notice.textContent.includes('no longer available'))"#)? == true)
    })?;
    assert_eq!(browser.evaluate(details_unchanged)?, true);
    Ok(())
}

#[test]
#[ignore = "requires local Firefox; run with --ignored"]
fn dual_platform_games_share_a_card_and_filter_download_sources() -> Result<()> {
    let output = tempfile::tempdir()?;
    let directory = output.path();
    build_frontend(directory)?;
    let fixture = Fixture::start(directory.to_path_buf())?;
    fixture.traffic.lock().unwrap().cross_platform = true;
    let mut browser = Browser::start(directory)?;
    browser.command(
        "browsingContext.navigate",
        json!({"context": browser.context, "url": fixture.origin, "wait": "complete"}),
    )?;
    wait("initial system poll", || {
        Ok(fixture.inspect(|traffic| traffic.system_polls > 0))
    })?;
    fixture.set_startup(4);
    let game = ".game-tile[data-game='game-00']";
    if let Err(error) = wait("merged Discover card", || {
        Ok(browser.evaluate(&format!("Boolean(document.querySelector({game:?}))"))? == true)
    }) {
        let body = browser.evaluate("document.body.innerText.slice(0, 500)")?;
        let requests = fixture.inspect(|traffic| (traffic.system_polls, traffic.catalogue_requests));
        anyhow::bail!("{error}: {body}, system and catalogue requests {requests:?}");
    }
    assert_eq!(browser.evaluate("document.querySelectorAll('[data-game=game-65]').length")?, 0);
    browser.click(game)?;
    wait("platform facts beside maturity rating", || {
        Ok(browser.evaluate(r#"(() => {
            const terms = [...document.querySelectorAll('.game-detail-facts dt')];
            const platforms = terms.find(term => term.textContent === 'Platforms');
            return platforms?.parentElement.previousElementSibling?.querySelector('dt')?.textContent === 'Maturity rating' &&
              platforms.nextElementSibling?.textContent === 'PS5, PS4'
        })()"#)? == true)
    })?;
    browser.click(".hub-primary")?;
    assert!(browser.text("[data-setting='platform'] strong", "PS5")?);
    assert_eq!(
        browser.evaluate("document.querySelector('[data-setting=platform]').nextElementSibling.dataset.setting")?,
        "source"
    );
    browser.click("[data-setting='source']")?;
    assert_eq!(browser.evaluate("document.querySelectorAll('.release-option').length")?, 1);
    assert!(browser.text(".release-option strong", "Fixture ordinary · PKG")?);
    assert_eq!(
        browser.evaluate("document.querySelector('.game-sheet-source .pspkg-listing')?.options.length")?,
        2
    );
    assert_eq!(
        browser.evaluate("document.querySelectorAll('.game-sheet-source .pspkg-fetch').length")?,
        0
    );
    browser.click(".sheet-back")?;
    browser.click("[data-setting='platform']")?;
    browser.click(".game-sheet-platform .sheet-choice:last-child")?;
    assert!(browser.text("[data-setting='platform'] strong", "PS4")?);
    browser.click("[data-setting='source']")?;
    assert_eq!(browser.evaluate("document.querySelectorAll('.release-option').length")?, 1);
    assert!(browser.text(".release-option strong", "Fixture PS4 · PKG")?);
    assert_eq!(
        browser.evaluate("document.querySelectorAll('.game-sheet-source .pspkg-fetch').length")?,
        0
    );
    browser.click(".release-option")?;
    assert!(browser.text("[data-setting='source'] strong", "Fixture PS4 · PKG")?);
    browser.click(".sheet-back")?;
    assert!(browser.text(".hub-actions .pspkg-fetch", "Fetch PSPKG")?);
    browser.click(".hub-actions .pspkg-fetch")?;
    wait("PS4 PSPKG listing from the PS4 game ID", || {
        Ok(fixture.inspect(|traffic| {
            traffic.pspkg == [json!({
                "action": "pspkg-links", "gameId": game_id(65), "releaseId": "pspkg-ps4-65",
                "returnToOrbit": true,
            })]
        }))
    })?;
    browser.command(
        "browsingContext.navigate",
        json!({"context": browser.context,
            "url": format!("{}/?game={}#pspkg", fixture.origin, game_id(65)), "wait": "complete"}),
    )?;
    wait("return to PS4 sources after PSPKG fetch", || {
        browser.text(".game-sheet-source .release-option strong", "Fixture PS4 · PKG")
    })?;
    browser.click(".sheet-back")?;
    browser.click(".sheet-back")?;
    browser.click(".details-back")?;
    browser.evaluate("[...document.querySelectorAll('.main-nav button')].find(b=>b.textContent.trim()==='Browse').click()")?;
    wait("merged Browse card", || Ok(browser.tiles()? > 0))?;
    assert_eq!(
        browser.evaluate("document.querySelectorAll('#browse-results [data-game=game-00]').length")?,
        1
    );
    assert_eq!(browser.evaluate("document.querySelectorAll('#browse-results [data-game=game-65]').length")?, 0);
    browser.evaluate(r#"[...document.querySelectorAll('.browse-controls .select-field')]
        .find(field => field.firstElementChild.textContent === 'Platform').querySelector('button').click()"#)?;
    browser.evaluate(r#"[...document.querySelectorAll('.select-option')]
        .find(option => option.textContent.trim().startsWith('PS4')).click()"#)?;
    wait("PS4 Browse filter retains the merged card", || Ok(browser.tiles()? == 2))?;
    browser.click("#browse-results [data-game=game-00]")?;
    wait("PS5 remains the default from PS4 Browse results", || {
        Ok(browser.evaluate("!document.querySelector('.hub-primary').disabled")? == true)
    })?;
    browser.click(".hub-primary")?;
    assert!(browser.text("[data-setting='platform'] strong", "PS5")?);
    assert!(browser.text("[data-setting='source'] strong", "Fixture ordinary · PKG")?);
    browser.click(".sheet-back")?;
    browser.click(".details-back")?;
    browser.click("#browse-results [data-game=game-01]")?;
    wait("single platform details loaded", || {
        Ok(browser.evaluate("!document.querySelector('.hub-primary').disabled")? == true)
    })?;
    browser.click(".hub-primary")?;
    assert_eq!(browser.evaluate("document.querySelectorAll('[data-setting=platform]').length")?, 0);
    assert!(browser.text("[data-setting='source'] strong", "Fixture ordinary · PKG")?);
    Ok(())
}

#[test]
#[ignore = "requires local Firefox; run with --ignored"]
fn detail_actions_keep_pspkg_editions_with_fetch() -> Result<()> {
    let output = tempfile::tempdir()?;
    let directory = output.path();
    build_frontend(directory)?;
    let fixture = Fixture::start(directory.to_path_buf())?;
    let mut browser = Browser::start(directory)?;
    browser.command(
        "script.addPreloadScript",
        json!({"functionDeclaration": "() => localStorage.setItem('orbit.language.v1', 'fr')"}),
    )?;
    browser.command(
        "browsingContext.navigate",
        json!({"context": browser.context, "url": fixture.origin, "wait": "complete"}),
    )?;
    wait("initial system poll", || {
        Ok(fixture.inspect(|traffic| traffic.system_polls > 0))
    })?;
    fixture.set_startup(4);
    let edition_game = ".game-tile[data-game='game-00']";
    let ready = wait("Discover fixture tile", || {
        Ok(browser.evaluate(&format!(
            "Boolean(document.querySelector({}))",
            json!(edition_game)
        ))? == true)
    });
    if let Err(error) = ready {
        let state = browser.evaluate("document.body.innerText.slice(0, 400)")?;
        let requests =
            fixture.inspect(|traffic| (traffic.system_polls, traffic.catalogue_requests));
        let completed = browser.evaluate(r#"performance.getEntriesByType("resource")
            .map(entry => new URL(entry.name).pathname).filter(path => path.startsWith("/api/")).join(", ")"#)?;
        anyhow::bail!(
            "{error}: {state}, system and catalogue requests {requests:?}, completed {completed}"
        );
    }
    browser.click(edition_game)?;
    wait("multi-edition action row", || {
        Ok(browser.evaluate("document.querySelector('.pspkg-listing')?.options.length")? == 2)
    })?;
    assert!(browser.text(".hub-actions .pspkg-fetch", "Récupérer les liens PSPKG")?);
    assert_eq!(
        browser.evaluate(r#"Array.from(document.querySelectorAll(".hub-actions button, .hub-actions select"), el => el.dataset.command || el.classList[el.classList.length - 1]).join(" ")"#)?,
        "hub-primary pspkg-listing pspkg-fetch favorite hub-everything details",
    );
    browser.focus(".pspkg-listing")?;
    browser.evaluate(
        r#"Object.defineProperty(navigator, "getGamepads", {configurable: true,
        value: () => [{axes: [0, 0, 0, 0],
            buttons: Array.from({length: 16}, (_, index) => ({pressed: index === 13}))}]})"#,
    )?;
    wait("D-pad selects the deluxe edition", || {
        Ok(
            browser.evaluate("document.querySelector('.pspkg-listing').value")?
                == "pspkg-ps5-0-deluxe",
        )
    })?;
    browser.evaluate("delete navigator.getGamepads")?;
    for (width, rtl) in [
        (1920, false),
        (900, false),
        (761, false),
        (320, false),
        (900, true),
        (320, true),
    ] {
        browser.command(
            "browsingContext.setViewport",
            json!({"context": browser.context, "viewport": {"width": width, "height": 780}}),
        )?;
        browser.evaluate(if rtl {
            "document.documentElement.dir = 'rtl'"
        } else {
            "document.documentElement.dir = 'ltr'"
        })?;
        assert_eq!(
            browser.evaluate(r#"(() => {
                const row = document.querySelector(".hub-actions");
                const groups = [...row.children];
                const select = row.querySelector(".pspkg-listing");
                const fetch = row.querySelector(".pspkg-fetch");
                const selectRect = select.getBoundingClientRect();
                const fetchRect = fetch.getBoundingClientRect();
                const rtl = document.documentElement.dir === "rtl";
                const style = getComputedStyle(select);
                const chevron = getComputedStyle(select.parentElement, "::after");
                const fetchStyle = getComputedStyle(fetch);
                const field = document.createElement("input");
                row.append(field);
                const fieldStyle = getComputedStyle(field);
                const themed = style.backgroundColor === fieldStyle.backgroundColor &&
                    style.borderRadius === fieldStyle.borderRadius;
                field.remove();
                const dividers = groups.reduce((total, group) => {
                    const style = getComputedStyle(group);
                    return total + parseInt(style.borderInlineStartWidth) + parseInt(style.borderInlineEndWidth) +
                        parseInt(style.borderBlockEndWidth);
                }, 0);
                const problems = [];
                if (!themed) problems.push("field styling");
                if (dividers !== 2) problems.push("divider count " + dividers);
                const inset = style.paddingInlineStart;
                if (chevron.insetInlineEnd !== inset || fetchStyle.paddingInlineStart !== inset ||
                    fetchStyle.paddingInlineEnd !== inset ||
                    parseFloat(style.paddingInlineEnd) <= parseFloat(inset) + parseFloat(chevron.inlineSize)) {
                    problems.push("PSPKG control insets");
                }
                if (innerWidth > 760) {
                    const group = fetch.parentElement;
                    const bounds = group.getBoundingClientRect();
                    const groupStyle = getComputedStyle(group);
                    const startGap = (rtl ? bounds.right - selectRect.right : selectRect.left - bounds.left) -
                        parseFloat(groupStyle.borderInlineStartWidth);
                    const endGap = (rtl ? fetchRect.left - bounds.left : bounds.right - fetchRect.right) -
                        parseFloat(groupStyle.borderInlineEndWidth);
                    const controlGap = rtl ? selectRect.left - fetchRect.right : fetchRect.left - selectRect.right;
                    if (Math.max(startGap, endGap, controlGap) - Math.min(startGap, endGap, controlGap) > 1) {
                        problems.push("PSPKG divider spacing " + JSON.stringify([startGap, controlGap, endGap]));
                    }
                }
                if (select.closest(".hub-action-group") !== fetch.parentElement ||
                    Math.abs(selectRect.height - fetchRect.height) > 2 ||
                    Math.abs((selectRect.top + selectRect.bottom) - (fetchRect.top + fetchRect.bottom)) > 2 ||
                    (rtl ? fetchRect.right > selectRect.left : selectRect.right > fetchRect.left)) {
                    problems.push("edition and Fetch geometry " + JSON.stringify([selectRect, fetchRect]));
                }
                for (const el of row.querySelectorAll("button, select")) {
                    const rect = el.getBoundingClientRect();
                    const group = el.closest(".hub-action-group").getBoundingClientRect();
                    if (rect.left < group.left - 1 || rect.right > group.right + 1 ||
                        rect.left < 0 || rect.right > innerWidth || el.scrollWidth > el.clientWidth) {
                        problems.push(el.className + " overflow " +
                            JSON.stringify([rect.left, rect.right, group.left, group.right, el.clientWidth, el.scrollWidth]));
                    }
                }
                if (document.documentElement.scrollWidth > innerWidth) problems.push("page overflow");
                return problems.join(", ");
            })()"#)?,
            "",
            "layout at {width}px with rtl={rtl}",
        );
    }

    browser.click(".hub-actions [data-command=favorite]")?;
    wait("favorite toggle", || {
        Ok(browser.evaluate("document.querySelector('.hub-actions [data-command=favorite]').getAttribute('aria-pressed')")? == "true")
    })?;
    browser.click(".hub-actions [data-command=details]")?;
    wait("About sheet", || {
        Ok(
            browser.evaluate("Boolean(document.querySelector('.game-sheet[role=dialog]'))")?
                == true,
        )
    })?;
    browser.key("\u{E00C}")?;
    browser.click(".hub-actions .pspkg-fetch")?;
    wait("fetch selected edition", || {
        Ok(fixture.inspect(|traffic| {
            traffic.pspkg
                == [json!({"action": "pspkg-links", "gameId": game_id(0),
                "releaseId": "pspkg-ps5-0-deluxe", "returnToOrbit": true})]
        }))
    })?;

    browser.click(".details-back")?;
    browser.click(".main-nav button:nth-child(2)")?;
    for (index, groups, expected_fetch) in [(1, 2, false), (2, 3, true)] {
        let selector = format!("#browse-results .game-tile[data-game='{}']", game_id(index));
        wait("Browse fixture tile", || {
            Ok(browser.evaluate(&format!(
                "Boolean(document.querySelector({}))",
                json!(selector)
            ))? == true)
        })?;
        browser.click(&selector)?;
        wait("fixture Details", || {
            browser.text("#product-title", &format!("Fixture Game {index:02}"))
        })?;
        wait("hydrated Details", || {
            Ok(fixture.inspect(|traffic| traffic.versions.contains(&game_id(index))))
        })?;
        wait("single or absent PSPKG listing", || {
            Ok(
                browser.evaluate("Boolean(document.querySelector('.hub-actions .pspkg-fetch'))")?
                    == expected_fetch,
            )
        })?;
        assert_eq!(
            browser.evaluate(
                r#"(() => {
                const groups = [...document.querySelector(".hub-actions").children];
                const dividers = groups.reduce((total, group) => {
                    const style = getComputedStyle(group);
                    return total + parseInt(style.borderInlineStartWidth) +
                        parseInt(style.borderBlockEndWidth);
                }, 0);
                return !document.querySelector(".pspkg-listing") && dividers === groups.length - 1
                    ? groups.length : -1;
            })()"#
            )?,
            groups,
        );
        browser.click(".details-back")?;
    }
    Ok(())
}

#[test]
#[ignore = "requires local Firefox; run with --ignored"]
fn browse_and_details_request_only_visible_data() -> Result<()> {
    let output = tempfile::tempdir()?;
    let directory = output.path();
    build_frontend(directory)?;
    let fixture = Fixture::start(directory.to_path_buf())?;
    let mut browser = Browser::start(directory)?;
    browser.command(
        "browsingContext.setViewport",
        json!({
            "context": browser.context, "viewport": {"width": 900, "height": 780},
        }),
    )?;
    browser.command(
        "browsingContext.navigate",
        json!({
            "context": browser.context, "url": fixture.origin, "wait": "complete",
        }),
    )?;
    wait("opening while the service is setting up", || {
        browser.text(".opening-screen h1", "Opening Orbit Store…")
    })?;
    assert!(fixture.inspect(|traffic| traffic.catalogue_requests == 0));
    let polls = fixture.inspect(|traffic| traffic.system_polls);
    fixture.set_startup(1);
    wait("catalogue verification poll", || {
        Ok(fixture.inspect(|traffic| traffic.system_polls > polls))
    })?;
    assert!(browser.text(".opening-screen h1", "Opening Orbit Store…")?);
    assert!(fixture.inspect(|traffic| traffic.catalogue_requests == 0));
    fixture.set_startup(2);
    wait("catalogue failure", || {
        browser.text(".opening-screen p", "Could not connect to the catalogue.")
    })?;
    assert_eq!(
        browser.evaluate("document.activeElement.textContent.trim()")?,
        "Try again"
    );
    browser.key("\u{E007}")?;
    wait("retry resumes opening", || {
        browser.text(".opening-screen h1", "Opening Orbit Store…")
    })?;
    assert!(fixture.inspect(|traffic| traffic.startup == 3 && traffic.catalogue_requests == 0));
    fixture.set_startup(4);
    wait("initial catalogue body request", || {
        Ok(fixture.inspect(|traffic| traffic.catalogue_requests == 1))
    })?;
    assert!(browser.text(".opening-screen h1", "Opening Orbit Store…")?);
    wait("Discover hero", || {
        browser.text(".hero h1", "Fixture Game 00")
    })?;
    let tile = ".game-tile[data-game='game-00'] .cover > img";
    let banner = ".backdrop-layer.wide.active img";
    let hints = r#"(() => {
        const hints = document.querySelector("footer .pad-hints");
        return !!hints?.querySelector("svg.pad-symbol")
            && Array.from(hints.querySelectorAll("kbd.pad-shoulder"), key => key.textContent).join(",") === "L1,R1";
    })()"#;
    wait("Latest releases cover", || {
        browser.artwork(&format!("[data-row='latest'] {tile}"), 1)
    })?;
    browser.evaluate(&format!(
        "document.querySelector({}).scrollIntoView({{block:'nearest'}})",
        json!(format!(".discover-all {tile}"))
    ))?;
    wait("All games cover", || {
        browser.artwork(&format!(".discover-all {tile}"), 1)
    })?;
    let has_card_score_without_logo = |browser: &mut Browser, row: &str| {
        let selector = format!("{row} [data-game='game-00'] .insight-score");
        Ok(browser.evaluate(&format!(
            r#"(() => {{
                const score = document.querySelector({});
                return score?.querySelector('.metacritic-score')?.textContent === "88"
                    && !score.querySelector('.metacritic-logo');
            }})()"#,
            json!(selector)
        ))? == true)
    };
    wait("Latest releases and All games scores without logos", || {
        Ok(has_card_score_without_logo(&mut browser, "[data-row='latest']")?
            && has_card_score_without_logo(&mut browser, "[data-row='all']")?)
    })?;
    assert_eq!(browser.evaluate(r#"(() => {
        return [75, 74, 50, 49, 0].every((value, index) => {
            const score = document.querySelector(`[data-row="all"] [data-game="game-0${index + 1}"] .metacritic-score`);
            const color = value >= 75 ? "rgb(0, 206, 122)" : value >= 50 ? "rgb(255, 189, 63)" : "rgb(255, 104, 116)";
            return score?.textContent === String(value) && getComputedStyle(score).backgroundColor === color;
        });
    })()"#)?, true);
    assert_eq!(
        browser.evaluate("document.querySelectorAll('[data-row=latest] .tile-title, [data-row=all] .tile-title').length")?,
        0
    );
    let covers_fit = r#"(() => {
        const covers = [...document.querySelectorAll(".game-tile .cover > img")];
        return covers.length > 0 && covers.every(img => {
            const { objectFit, objectPosition } = getComputedStyle(img);
            return objectFit === "contain" && ["0% 0%", "left top"].includes(objectPosition);
        });
    })()"#;
    assert_eq!(browser.evaluate(covers_fit)?, true);
    browser.evaluate("window.scrollTo(0, 0)")?;
    assert_eq!(
        browser.evaluate("Boolean(document.querySelector('.game-tile img[data-text-logo]'))")?,
        false
    );
    assert_eq!(browser.evaluate(hints)?, true);
    wait("Discover key art", || browser.artwork(banner, 3))?;
    assert_eq!(
        browser.evaluate(r#"(() => {
            const backdrop = document.querySelector(".discover .backdrop.game-themed");
            return backdrop && getComputedStyle(backdrop, "::after").backgroundImage.includes("70, 30, 105");
        })()"#)?,
        true
    );
    wait("Discover text logo", || {
        browser.artwork(".hero h1 img:not([hidden])", 3)
    })?;
    assert_eq!(
        browser.evaluate(
            r#"(() => {
        const eyebrow = document.querySelector(".hero-eyebrow").getBoundingClientRect();
        const logo = document.querySelector(".hero .game-title-logo").getBoundingClientRect();
        const actions = document.querySelector(".hero-actions").getBoundingClientRect();
        const topGap = logo.top - eyebrow.bottom;
        const bottomGap = actions.top - logo.bottom;
        return topGap > 0 && Math.abs(topGap - bottomGap) < 1;
    })()"#
        )?,
        true
    );
    fixture.inspect(|traffic| {
        assert!(
            traffic.details.is_empty() && traffic.metadata.is_empty() && traffic.pspkg.is_empty()
        );
        assert!(traffic.artwork.iter().all(|path| path.ends_with("/cover")
            || path == KEY_ART
            || path.ends_with("/text-logo")));
    });

    browser.click(".hero .primary")?;
    wait("pending Details", || {
        Ok(fixture.inspect(|t| t.details == [0]))
    })?;
    assert!(browser.artwork(banner, 3)?);
    browser.click(".details-back")?;
    wait("cancelled Details response", || {
        Ok(fixture.inspect(|t| t.delayed_details_finished))
    })?;
    assert!(browser.text(".hero h1", "Fixture Game 00")?);
    assert!(browser.artwork(tile, 1)?);
    browser.click(".hero .primary")?;
    wait("current game version", || {
        Ok(fixture.inspect(|traffic| traffic.versions.contains(&game_id(0))))
    })?;
    wait("Details key art", || {
        Ok(browser.artwork(banner, 3)? && fixture.inspect(|traffic| {
            traffic.artwork.iter().any(|path| path == KEY_ART)
        }))
    })?;
    assert!(fixture.inspect(|traffic| {
        traffic.details == [0]
            && !traffic.artwork.iter().any(|path| matches!(path.as_str(), DETAIL_THUMBNAIL | BACKGROUND))
    }));
    wait("Details text logo", || {
        browser.artwork("#product-title img:not([hidden])", 3)
    })?;
    assert_eq!(
        browser.evaluate("document.querySelectorAll('.game-detail-thumbnail').length")?,
        0
    );
    wait("PlayStation Store ratings", || {
        browser.text(".game-ratings", "4.75")
    })?;
    wait("linked Metacritic logo", || {
        Ok(browser.evaluate(r#"(() => {
            const logo = document.querySelector(".game-ratings a .metacritic-logo");
            return logo?.alt === "Metacritic" && logo.naturalWidth > 0 && logo.naturalWidth === logo.naturalHeight
                && logo.parentElement.href === "https://www.metacritic.com/game/fixture-game/";
        })()"#)? == true)
    })?;
    assert!(browser.text(".game-detail-facts", "Fixture Studio")?);
    wait("embedded ESRB Teen badge", || {
        Ok(browser.evaluate(r#"(() => {
            const badge = document.querySelector(".game-detail-facts .maturity-badge");
            return badge?.alt === "ESRB Teen" && badge.naturalWidth > 0
                && badge.currentSrc.endsWith("/ratings/esrb-teen.svg");
        })()"#)? == true)
    })?;
    assert!(browser.text(".game-detail-facts time", "January 1, 2025")?);
    assert_eq!(
        browser.evaluate(r#"(() => {
            const facts = [...document.querySelectorAll(".game-detail-facts dt")];
            return facts.map(fact => fact.textContent).join(", ") === "Release date, Developer, Maturity rating, Platform"
                && facts.every(fact => fact.getBoundingClientRect().top === facts[0].getBoundingClientRect().top)
                && facts[3].nextElementSibling.textContent === "PS5"
                && !document.querySelector(".hub-release");
        })()"#)?,
        true
    );
    assert_eq!(
        browser.evaluate("document.querySelectorAll('.game-preview-list li').length")?,
        2
    );
    assert_eq!(
        browser.evaluate("Boolean(document.querySelector('.game-rating-divider'))")?,
        true
    );
    assert_eq!(
        browser.evaluate(r#"getComputedStyle(document.querySelector(".backdrop"), "::after")
            .backgroundImage.includes("rgb(70, 30, 105)")"#)?,
        true
    );

    assert_eq!(
        browser.evaluate(
            "Boolean(document.querySelector('.game-pad-hints.pad-hints svg.pad-symbol'))"
        )?,
        true
    );
    fixture.inspect(|t| {
        assert_eq!(
            t.artwork.iter().filter(|path| **path == cover(0)).count(),
            1
        );
        assert_eq!(
            t.artwork
                .iter()
                .filter(|path| path.as_str() == KEY_ART)
                .count(),
            1
        );
    });
    browser.click(".hub-primary")?;
    browser.click("[data-setting=source]")?;
    wait("ordinary file", || {
        browser.text(".release-option", "fixture-1.04.pkg")
    })?;
    assert!(browser.text(".release-option", "v1.04")?);
    browser.key("\u{E00C}")?;
    browser.key("\u{E00C}")?;

    assert_eq!(
        browser.evaluate(r#"Array.from(document.querySelectorAll(".native-game button"))
            .some(button => button.textContent.trim() === "Add-ons (1)")"#)?,
        false
    );
    assert!(fixture.inspect(|t| !t.details.contains(&100)));
    browser.click(".hub-everything")?;
    wait("lazy DLC hydration", || {
        browser.text(".game-sheet-everything", "Fixture DLC")
    })?;
    browser.click(".game-sheet-everything .everything-confirm .sheet-primary")?;
    wait("Download all", || {
        Ok(fixture.inspect(|t| t.bundles.len() == 1))
    })?;
    fixture.inspect(|traffic| {
        assert_eq!(traffic.details, [0, 100]);
        assert_eq!(
            traffic.bundles[0]["items"],
            json!([{"releaseId": ORDINARY, "delivery": "direct"}, {"releaseId": DLC}])
        );
    });
    browser.key("\u{E00C}")?;
    browser.click(".details-back")?;
    browser.evaluate("[...document.querySelectorAll('.main-nav button')].find(b=>b.textContent.trim()==='Browse').click()")?;
    wait("first page metadata", || {
        Ok(fixture.inspect(|t| t.metadata.len() == 1))
    })?;
    wait("Browse Protobuf cover", || {
        browser.artwork(&format!("#browse-results {tile}"), 1)
    })?;
    assert_eq!(browser.evaluate(covers_fit)?, true);
    wait(
        "Browse Protobuf cover for a game with an unavailable wordmark",
        || {
            browser.artwork(
                "#browse-results .game-tile[data-game='game-01'] .cover > img",
                1,
            )
        },
    )?;
    assert_eq!(browser.evaluate(hints)?, true);
    assert_eq!(
        browser
            .evaluate("Boolean(document.querySelector('#browse-results img[data-text-logo]'))")?,
        false
    );
    assert!(fixture.inspect(|t| {
        !t.artwork
            .iter()
            .any(|path| path == "/api/v1/art/game-01/text-logo")
    }));
    let first = "#browse-results [data-game='game-00']";
    let second = "#browse-results [data-game='game-01']";
    wait("Browse score without logo", || has_card_score_without_logo(&mut browser, "#browse-results"))?;
    assert_eq!(browser.evaluate(r#"(() => {
        return Array.from(document.querySelectorAll('.browse [role="combobox"]')).some(select =>
            document.getElementById(select.getAttribute('aria-labelledby'))
                ?.querySelector('img[alt="Metacritic"]')?.naturalWidth > 0);
    })()"#)?, true);
    assert_eq!(
        browser.evaluate("document.querySelectorAll('#browse-results :is(.tile-title, .tile-platform)').length")?,
        0
    );
    let hover_caption = r#"(() => [...document.querySelectorAll('#browse-results .game-card-hover')]
        .filter(card => getComputedStyle(card).opacity === "1")
        .map(card => {
            const badge = card.querySelector(".game-card-platforms img");
            const title = card.querySelector(".game-card-hover-title");
            const valid = badge?.naturalWidth > 0
                && badge.currentSrc.endsWith("/platforms/" + badge.alt.toLowerCase() + ".svg")
                && badge.getBoundingClientRect().width < card.getBoundingClientRect().width
                && badge.getBoundingClientRect().bottom <= title.getBoundingClientRect().top;
            return card.closest("button").dataset.game + ":" + (valid ? badge.alt : "");
        })
        .join(","))()"#;
    browser.focus(first)?;
    browser.hover(&format!("{second} .cover"))?;
    wait(
        "PS4 hover follows the mouse instead of keyboard focus",
        || Ok(browser.evaluate(hover_caption)? == "game-01:PS4"),
    )?;
    assert_eq!(
        browser.evaluate("document.activeElement.dataset.game")?,
        "game-00"
    );
    browser.hover(&format!("{first} .cover"))?;
    wait("PS5 hover moves to the new card", || {
        Ok(browser.evaluate(hover_caption)? == "game-00:PS5")
    })?;
    browser.move_mouse(0, 0)?;
    wait("no hover when the pointer leaves the cards", || {
        Ok(browser.evaluate(hover_caption)? == "")
    })?;
    assert_eq!(browser.tiles()?, 32);
    browser.scroll_browse()?;
    wait("second page request", || {
        Ok(fixture.inspect(|t| t.metadata.len() == 2))
    })?;
    assert_eq!(browser.tiles()?, 64);
    browser.scroll_browse()?;
    wait("last page request", || {
        Ok(fixture.inspect(|t| t.metadata.len() == 3))
    })?;
    assert_eq!(browser.tiles()?, 65);
    assert!(fixture.inspect(|t| t.delayed_page_finished));

    browser.click("#browse-results .game-tile:last-child")?;
    wait("PSPKG-only game", || {
        browser.text(".pspkg-fetch", "Fetch PSPKG")
    })?;
    wait("Details banner fallback", || browser.artwork(banner, 3))?;
    assert!(browser.text("#product-title", "Fixture Game 64")?);
    assert_eq!(
        browser.evaluate("Boolean(document.querySelector('#product-title img'))")?,
        false
    );
    assert!(fixture.inspect(|t| t.pspkg.is_empty()));
    assert_eq!(
        browser.evaluate("document.querySelector('.hub-primary').disabled")?,
        true
    );
    browser.click(".pspkg-fetch")?;
    wait("explicit PSPKG click", || {
        Ok(fixture.inspect(|t| t.pspkg.len() == 1))
    })?;
    browser.click(".details-back")?;
    wait("retried last batch metadata", || {
        Ok(fixture.inspect(|t| t.metadata.len() == 4))
    })?;
    assert_eq!(browser.tiles()?, 65);
    assert!(fixture.inspect(|t| t.failed_page && t.metadata.len() == 4));
    browser.focus(".search-field input")?;
    for character in "Fixture Game 03".chars() {
        browser.key(&character.to_string())?;
    }
    wait("filtered game with cached metadata", || Ok(browser.tiles()? == 1))?;
    fixture.inspect(|traffic| {
        let ids = |range: std::ops::Range<usize>| range.map(anchor).collect::<Vec<_>>();
        assert_eq!(
            traffic.metadata,
            [ids(0..32), ids(32..64), ids(64..65), ids(64..65)]
        );
        assert!(traffic.metadata.iter().all(|ids| ids.len() <= 32));
        assert_eq!(
            traffic.pspkg,
            [json!({"action": "pspkg-links", "gameId": game_id(64),
            "releaseId": "pspkg-ps5-64", "returnToOrbit": true})]
        );
    });
    browser.click(".reset-filters")?;
    wait("unfiltered first batch", || Ok(browser.tiles()? == 32))?;
    browser.evaluate(
        "[...document.querySelectorAll('.browse-controls [role=combobox]')].find(b=>b.previousElementSibling.textContent.trim()==='Sort by').click()",
    )?;
    browser.evaluate(
        "[...document.querySelectorAll('[role=option]')].find(b=>b.textContent.trim()==='Title Z–A').click()",
    )?;
    wait("sort resets to the first reordered page", || {
        Ok(browser.evaluate("document.querySelector('#browse-results .game-tile').dataset.game")?
            == "game-64")
    })?;
    assert_eq!(browser.tiles()?, 32);
    assert_eq!(
        browser.evaluate("document.querySelector('#browse-results .game-tile').dataset.game")?,
        "game-64"
    );
    browser.scroll_browse()?;
    wait("scroll appends another reordered page", || Ok(browser.tiles()? == 64))?;
    browser.click("#browse-results .game-tile[data-game='game-01']")?;
    wait("Unavailable logo fallback", || {
        Ok(fixture.inspect(|t| {
            t.artwork
                .iter()
                .any(|path| path == "/api/v1/art/game-01/text-logo")
        }))
    })?;
    assert!(fixture.inspect(|traffic| traffic.metadata.len() == 4));
    assert!(browser.text("#product-title", "Fixture Game 01")?);
    assert_eq!(
        browser.evaluate("Boolean(document.querySelector('#product-title img'))")?,
        false
    );
    wait("wide fallback for a decoded square thumbnail", || {
        browser.artwork(banner, 3)
    })?;
    assert!(fixture.inspect(|t| t.artwork.iter().any(|path| path == SQUARE_THUMBNAIL)));
    browser.click(".details-back")?;
    let franchise_trigger = r#"[...document.querySelectorAll('.browse-controls [role=combobox]')].find(button => button.previousElementSibling.textContent.trim() === 'Franchise')"#;
    assert_eq!(
        browser.evaluate(&format!("{franchise_trigger}.textContent.trim()"))?,
        "All franchises"
    );
    assert_eq!(
        browser.evaluate("Array.from(document.querySelectorAll('.browse-controls .select-field > span')).some(label => label.textContent === 'Source')")?,
        false
    );
    browser.evaluate(&format!(
        "{franchise_trigger}.scrollIntoView({{block: 'center'}})"
    ))?;
    browser.evaluate(&format!("{franchise_trigger}.click()"))?;
    wait("franchise choice and count", || {
        browser.text(".select-menu", "Fixture Franchise (2)")
    })?;
    browser.evaluate(
        "Array.from(document.querySelectorAll('[role=option]')).find(option => option.textContent.trim() === 'Fixture Franchise (2)').click()",
    )?;
    wait("two games in the selected franchise", || {
        Ok(browser.tiles()? == 2)
    })?;
    browser.evaluate(&format!("{franchise_trigger}.click()"))?;
    browser.evaluate(
        "Array.from(document.querySelectorAll('[role=option]')).find(option => option.textContent.trim() === 'All franchises (65)').click()",
    )?;
    wait("all franchises restored", || Ok(browser.tiles()? >= 32))?;
    browser.click(".main-nav button:nth-child(3)")?;
    assert_eq!(browser.evaluate(hints)?, true);
    browser.evaluate("[...document.querySelectorAll('.main-nav button')].find(b=>b.textContent.includes('Downloads')).click()")?;
    assert_eq!(browser.evaluate(hints)?, true);
    wait("saved package artwork", || {
        browser.artwork("[data-job='archived-job'] img", 1)
    })?;
    wait("old edition artwork", || {
        browser.artwork("[data-job='retired-game-job'] img", 1)
    })?;
    assert!(fixture.inspect(|t| t.artwork.contains(&cover(63))));
    assert!(fixture.inspect(|t| {
        !t.artwork
            .iter()
            .any(|path| path.contains("retired-game-id"))
    }));
    Ok(())
}

#[test]
#[ignore = "requires local Firefox; run with --ignored"]
fn storefront_stays_mounted_when_background_refresh_fails() -> Result<()> {
    let output = tempfile::tempdir()?;
    let directory = output.path();
    build_frontend(directory)?;
    let fixture = Fixture::start(directory.to_path_buf())?;
    fixture.set_startup(4);
    let mut browser = Browser::start(directory)?;
    browser.command(
        "browsingContext.navigate",
        json!({"context": browser.context, "url": fixture.origin, "wait": "complete"}),
    )?;
    wait("Discover ready", || browser.text(".hero h1", "Fixture Game 00"))?;
    browser.evaluate("window.discoverHero = document.querySelector('.hero h1')")?;
    {
        let mut traffic = fixture.traffic.lock().unwrap();
        traffic.remote_generation += 1;
        traffic.favorites.push(game_id(0));
    }
    wait("activity poll sees favorite", || {
        Ok(browser.evaluate("document.querySelector('.hero-favorite').getAttribute('aria-pressed')")? == "true")
    })?;
    assert_eq!(fixture.inspect(|traffic| traffic.catalogue_requests), 1);
    fixture.set_startup(0);
    wait("service restarting", || {
        browser.text(".storefront-notices [role=status].connection-error", "Opening Orbit Store…")
    })?;
    assert_eq!(browser.evaluate("window.discoverHero === document.querySelector('.hero h1')")?, true);
    fixture.set_startup(2);
    wait("catalogue startup error", || {
        browser.text(".storefront-notices [role=status].connection-error", "Could not connect to the catalogue.")
    })?;
    assert_eq!(browser.evaluate("window.discoverHero === document.querySelector('.hero h1')")?, true);
    fixture.set_startup(4);
    wait("service recovered", || {
        Ok(browser.evaluate("!document.querySelector('.connection-error')")? == true)
    })?;

    browser.evaluate("[...document.querySelectorAll('.main-nav button')].find(b => b.textContent.trim() === 'Browse').click()")?;
    browser.focus(".search-field input")?;
    for character in "Fixture Game 0".chars() {
        browser.key(&character.to_string())?;
    }
    wait("filtered results", || Ok(browser.tiles()? == 10))?;
    browser.focus("#browse-results [data-game='game-07']")?;
    browser.evaluate(r#"(() => {
        window.selectedTile = document.activeElement;
        window.browseGrid = document.querySelector('#browse-results');
        window.gridTop = window.browseGrid.getBoundingClientRect().top;
        window.browseInput = document.querySelector('.search-field input');
    })()"#)?;
    {
        let mut traffic = fixture.traffic.lock().unwrap();
        traffic.catalogue_revision += 1;
        traffic.catalogue_unavailable = true;
        traffic.omit_first_game = true;
        traffic.favorites.push(game_id(7));
    }
    wait("live favorite during catalogue failure", || {
        Ok(browser.evaluate("Boolean(window.selectedTile.querySelector('.tile-favorite'))")? == true)
    })?;
    assert_eq!(browser.tiles()?, 10);
    assert_eq!(browser.evaluate(r#"document.activeElement === window.selectedTile
        && document.querySelector('#browse-results') === window.browseGrid
        && window.browseGrid.getBoundingClientRect().top === window.gridTop
        && window.browseInput.value === "Fixture Game 0""#)?, true);
    fixture.traffic.lock().unwrap().catalogue_unavailable = false;
    wait("new catalogue applied automatically", || Ok(browser.tiles()? == 9))?;
    assert_eq!(browser.evaluate(r#"document.activeElement === window.selectedTile
        && document.querySelector('#browse-results') === window.browseGrid
        && window.browseInput.value === "Fixture Game 0""#)?, true);
    Ok(())
}

#[test]
#[ignore = "requires local Firefox; run with --ignored"]
fn browse_retries_metadata_without_leaving_the_page() -> Result<()> {
    let output = tempfile::tempdir()?;
    let directory = output.path();
    build_frontend(directory)?;
    let fixture = Fixture::start(directory.to_path_buf())?;
    fixture.set_startup(4);
    let mut browser = Browser::start(directory)?;
    browser.command(
        "browsingContext.navigate",
        json!({"context": browser.context, "url": fixture.origin, "wait": "complete"}),
    )?;
    wait("Discover ready", || browser.text(".hero h1", "Fixture Game 00"))?;
    browser.evaluate("[...document.querySelectorAll('.main-nav button')].find(b => b.textContent.trim() === 'Browse').click()")?;
    browser.focus(".search-field input")?;
    // Emulate a paste so an intermediate search cannot preload game 64.
    browser.evaluate(r#"(() => {
        const input = document.querySelector(".search-field input");
        const setValue = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value").set;
        setValue.call(input, "Fixture Game 64");
        input.dispatchEvent(new Event("input", { bubbles: true }));
    })()"#)?;
    wait("metadata initially failed", || Ok(fixture.inspect(|traffic| traffic.failed_page)))?;
    wait("metadata recovered", || {
        browser.text("#browse-results .game-tile .metacritic-score", "88")
    })?;
    assert_eq!(browser.tiles()?, 1);
    assert_eq!(browser.evaluate("document.activeElement.value")?, "Fixture Game 64");
    assert_eq!(fixture.inspect(|traffic| traffic.metadata.iter().filter(|ids| ids[0] == anchor(64)).count()), 2);
    Ok(())
}

#[test]
#[ignore = "requires local Firefox; run with --ignored"]
fn ps5_catalogue_releases_distant_covers_after_scrolling() -> Result<()> {
    let output = tempfile::tempdir()?;
    let directory = output.path();
    build_frontend(directory)?;
    let fixture = Fixture::start(directory.to_path_buf())?;
    fixture.set_startup(4);
    fixture.traffic.lock().unwrap().console_browser = true;
    let mut browser = Browser::start(directory)?;
    browser.command(
        "browsingContext.setViewport",
        json!({"context": browser.context, "viewport": {"width": 900, "height": 620}}),
    )?;
    browser.command(
        "browsingContext.navigate",
        json!({"context": browser.context, "url": fixture.origin, "wait": "complete"}),
    )?;
    wait("PS5 Discover", || {
        browser.text(".console-browser .hero h1", "Fixture Game 00")
    })?;
    let cover = ".discover-grid [data-game='game-07'] .cover > img";
    browser.evaluate(&format!("document.querySelector({}).scrollIntoView()", json!(cover)))?;
    wait("nearby cover loads", || browser.artwork(cover, 1))?;
    browser.evaluate(r#"(() => {
        const grid = document.querySelector(".discover-grid");
        grid.style.rowGap = "42rem";
        grid.lastElementChild.scrollIntoView();
    })()"#)?;
    wait("distant cover releases its image", || {
        Ok(browser.evaluate(&format!("!document.querySelector({}).hasAttribute('src')", json!(cover)))? == true)
    })?;
    browser.evaluate(&format!("document.querySelector({}).scrollIntoView()", json!(cover)))?;
    wait("returning to the cover restores it", || browser.artwork(cover, 1))?;
    Ok(())
}

#[test]
#[ignore = "requires local Firefox; run with --ignored"]
fn catalogue_covers_stay_loaded_outside_the_viewport() -> Result<()> {
    let output = tempfile::tempdir()?;
    let directory = output.path();
    build_frontend(directory)?;
    let fixture = Fixture::start(directory.to_path_buf())?;
    fixture.set_startup(4);
    let mut browser = Browser::start(directory)?;
    browser.command(
        "browsingContext.setViewport",
        json!({
            "context": browser.context, "viewport": {"width": 900, "height": 620},
        }),
    )?;
    browser.command(
        "browsingContext.navigate",
        json!({"context": browser.context, "url": fixture.origin, "wait": "complete"}),
    )?;
    for grid in [".discover-grid", "#browse-results"] {
        if grid == "#browse-results" {
            browser.evaluate("[...document.querySelectorAll('.main-nav button')].find(b=>b.textContent.trim()==='Browse').click()")?;
        }
        let cover = format!("{grid} [data-game='game-07'] .cover > img");
        let ready = wait(grid, || {
            Ok(browser.evaluate(&format!("Boolean(document.querySelector({}))", json!(cover)))? == true)
        });
        if let Err(error) = ready {
            let state = browser.evaluate(r#"({
                text: document.body.innerText.slice(0, 300),
                tiles: Array.from(document.querySelectorAll(".discover-grid .game-tile"), tile => tile.dataset.game),
            })"#)?;
            let requests = fixture.inspect(|traffic| (traffic.system_polls, traffic.catalogue_requests));
            anyhow::bail!("{error}: {state}, system and catalogue requests {requests:?}");
        }
        browser.evaluate(&format!(
            "document.querySelector({}).scrollIntoView({{block: 'center', behavior: 'instant'}})",
            json!(cover)
        ))?;
        wait("catalogue cover", || browser.artwork(&cover, 1))?;
        let base = browser.evaluate(&format!("document.querySelector({}).src", json!(cover)))?;
        browser.evaluate(&format!(
            "document.querySelector({}).scrollIntoView({{block: 'end', behavior: 'instant'}})",
            json!(format!("{grid} .game-tile:last-child"))
        ))?;
        wait("cover outside the viewport", || Ok(browser.evaluate(&format!(
            "document.querySelector({}).getBoundingClientRect().bottom < -180", json!(cover),
        ))? == true))?;
        assert_eq!(browser.evaluate(&format!(
            "(() => {{ const image = document.querySelector({}); return image.naturalWidth === 1 && image.src === {}; }})()",
            json!(cover), base
        ))?, true, "{grid} unloaded artwork after it left the viewport");
        browser.evaluate(&format!(
            "(() => {{ const image = document.querySelector({}); window.catalogueCover = image; const tile = image.closest('button'); tile.scrollIntoView({{block: 'center', behavior: 'instant'}}); tile.focus({{preventScroll: true}}); tile.click(); }})()",
            json!(cover)
        ))?;
        wait("game details", || Ok(browser.evaluate("Boolean(document.querySelector('.details-back'))")? == true))?;
        assert_eq!(browser.evaluate(&format!(
            "(() => {{ const image = document.querySelector({}); return image === window.catalogueCover && image.src === {} && image.getClientRects().length === 0; }})()",
            json!(cover), base
        ))?, true, "{grid} should stay mounted behind Details");
        browser.click(".details-back")?;
        assert_eq!(browser.evaluate(&format!(
            "(() => {{ const image = document.querySelector({}); return image === window.catalogueCover && image.src === {} && image.naturalWidth === 1 && image.closest('button') === document.activeElement; }})()",
            json!(cover), base
        ))?, true, "{grid} replaced the loaded artwork or lost focus on return");
    }
    Ok(())
}

fn check_legacy_backdrop_stacking(browser: &mut Browser) -> Result<()> {
    let backdrop_sample = |browser: &mut Browser| {
        let clip = json!({"type": "box", "x": 1280, "y": 130, "width": 8, "height": 8});
        browser.command(
            "browsingContext.captureScreenshot",
            json!({"context": browser.context, "origin": "viewport", "clip": clip}),
        )
    };
    let visible = backdrop_sample(browser)?;
    browser.evaluate("document.querySelector('.app').style.isolation = 'auto'")?;
    let hidden = backdrop_sample(browser)?;
    assert_ne!(visible["data"], hidden["data"], "art should be covered without a stacking context");

    // Firefox supports isolation. Apply the real fallback rule to emulate PS5 WebKit.
    browser.evaluate(r#"(() => {
        const fallback = [...document.styleSheets].flatMap(sheet => [...sheet.cssRules])
            .find(rule => rule instanceof CSSSupportsRule
                && rule.conditionText.replace(/\s/g, "") === "not(isolation:isolate)");
        const style = document.createElement("style");
        style.id = "legacy-backdrop-fallback";
        style.textContent = [...fallback.cssRules].map(rule => rule.cssText).join("\n");
        document.head.append(style);
    })()"#)?;
    assert_eq!(visible["data"], backdrop_sample(browser)?["data"], "fallback should restore the art");
    browser.evaluate(r#"(() => {
        document.querySelector(".app").style.removeProperty("isolation");
        document.getElementById("legacy-backdrop-fallback").remove();
    })()"#)?;
    Ok(())
}

#[test]
#[ignore = "requires local Firefox; run with --ignored"]
fn bundled_key_art_displays_in_discover_and_details_and_falls_back_on_error() -> Result<()> {
    let output = tempfile::tempdir()?;
    let directory = output.path();
    build_frontend(directory)?;
    fs::create_dir(directory.join("game-art"))?;
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../public");
    for asset in [BUNDLED_DESKTOP, BUNDLED_MOBILE] {
        let path = asset.trim_start_matches('/');
        fs::copy(source.join(path), directory.join(path))?;
    }
    let fixture = Fixture::start(directory.to_path_buf())?;
    {
        let mut traffic = fixture.traffic.lock().unwrap();
        traffic.startup = 4;
        traffic.bundled_key_art = true;
        traffic.console_browser = true;
    }
    let mut browser = Browser::start(directory)?;
    for (viewport, asset, width) in [(1600, BUNDLED_DESKTOP, 1600), (700, BUNDLED_MOBILE, 800)] {
        browser.command(
            "browsingContext.setViewport",
            json!({"context": browser.context, "viewport": {"width": viewport, "height": 900}}),
        )?;
        browser.command(
            "browsingContext.navigate",
            json!({"context": browser.context, "url": fixture.origin, "wait": "complete"}),
        )?;
        for screen in ["discover", "details"] {
            let selector = format!(".screen-{screen} .backdrop-layer.wide.active picture img");
            wait(&format!("bundled {screen} key art at {viewport}px"), || {
                Ok(browser.evaluate(&format!(
                    "(() => {{ const image = document.querySelector({}); return image?.naturalWidth === {} && image.currentSrc.endsWith({}); }})()",
                    json!(selector), width, json!(asset)
                ))? == true)
            })?;
            if viewport == 1600 {
                check_legacy_backdrop_stacking(&mut browser)?;
            }
            if screen == "discover" {
                browser.click(".hero .primary")?;
            }
        }
    }
    fixture.traffic.lock().unwrap().failed_artwork = vec![BUNDLED_MOBILE];
    browser.command(
        "browsingContext.navigate",
        json!({"context": browser.context, "url": fixture.origin, "wait": "complete"}),
    )?;
    wait("catalogue fallback in Discover", || {
        browser.artwork(".screen-discover .backdrop-layer.wide.active img", 3)
    })?;
    browser.click(".hero .primary")?;
    wait("catalogue fallback in Details", || {
        browser.artwork(".screen-details .backdrop-layer.wide.active img", 3)
    })?;
    Ok(())
}

#[test]
#[ignore = "requires local Firefox; run with --ignored"]
fn details_try_both_key_art_routes_before_background() -> Result<()> {
    let output = tempfile::tempdir()?;
    let directory = output.path();
    build_frontend(directory)?;
    let fixture = Fixture::start(directory.to_path_buf())?;
    fixture.set_startup(4);
    let mut browser = Browser::start(directory)?;
    for (failed_artwork, expected, width) in [
        (vec![KEY_ART], vec![KEY_ART, DETAIL_THUMBNAIL], 4),
        (
            vec![KEY_ART, DETAIL_THUMBNAIL],
            vec![KEY_ART, DETAIL_THUMBNAIL, BACKGROUND],
            5,
        ),
    ] {
        {
            let mut traffic = fixture.traffic.lock().unwrap();
            traffic.artwork.clear();
            traffic.failed_artwork = failed_artwork;
        }
        browser.command(
            "browsingContext.navigate",
            json!({"context": browser.context, "url": fixture.origin, "wait": "complete"}),
        )?;
        wait("Discover game", || browser.text(".hero h1", "Fixture Game 00"))?;
        browser.click(".hero .primary")?;
        wait("Details backdrop artwork", || {
            browser.artwork(".screen-details .backdrop-layer.wide.active img", width)
        })?;
        fixture.inspect(|traffic| {
            let detail: Vec<_> = traffic.artwork.iter()
                .map(String::as_str)
                .filter(|path| matches!(*path, KEY_ART | DETAIL_THUMBNAIL | BACKGROUND))
                .collect();
            assert_eq!(detail, expected);
        });
    }
    Ok(())
}

#[test]
#[ignore = "requires local Firefox; run with --ignored"]
fn game_preview_gallery_navigation_and_dismissal() -> Result<()> {
    let output = tempfile::tempdir()?;
    let directory = output.path();
    build_frontend(directory)?;
    let fixture = Fixture::start(directory.to_path_buf())?;
    let mut browser = Browser::start(directory)?;
    browser.command(
        "browsingContext.setViewport",
        json!({"context": browser.context, "viewport": {"width": 1600, "height": 1000}}),
    )?;
    browser.command(
        "browsingContext.navigate",
        json!({"context": browser.context, "url": fixture.origin, "wait": "complete"}),
    )?;
    wait("initial system poll", || {
        Ok(fixture.inspect(|traffic| traffic.system_polls > 0))
    })?;
    fixture.set_startup(4);
    let game = ".game-tile[data-game='game-00']";
    wait("Discover fixture tile", || {
        Ok(browser.evaluate(&format!("Boolean(document.querySelector({}))", json!(game)))? == true)
    })?;
    browser.click(game)?;
    wait("game detail thumbnails", || {
        Ok(browser.evaluate("document.querySelectorAll('.game-preview-list button').length")? == 2)
    })?;
    let thumbnail_layout = browser.evaluate(
        r#"(() => {
            const strip = document.querySelector(".game-preview-list");
            const [first, last] = strip.children;
            const rem = parseFloat(getComputedStyle(document.documentElement).fontSize);
            const thumbnailWidth = first.getBoundingClientRect().width;
            strip.style.inlineSize = "13rem";
            const box = strip.getBoundingClientRect();
            const leftInset = first.getBoundingClientRect().left - box.left;
            strip.scrollLeft = strip.scrollWidth;
            const lastBox = last.getBoundingClientRect();
            const insets = [leftInset, box.right - lastBox.right, box.bottom - lastBox.bottom];
            strip.removeAttribute("style");
            strip.scrollLeft = 0;
            return JSON.stringify([thumbnailWidth, ...insets].map(value => value / rem));
        })()"#,
    )?;
    let [width, left, right, bottom]: [f64; 4] =
        serde_json::from_str(thumbnail_layout.as_str().context("thumbnail strip layout")?)?;
    assert!(
        width <= 9.05 && left >= 0.7 && right >= 0.7 && bottom >= 0.95,
        "thumbnail strip dimensions in rem {thumbnail_layout}"
    );
    assert!(fixture.inspect(|traffic| !traffic.artwork.iter().any(|path| FULL_PREVIEWS.contains(&path.as_str()))));
    let second_preview = ".game-preview-list li:nth-child(2) button";
    let expanded = ".game-preview-expanded";
    let gallery = ".game-preview-gallery";
    browser.evaluate(&format!(
        r#"(() => {{
            const fetchArtwork = window.fetch;
            const fullPreview = new Promise(resolve => {{ window.releaseFullPreview = resolve; }});
            window.fetch = async (input, options) => {{
                if (new URL(input, location.href).pathname === {}) await fullPreview;
                return fetchArtwork(input, options);
            }};
            document.querySelector('.screen-details').style.paddingBottom = '80vh';
        }})()"#,
        json!(FULL_PREVIEWS[1]),
    ))?;
    browser.hover(second_preview)?;
    let details_layout = r#"JSON.stringify([
        window.scrollX, window.scrollY, document.querySelector('.screen-details').offsetWidth,
    ])"#;
    let before = browser.evaluate(details_layout)?;
    assert!(browser.evaluate("window.scrollY > 0")? == true);
    browser.press_mouse()?;
    wait("the expanded thumbnail while the full preview loads", || {
        Ok(browser.evaluate(r#"(() => {
            const image = document.querySelector(".game-preview-placeholder[alt='Preview 2']");
            return image?.naturalWidth === 3 && getComputedStyle(image).visibility === 'visible';
        })()"#)? == true)
    })?;
    assert_eq!(browser.evaluate(details_layout)?, before);
    assert_eq!(
        browser.evaluate("getComputedStyle(document.querySelector('.game-preview-scrim')).backdropFilter")?,
        "none"
    );
    browser.evaluate("window.releaseFullPreview()")?;
    wait("expanding the selected preview", || {
        browser.artwork(".game-preview-expanded[alt='Preview 2']", 3)
    })?;
    assert!(fixture.inspect(|traffic| traffic.artwork.iter().any(|path| path == FULL_PREVIEWS[1])));
    let fills_viewer = r#"(() => {
        const image = document.querySelector(".game-preview-expanded");
        const box = image.getBoundingClientRect();
        const controls = document.querySelector(".game-preview-controls").getBoundingClientRect();
        const close = document.querySelector(".game-preview-gallery .close").getBoundingClientRect();
        const minimumGap = parseFloat(getComputedStyle(document.documentElement).fontSize) * 1.2;
        return getComputedStyle(image).visibility === 'visible'
            && box.width > innerWidth * 0.74 && box.width <= innerWidth
            && Math.abs(box.width - box.height * image.naturalWidth / image.naturalHeight) < 1
            && box.top - close.bottom >= minimumGap
            && controls.top - box.bottom >= minimumGap
            && controls.bottom <= innerHeight;
    })()"#;
    wait("the large preview fits between the controls", || {
        Ok(browser.evaluate(fills_viewer)? == true)
    })?;
    assert_eq!(
        browser.evaluate("document.querySelector('.game-preview-placeholder') === null")?,
        true
    );
    assert_eq!(browser.evaluate(details_layout)?, before);
    browser.command(
        "browsingContext.setViewport",
        json!({"context": browser.context, "viewport": {"width": 390, "height": 540}}),
    )?;
    wait("the preview fits a narrow viewport", || {
        Ok(browser.evaluate(fills_viewer)? == true)
    })?;
    browser.command(
        "browsingContext.setViewport",
        json!({"context": browser.context, "viewport": {"width": 1600, "height": 1000}}),
    )?;
    browser.hover(".game-preview-controls [aria-label='Previous']")?;
    browser.press_mouse()?;
    wait("previous preview", || {
        browser.artwork(".game-preview-expanded[alt='Preview 1']", 3)
    })?;
    browser.hover(".game-preview-controls [aria-label='Next']")?;
    browser.press_mouse()?;
    wait("next preview", || {
        browser.artwork(".game-preview-expanded[alt='Preview 2']", 3)
    })?;
    browser.hover(expanded)?;
    browser.press_mouse()?;
    assert!(browser.artwork(expanded, 3)?);
    browser.hover(".game-preview-gallery .close")?;
    browser.press_mouse()?;
    wait("closing the preview and restoring thumbnail focus", || {
        Ok(browser.evaluate(&format!(
            "!document.querySelector({}) && document.activeElement.matches({})",
            json!(gallery), json!(second_preview)
        ))? == true)
    })?;
    browser.hover(second_preview)?;
    browser.press_mouse()?;
    assert_eq!(
        browser.evaluate("document.elementFromPoint(24, 24).matches('.game-preview-scrim')")?,
        true
    );
    browser.move_mouse(24, 24)?;
    browser.press_mouse()?;
    assert_eq!(
        browser.evaluate("Boolean(document.querySelector('.game-preview-gallery'))")?,
        false
    );
    Ok(())
}
