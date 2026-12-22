use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    env, fs,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use tiny_http::{Header, Request, Response, Server, StatusCode};

mod catalogue;
mod live;
mod metadata;
mod pspkg;
mod runtime;
pub(crate) mod wire;

const SAMPLE_PKG: &[u8] = b"\x7fFIHtest";

macro_rules! call {
    ($driver:expr, $op:literal $(, $field:ident = $value:expr)* $(,)?) => {
        $driver.command(json!({ "op": $op $(, stringify!($field): $value)* }))
    };
}
use call;

#[derive(Clone)]
struct Reply {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: Arc<[u8]>,
    request_delay: Duration,
}

impl Reply {
    fn new(status: u16, body: impl AsRef<[u8]>) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Arc::from(body.as_ref()),
            request_delay: Duration::ZERO,
        }
    }

    fn header(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.headers.push((name, value.into()));
        self
    }

    fn html(body: impl AsRef<[u8]>) -> Self {
        Self::new(200, body).header("Content-Type", "text/html")
    }

    fn json(value: Value) -> Self {
        Self::new(200, value.to_string()).header("Content-Type", "application/json")
    }

    fn delay(mut self, delay: Duration) -> Self {
        self.request_delay = delay;
        self
    }

    fn respond(self, request: Request) {
        thread::sleep(self.request_delay);
        let length = self.body.len();
        let mut response = Response::new(
            StatusCode(self.status),
            Vec::new(),
            std::io::Cursor::new(self.body),
            Some(length),
            None,
        )
        .with_chunked_threshold(usize::MAX);
        for (name, value) in &self.headers {
            response.add_header(Header::from_bytes(*name, value.as_str()).unwrap());
        }
        let _ = request.respond(response);
    }
}

#[derive(Clone, Debug)]
struct RecordedRequest {
    path: String,
    range: Option<String>,
    page_token: Option<String>,
    version: String,
    method: String,
    cookie: Option<String>,
    body: Vec<u8>,
}

struct Routes {
    downloads: BTreeMap<String, Reply>,
    posts: BTreeMap<String, Reply>,
    requests: Vec<RecordedRequest>,
}

impl Routes {
    fn select(&mut self, request: &mut Request) -> Reply {
        let header = |name: &str| {
            request
                .headers()
                .iter()
                .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name))
                .map(|h| h.value.as_str().to_owned())
        };
        let path = request.url().to_owned();
        let version = request.http_version();
        let mut observed = RecordedRequest {
            path: path.clone(),
            range: header("Range"),
            page_token: header("X-Page-Token"),
            version: format!("HTTP/{}.{}", version.0, version.1),
            method: request.method().as_str().into(),
            cookie: header("Cookie"),
            body: Vec::new(),
        };
        if observed.method == "POST" && self.posts.contains_key(&path) {
            let _ = request
                .as_reader()
                .take(4096)
                .read_to_end(&mut observed.body);
        }
        self.requests.push(observed);
        let post = (request.method().as_str() == "POST")
            .then(|| self.posts.get(&path))
            .flatten();
        post.or_else(|| self.downloads.get(&path))
            .cloned()
            .unwrap_or_else(|| Reply::new(404, []))
    }
}

struct Fixture {
    origin: String,
    routes: Arc<Mutex<Routes>>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Fixture {
    fn new() -> Result<Self> {
        let server = Server::http("127.0.0.1:0").map_err(|error| anyhow::anyhow!("{error}"))?;
        let address = server
            .server_addr()
            .to_ip()
            .context("missing fixture address")?;
        let routes = Arc::new(Mutex::new(Routes {
            downloads: BTreeMap::new(),
            posts: BTreeMap::new(),
            requests: Vec::new(),
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let worker_routes = routes.clone();
        let worker_stop = stop.clone();
        let worker = thread::spawn(move || {
            while !worker_stop.load(Ordering::Relaxed) {
                if let Ok(Some(mut request)) = server.recv_timeout(Duration::from_millis(40)) {
                    let reply = worker_routes.lock().unwrap().select(&mut request);
                    reply.respond(request);
                }
            }
        });
        Ok(Self {
            origin: format!("http://{address}"),
            routes,
            stop,
            worker: Some(worker),
        })
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.origin)
    }

    fn download(&self, path: impl Into<String>, reply: Reply) {
        self.routes
            .lock()
            .unwrap()
            .downloads
            .insert(path.into(), reply);
    }

    fn post(&self, path: impl Into<String>, reply: Reply) {
        self.routes.lock().unwrap().posts.insert(path.into(), reply);
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.routes.lock().unwrap().requests.clone()
    }

    fn paths(&self) -> Vec<String> {
        self.requests().into_iter().map(|r| r.path).collect()
    }

    fn ranges(&self) -> Vec<(String, Option<String>)> {
        self.requests()
            .into_iter()
            .map(|r| (r.path, r.range))
            .collect()
    }

    fn page_tokens(&self) -> Vec<(String, Option<String>)> {
        self.requests()
            .into_iter()
            .filter(|r| r.path.starts_with("/api/files/"))
            .map(|r| (r.path, r.page_token))
            .collect()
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

struct Suite {
    binary: PathBuf,
}

impl Suite {
    fn driver(&self, directory: &Path) -> Result<Driver> {
        self.driver_with(directory, &[])
    }

    fn driver_with(&self, directory: &Path, env: &[(&str, &str)]) -> Result<Driver> {
        let mut command = Command::new(&self.binary);
        command
            .arg(directory)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .envs(env.iter().copied());
        let mut child = command
            .spawn()
            .with_context(|| format!("starting {}", self.binary.display()))?;
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        let driver = Driver {
            child,
            input: RefCell::new(Some(input)),
            output: RefCell::new(output),
        };
        assert_eq!(driver.read(), true);
        Ok(driver)
    }
}

struct Driver {
    child: Child,
    input: RefCell<Option<ChildStdin>>,
    output: RefCell<BufReader<ChildStdout>>,
}

impl Driver {
    #[track_caller]
    fn read(&self) -> Value {
        let mut line = String::new();
        self.output
            .borrow_mut()
            .read_line(&mut line)
            .expect("reading catalog driver");
        serde_json::from_str(&line)
            .unwrap_or_else(|error| panic!("invalid catalog driver response {line:?}: {error}"))
    }

    #[track_caller]
    fn command(&self, request: Value) -> Value {
        let mut stdin = self.input.borrow_mut();
        let writer = stdin.as_mut().unwrap();
        writeln!(writer, "{request}").expect("writing catalog driver");
        writer.flush().expect("flushing catalog driver");
        let mut response = self.read();
        let op = request["op"].as_str();
        if op == Some("resolve") {
            assert!(
                !response.is_null(),
                "resolve requires a pending provider page: {request}"
            );
        }
        if let Some(row) = response.as_object_mut() {
            match op {
                Some("catalog-choice") => {
                    assert_eq!(
                        row.remove("fixtureParsed"),
                        Some(Value::Bool(true)),
                        "{request}"
                    );
                }
                Some("map" | "resolve") => {
                    let pending = row.get("remotePage") == Some(&Value::Bool(true))
                        && row
                            .get("url")
                            .and_then(Value::as_str)
                            .is_none_or(str::is_empty);
                    assert_eq!(
                        row.remove("fixtureRoundTrip"),
                        (!pending).then_some(Value::Bool(true)),
                        "{request}"
                    );
                }
                _ => {}
            }
        }
        response
    }

    #[track_caller]
    fn metadata(&self, ids: &str) -> Value {
        until(
            Duration::from_secs(8),
            || call!(self, "metadata", ids = ids),
            |row| row["pending"] == false,
        )
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        self.input.get_mut().take();
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            match self.child.try_wait() {
                Ok(Some(status)) => break Ok(Some(status)),
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                result => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    break result;
                }
            }
        };
        if !thread::panicking() {
            assert!(
                status
                    .expect("waiting for catalog driver")
                    .expect("catalog driver timed out")
                    .success()
            );
        }
    }
}

#[track_caller]
fn until(
    timeout: Duration,
    mut check: impl FnMut() -> Value,
    done: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = Instant::now() + timeout;
    loop {
        let value = check();
        if done(&value) {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "catalog driver timed out with {value}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[track_caller]
fn rows(value: &Value) -> &[Value] {
    value
        .as_array()
        .unwrap_or_else(|| panic!("expected rows, received {value}"))
}

#[track_caller]
fn text(value: &Value) -> &str {
    value
        .as_str()
        .unwrap_or_else(|| panic!("expected string, received {value}"))
}

#[track_caller]
fn find<'a>(values: &'a [Value], field: &str, expected: &Value) -> &'a Value {
    values
        .iter()
        .find(|row| row[field] == *expected)
        .unwrap_or_else(|| panic!("missing {field} = {expected} among {} rows", values.len()))
}

fn ids(rows: &[Value]) -> String {
    rows.iter()
        .map(|row| text(&row["id"]))
        .collect::<Vec<_>>()
        .join(",")
}

fn patch(value: &Value, changes: Value) -> Value {
    let mut result = value.clone();
    result
        .as_object_mut()
        .unwrap()
        .extend(changes.as_object().unwrap().clone());
    result
}

fn package(title: &str, id: &str, links: impl IntoIterator<Item = Value>) -> Value {
    json!({"title": title, "titleId": id, "downloadLinks": links.into_iter().collect::<Vec<_>>()})
}

fn link(name: &str, url: impl AsRef<str>) -> Value {
    json!({"name": name, "url": url.as_ref()})
}

fn load(path: impl AsRef<Path>) -> Result<Value> {
    let path = path.as_ref();
    serde_json::from_slice(&fs::read(path)?).with_context(|| format!("reading {}", path.display()))
}

fn pegasus() -> Value {
    load("tests/fixtures/pegasus-catalog.json").expect("reading the Pegasus test fixture")
}

#[track_caller]
fn same_items<T: Ord + std::fmt::Debug>(
    actual: impl IntoIterator<Item = T>,
    expected: impl IntoIterator<Item = T>,
) {
    let mut actual: Vec<_> = actual.into_iter().collect();
    let mut expected: Vec<_> = expected.into_iter().collect();
    actual.sort();
    expected.sort();
    assert_eq!(actual, expected);
}

type Case = (&'static str, fn(&Suite) -> Result<()>);

pub fn run(argument: Option<&str>) -> Result<()> {
    if matches!(argument, Some("--help" | "-h" | "help")) {
        println!(
            "Usage: cargo xtask test catalog [FILTER | --list]\n\nFILTER runs cases whose names contain that text."
        );
        return Ok(());
    }
    if argument == Some("protobuf_real_http") {
        return runtime::real_http();
    }
    let cases = catalogue::CASES
        .iter()
        .chain(live::CASES)
        .chain(metadata::CASES)
        .chain(pspkg::CASES)
        .chain(runtime::CASES);
    if argument == Some("--list") {
        println!("protobuf_real_http (opt-in)");
        for (name, _) in cases {
            println!("{name}");
        }
        return Ok(());
    }
    let cases: Vec<_> = cases
        .filter(|(name, _)| argument.is_none_or(|filter| name.contains(filter)))
        .collect();
    let count = cases.len();
    ensure!(count > 0, "no catalog tests matched the filter");
    let binary = match env::var_os("ORBIT_TEST_REMOTE_CATALOG_BINARY") {
        Some(path) => PathBuf::from(path),
        None => super::host_tests::build_remote_catalog_driver()?,
    };
    let suite = Suite { binary };
    let mut failures = Vec::new();
    for &(name, test) in cases {
        match std::panic::catch_unwind(|| test(&suite)) {
            Ok(Ok(())) => println!("ok {name}"),
            Ok(Err(error)) => {
                eprintln!("{name}: {error:#}");
                failures.push(name);
            }
            Err(_) => failures.push(name),
        }
    }
    ensure!(
        failures.is_empty(),
        "{} of {count} catalog tests failed: {}",
        failures.len(),
        failures.join(", ")
    );
    println!("{count} catalog tests passed");
    Ok(())
}
