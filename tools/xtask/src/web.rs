use anyhow::{Context, Result, ensure};
use reqwest::blocking::Client;
use std::{
    env, fs, io,
    net::{Ipv4Addr, TcpListener},
    path::{Component, Path},
    process::{Child, Command},
    thread,
    time::{Duration, Instant},
};
use tempfile::{NamedTempFile, tempdir_in};
use tiny_http::{Header, Request, Response, Server};
use walkdir::WalkDir;

fn bundle(output: &Path) -> Command {
    let mut cmd = Command::new("deno");
    cmd.args([
        "bundle",
        "--frozen",
        "--platform",
        "browser",
        "--unstable-sloppy-imports",
        "--external=*.woff2",
        "--code-splitting",
        "--minify",
        "--outdir",
    ])
    .arg(output)
    .arg("src/main.tsx");
    cmd
}

fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    for entry in WalkDir::new(from) {
        let entry = entry?;
        let dest = to.join(entry.path().strip_prefix(from)?);
        if entry.file_type().is_dir() {
            fs::create_dir_all(dest)?;
        } else if entry.file_type().is_file() {
            fs::copy(entry.path(), dest)?;
        }
    }
    Ok(())
}

fn static_files(dir: &Path) -> Result<()> {
    copy_tree(Path::new("public"), dir)?;
    copy_tree(Path::new("src/interfaces/fonts"), &dir.join("assets/fonts"))?;
    fs::copy("index.html", dir.join("index.html"))?;
    Ok(())
}

pub fn build() -> Result<()> {
    fs::create_dir_all("build")?;
    let build_lock = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open("build/.web-build.lock")?;
    build_lock.lock()?;
    let stage = tempdir_in(".")?;
    let new = stage.path().join("new");
    static_files(&new)?;
    ensure!(
        bundle(&new.join("assets")).status()?.success(),
        "bundling UI failed"
    );
    let old = stage.path().join("old");
    if Path::new("dist").exists() {
        fs::rename("dist", &old)?;
    }
    if let Err(error) = fs::rename(&new, "dist") {
        if old.exists() {
            fs::rename(old, "dist")?;
        }
        return Err(error.into());
    }
    super::embed::assets()
}

struct ManagedChild(Child);
impl Drop for ManagedChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub fn safari() -> Result<()> {
    let network: serde_json::Value = serde_json::from_slice(&fs::read("config/network.json")?)?;
    let port: u16 = match env::var("SAFARI_PORT") {
        Ok(port) => port.parse().context("invalid SAFARI_PORT")?,
        Err(env::VarError::NotPresent) => serde_json::from_value(network["httpPort"].clone())?,
        Err(error) => return Err(error.into()),
    };
    ensure!(port >= 1024, "SAFARI_PORT must be at least 1024");
    drop(
        TcpListener::bind((Ipv4Addr::LOCALHOST, port))
            .with_context(|| format!("port {port} is unavailable on loopback"))?,
    );
    let state = Path::new("build/safari").join(port.to_string());
    fs::create_dir_all(&state)?;
    let mut command = Command::new("build/orbit-host");
    command
        .arg("--port")
        .arg(port.to_string())
        .arg("--state")
        .arg(state.join("state"))
        .arg("--storage")
        .arg(state.join("storage"));
    let explicit = env::var_os("ORBIT_CATALOG_DATA");
    let data = explicit
        .as_deref()
        .map(Path::new)
        .unwrap_or(Path::new("../orbit-store/data"));
    let manifest = data.join("manifest.json");
    if explicit.is_some() || manifest.is_file() {
        let manifest = manifest
            .canonicalize()
            .with_context(|| format!("reading {}", manifest.display()))?;
        let url = reqwest::Url::from_file_path(&manifest)
            .map_err(|_| anyhow::anyhow!("invalid manifest path {}", manifest.display()))?;
        command.arg("--catalogue-file").arg(url.as_str());
        println!("Using catalogue archives from {}", data.display());
    }
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_millis(500))
        .build()?;
    let origin = format!("http://127.0.0.1:{port}");
    let system = format!("{origin}/api/v1/system");
    let mut host = ManagedChild(
        command
            .spawn()
            .context("starting Orbit desktop host; run gmake host")?,
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        ensure!(host.0.try_wait()?.is_none(), "Orbit desktop host exited");
        if client
            .get(&system)
            .send()
            .is_ok_and(|response| response.status().is_success())
        {
            break;
        }
        ensure!(
            Instant::now() < deadline,
            "Orbit did not start listening at {origin}"
        );
        thread::sleep(Duration::from_millis(100));
    }
    println!("Orbit Store preview at {origin}/ (Ctrl-C to stop)");
    if cfg!(target_os = "macos") && env::var_os("SAFARI_NO_OPEN").is_none() {
        ensure!(
            Command::new("open")
                .args(["-a", "Safari", &origin])
                .status()?
                .success(),
            "Safari could not open {origin}"
        );
    }
    ensure!(
        host.0.wait()?.success(),
        "Orbit desktop host exited unsuccessfully"
    );
    Ok(())
}

const DEV_ADDR: &str = "127.0.0.1:5177";

fn header(request: &Request, name: &str) -> Option<String> {
    request
        .headers()
        .iter()
        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name))
        .map(|h| h.value.as_str().to_owned())
}

fn proxy(mut request: Request, client: &Client, origin: &str) -> Result<()> {
    let browser_origin = format!(
        "http://{}",
        header(&request, "Host").context("missing Host")?
    );
    let mut upstream = client.request(
        request.method().as_str().parse()?,
        format!("{origin}{}", request.url()),
    );
    for h in request.headers() {
        let name = h.field.as_str().as_str();
        if ![
            "host",
            "connection",
            "proxy-connection",
            "transfer-encoding",
            "content-length",
            "upgrade",
        ]
        .iter()
        .any(|n| name.eq_ignore_ascii_case(n))
        {
            let value = h.value.as_str();
            let value = if name.eq_ignore_ascii_case("origin") && value == browser_origin {
                origin
            } else {
                value
            };
            upstream = upstream.header(name, value);
        }
    }
    if request.body_length().unwrap_or(0) > 0 || header(&request, "Transfer-Encoding").is_some() {
        let mut body = NamedTempFile::new()?;
        io::copy(request.as_reader(), &mut body)?;
        upstream = upstream.body(fs::File::open(body.path())?);
    }
    let response = match upstream.send() {
        Ok(response) => response,
        Err(e) => {
            return Ok(request.respond(Response::from_string(e.to_string()).with_status_code(502))?);
        }
    };
    let status = response.status().as_u16();
    let headers = response
        .headers()
        .iter()
        .filter(|(key, _)| {
            !matches!(
                key.as_str(),
                "connection" | "transfer-encoding" | "content-length"
            )
        })
        .filter_map(|(key, value)| Header::from_bytes(key.as_str(), value.as_bytes()).ok())
        .collect();
    let length = response
        .content_length()
        .and_then(|n| usize::try_from(n).ok());
    request.respond(Response::new(
        status.into(),
        headers,
        response,
        length,
        None,
    ))?;
    Ok(())
}

pub fn dev() -> Result<()> {
    let server = Server::http(DEV_ADDR).map_err(|err| anyhow::anyhow!(err))?;
    let stage = tempfile::tempdir()?;
    static_files(stage.path())?;
    let assets = stage.path().join("assets");
    ensure!(bundle(&assets).status()?.success(), "bundling UI failed");
    let mut watcher = ManagedChild(bundle(&assets).arg("--watch").spawn()?);
    let network: serde_json::Value = serde_json::from_slice(&fs::read("config/network.json")?)?;
    let port = network["httpPort"]
        .as_u64()
        .context("missing backend port")?;
    let origin = format!("http://127.0.0.1:{port}");
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    println!("Serving http://{DEV_ADDR}, using {origin} for the API");
    for request in server.incoming_requests() {
        ensure!(watcher.0.try_wait()?.is_none(), "UI watcher stopped");
        if !matches!(
            header(&request, "Host").as_deref(),
            Some(DEV_ADDR | "localhost:5177")
        ) {
            request.respond(Response::empty(403))?;
            continue;
        }
        let path = request.url().split('?').next().unwrap_or("/");
        if path.starts_with("/api/") {
            let client = client.clone();
            let origin = origin.clone();
            std::thread::spawn(move || {
                if let Err(error) = proxy(request, &client, &origin) {
                    eprintln!("{error}");
                }
            });
            continue;
        }
        let rel = Path::new(path.trim_start_matches('/'));
        if !rel.components().all(|c| matches!(c, Component::Normal(_))) {
            request.respond(Response::empty(404))?;
            continue;
        }
        let file = if rel.as_os_str().is_empty() {
            Path::new("index.html")
        } else {
            rel
        };
        match fs::File::open(stage.path().join(file)) {
            Ok(f) => {
                let mime = mime_guess::from_path(file).first_or_octet_stream();
                request.respond(
                    Response::from_file(f)
                        .with_header(Header::from_bytes("Content-Type", mime.as_ref()).unwrap()),
                )?;
            }
            Err(_) => request.respond(Response::empty(404))?,
        }
    }
    Ok(())
}
