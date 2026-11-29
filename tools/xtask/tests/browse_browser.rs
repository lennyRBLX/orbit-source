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

const NEXT: &str = ".browse-pagination button:last-child";
const PREVIOUS: &str = ".browse-pagination button:first-child";
const THUMBNAIL: &str = "/api/v1/art/game-00/thumbnail";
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
        "catalogueOnly": true, "downloadCount": usize::from(index != 64), "pspkgIndexCount": 1,
        "downloadFormats": if index == 64 { vec![] } else { vec!["PKG"] },
        "downloadSources": if index == 64 { vec![] } else { vec!["remote"] },
        "sourceId": "remote", "format": "Unknown",
    });
    if index == 100 {
        row["gameId"] = json!("fixture-dlc");
        row["title"] = json!("Fixture DLC");
        row["titleId"] = json!("PPSA10000");
        row["addonId"] = row["gameId"].clone();
        row["addonType"] = json!("content-pack");
        row["baseGameId"] = json!(game_id(0));
        row["baseGameTitle"] = json!("Fixture Game 00");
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
    row
}

#[derive(Default)]
struct Traffic {
    metadata: Vec<Vec<String>>,
    details: Vec<usize>,
    artwork: Vec<String>,
    pspkg: Vec<Value>,
    bundles: Vec<Value>,
    delayed_details_finished: bool,
    delayed_page_finished: bool,
    failed_page: bool,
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
            "/api/v1/system" => json!({
                "version": "fixture", "instanceId": "browser-test", "paired": true,
                "platform": "fixture", "catalogueRevision": 1, "remoteGeneration": 1,
                "queueWritable": true, "bundleProtocol": 1,
            }),
            "/api/v1/catalog" => json!((0..65).map(catalogue_row).collect::<Vec<_>>()),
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
                let first = {
                    let mut state = traces.lock().unwrap();
                    state.details.push(index);
                    state.details.len() == 1
                };
                if first {
                    thread::sleep(Duration::from_millis(450));
                    traces.lock().unwrap().delayed_details_finished = true;
                }
                json!({
                    "releases": if index == 64 { vec![] } else { vec![release(index)] },
                    "pspkgIndexed": index != 100,
                    "pspkg": if index == 100 { vec![] } else { vec![json!({
                        "id": format!("pspkg-ps5-{index}"), "title": format!("Fixture PSPKG {index}"), "titleIdMatch": true,
                    })] },
                    "thumbnailUrls": if index == 0 { vec![THUMBNAIL] } else { vec![] },
                })
            }
            "/api/v1/game-version" => json!({"version": "2.13", "titleId": "PPSA10000"}),
            "/api/v1/browser" => {
                if request.method() == &Method::Post {
                    let body: Value = serde_json::from_reader(request.as_reader())?;
                    if body["action"] == "pspkg-links" {
                        traces.lock().unwrap().pspkg.push(body);
                    }
                }
                json!({"available": true, "active": false})
            }
            "/api/v1/bundles" => {
                if request.method() == &Method::Post {
                    let body: Value = serde_json::from_reader(request.as_reader())?;
                    traces.lock().unwrap().bundles.push(body);
                }
                json!({"id": "", "state": "idle", "items": [], "message": ""})
            }
            "/api/v1/storage" => json!([{"id": "drive", "label": "Drive", "path": "/drive",
                "freeBytes": 1e12, "totalBytes": 2e12, "projectedFreeBytes": 1e12, "pendingBytes": 0}]),
            "/api/v1/downloads" | "/api/v1/favorites" | "/api/v1/filters" => json!([]),
            path if path.starts_with("/api/v1/art/") => {
                use base64::{Engine, engine::general_purpose::STANDARD};
                let png = STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO5Zp/MAAAAASUVORK5CYII=")?;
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
                    let _ =
                        request.respond(Response::from_file(file).with_header(
                            Header::from_bytes("Content-Type", mime.as_ref()).unwrap(),
                        ));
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

    fn focus(&mut self, selector: &str) -> Result<()> {
        self.evaluate(&format!(
            "document.querySelector({}).focus()",
            json!(selector)
        ))?;
        Ok(())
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

    fn page(&mut self) -> Result<Value> {
        let result = self.evaluate(
            r##"
            JSON.stringify({
                label: document.querySelector(".browse-pagination span")?.textContent,
                previous: document.querySelector(".browse-pagination button:first-child")?.disabled,
                next: document.querySelector(".browse-pagination button:last-child")?.disabled,
                tiles: document.querySelectorAll("#browse-results .game-tile").length,
            })
        "##,
        )?;
        Ok(serde_json::from_str(
            result.as_str().context("reading Browse page")?,
        )?)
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

#[test]
#[ignore = "requires local Firefox; run with --ignored"]
fn browse_and_details_request_only_visible_data() -> Result<()> {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let output = tempfile::tempdir()?;
    let directory = output.path();
    fs::copy(source.join("index.html"), directory.join("index.html"))?;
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
    let fixture = Fixture::start(directory.to_path_buf())?;
    let mut browser = Browser::start(directory)?;
    browser.command(
        "browsingContext.navigate",
        json!({
            "context": browser.context, "url": fixture.origin, "wait": "complete",
        }),
    )?;
    wait("Discover hero", || {
        browser.text(".hero h1", "Fixture Game 00")
    })?;
    wait("Discover icon", || {
        Ok(fixture.inspect(|t| t.artwork.contains(&cover(0))))
    })?;
    fixture.inspect(|traffic| {
        assert!(
            traffic.details.is_empty() && traffic.metadata.is_empty() && traffic.pspkg.is_empty()
        );
        assert!(traffic.artwork.iter().all(|path| path.ends_with("/cover")));
    });

    browser.click(".hero .primary")?;
    wait("pending Details", || {
        Ok(fixture.inspect(|t| t.details == [0]))
    })?;
    browser.click(".details-back")?;
    wait("cancelled Details response", || {
        Ok(fixture.inspect(|t| t.delayed_details_finished))
    })?;
    assert!(browser.text(".hero h1", "Fixture Game 00")?);
    assert!(fixture.inspect(|t| !t.artwork.iter().any(|path| path == THUMBNAIL)));
    browser.click(".hero .primary")?;
    wait("current game version", || {
        browser.text(".game-current-version", "v2.13")
    })?;
    assert!(browser.text(".game-current-version", "PPSA10000")?);
    wait("Details thumbnail", || {
        Ok(fixture.inspect(|t| t.artwork.iter().any(|path| path == THUMBNAIL)))
    })?;
    browser.click(".hub-primary")?;
    browser.click("[data-setting=source]")?;
    wait("ordinary file", || {
        browser.text(".release-option", "fixture-1.04.pkg")
    })?;
    assert!(browser.text(".release-option", "v1.04")?);
    browser.key("\u{E00C}")?;
    browser.key("\u{E00C}")?;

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
        assert_eq!(traffic.details, [0, 0, 100]);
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
    assert_eq!(
        browser.page()?,
        json!({"label": "Page 1 of 3", "previous": true, "next": false, "tiles": 32})
    );
    browser.focus(NEXT)?;
    browser.key("\u{E007}")?;
    wait("second page request", || {
        Ok(fixture.inspect(|t| t.metadata.len() == 2))
    })?;
    assert_eq!(
        browser.page()?,
        json!({"label": "Page 2 of 3", "previous": false, "next": false, "tiles": 32})
    );
    browser.key("\u{E007}")?;
    wait("last page request", || {
        Ok(fixture.inspect(|t| t.metadata.len() == 3))
    })?;
    assert_eq!(
        browser.page()?,
        json!({"label": "Page 3 of 3", "previous": false, "next": true, "tiles": 1})
    );
    wait("abandoned second page", || {
        Ok(fixture.inspect(|t| t.delayed_page_finished))
    })?;
    assert!(fixture.inspect(|t| (32..64).all(|index| !t.artwork.contains(&cover(index)))));
    assert_eq!(
        browser.evaluate(&format!(
            "document.activeElement === document.querySelector({})",
            json!(PREVIOUS)
        ))?,
        true
    );

    browser.click("#browse-results .game-tile")?;
    wait("PSPKG-only game", || {
        browser.text(".pspkg-fetch", "Fetch PSPKG")
    })?;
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
    wait("recovered metadata", || {
        browser.text("#browse-results .insight-summary", "88")
    })?;
    assert!(fixture.inspect(|t| t.failed_page && t.metadata.len() == 4));
    browser.focus(".search-field input")?;
    for character in "Fixture Game 03".chars() {
        browser.key(&character.to_string())?;
    }
    wait("filtered metadata request", || {
        Ok(fixture.inspect(|t| t.metadata.last() == Some(&vec![anchor(3)])))
    })?;
    assert_eq!(
        browser.page()?,
        json!({"label": "Page 1 of 1", "previous": true, "next": true, "tiles": 1})
    );
    fixture.inspect(|traffic| {
        let ids = |range: std::ops::Range<usize>| range.map(anchor).collect::<Vec<_>>();
        assert_eq!(
            traffic.metadata[..4],
            [ids(0..32), ids(32..64), ids(64..65), ids(64..65)]
        );
        assert!(traffic.metadata.iter().all(|ids| ids.len() <= 32));
        assert_eq!(
            traffic.pspkg,
            [json!({"action": "pspkg-links", "gameId": game_id(64),
            "releaseId": "pspkg-ps5-64", "returnToOrbit": true})]
        );
    });
    Ok(())
}
