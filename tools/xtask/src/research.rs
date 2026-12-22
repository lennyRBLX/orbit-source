use anyhow::{Context, Result, ensure};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use chrono::{DateTime, SecondsFormat, Utc};
use clap::{CommandFactory, Parser, error::ErrorKind};
use html5ever::tokenizer::states::RawKind;
use html5ever::tokenizer::{
    BufferQueue, Tag, TagKind, Token, TokenSink, TokenSinkResult, Tokenizer,
};
use percent_encoding::percent_decode_str;
use regex::Regex;
use reqwest::blocking::Client;
use reqwest::header::{ACCEPT, ACCEPT_ENCODING, CONTENT_TYPE, HeaderMap};
use reqwest::{Url, redirect};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, Instant, SystemTime};

const BASE: &str = "https://downloadgameps3.net";
const PAGE_LIMIT: usize = 2_000_000;
const CHALLENGES: &[&str] = &[
    "cf-chl-",
    "challenge-platform",
    "verify you are human",
    "checking your browser",
    "attention required! | cloudflare",
];
static TITLE_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:CUSA|PPSA)\d{5}").unwrap());
static MULTIPART: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bpart\s*\d+|\.part\d+\.|\[\d+\s*/\s*\d+\]").unwrap());
static MISSING: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b404\b|page not found|nothing found").unwrap());

#[derive(Parser)]
#[command(
    name = "cargo xtask research dlps",
    about = "Research public DLPS numeric index pages and record unverified provider links.",
    after_help = "Example: cargo xtask research dlps --start-id 51750 --end-id 51741 --output .state/dlps-archive-discovery/sample.json"
)]
struct Args {
    #[arg(long)]
    start_id: Option<u64>,
    #[arg(long)]
    end_id: Option<u64>,
    /// Explicit batch ceiling, 1–200
    #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u16).range(1..=200))]
    max_pages: u16,
    /// Seconds between pages, minimum 3
    #[arg(long, default_value_t = 8.0)]
    interval: f64,
    /// JSON report outside catalog/
    #[arg(long)]
    output: PathBuf,
    /// Continue an existing report with the same range and source
    #[arg(long)]
    resume: bool,
    /// Read a local browser capture manifest and its HTML files offline
    #[arg(long)]
    browser_captures: Option<PathBuf>,
}

pub fn run(args: &[&str]) -> Result<()> {
    let args =
        Args::parse_from(std::iter::once("cargo xtask research dlps").chain(args.iter().copied()));
    let interval = match Duration::try_from_secs_f64(args.interval) {
        Ok(interval) if args.interval >= 3.0 => interval,
        _ => usage_error("Use a finite interval of at least three seconds"),
    };
    validate_output(&args.output).unwrap_or_else(|error| usage_error(error));
    let captures = args
        .browser_captures
        .as_deref()
        .map(BrowserCaptures::open)
        .transpose()?;
    if let Some(captures) = &captures {
        ensure!(
            fs::canonicalize(&args.output).ok().as_ref() != Some(&captures.path),
            "Write the report to a different JSON file from the browser capture manifest"
        );
    }
    let (scope, ids) =
        planned_scope(&args, captures.as_ref()).unwrap_or_else(|error| usage_error(error));
    if let Some(captures) = &captures {
        ensure!(
            captures.scope == scope,
            "Browser capture scope differs from the requested range"
        );
    }
    let (mut report, new_report) = match fs::read_to_string(&args.output) {
        Ok(existing) => {
            if !args.resume {
                usage_error("Report already exists; use --resume to continue its exact range");
            }
            let report: Value =
                serde_json::from_str(&existing).context("reading the existing report")?;
            if report.get("scope") != Some(&scope) {
                usage_error("Resume range/source must match the existing report");
            }
            (report, false)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (
            json!({
                "schemaVersion": 1, "startedAt": now(), "scope": scope, "results": [],
                "imported": false, "published": false,
            }),
            true,
        ),
        Err(error) => {
            return Err(error).with_context(|| format!("reading {}", args.output.display()));
        }
    };
    let mut reader = match captures {
        Some(captures) => Reader::Captures(captures),
        None => Reader::Http(HttpReader::new(interval)?),
    };
    if !scan(&ids, &mut reader, &mut report, &args.output, new_report)? {
        std::process::exit(2);
    }
    Ok(())
}

fn usage_error(message: impl std::fmt::Display) -> ! {
    Args::command()
        .error(ErrorKind::ValueValidation, message)
        .exit()
}

fn now() -> String {
    DateTime::<Utc>::from(SystemTime::now()).to_rfc3339_opts(SecondsFormat::Micros, false)
}

fn range(start: u64, end: u64, limit: u16) -> Result<Vec<u64>> {
    ensure!(
        start > 0 && end > 0,
        "Specify positive numeric range endpoints"
    );
    let count = start.abs_diff(end) + 1;
    ensure!(
        count <= u64::from(limit),
        "Range contains {count} pages, exceeding --max-pages {limit}"
    );
    Ok(if start <= end {
        (start..=end).collect()
    } else {
        (end..=start).rev().collect()
    })
}

fn planned_scope(args: &Args, captures: Option<&BrowserCaptures>) -> Result<(Value, Vec<u64>)> {
    let limit = args.max_pages;
    let (scope, ids) = match (args.start_id, args.end_id, captures) {
        (Some(start), Some(end), _) => (
            json!({ "baseUrl": BASE, "startId": start, "endId": end }),
            range(start, end, limit)?,
        ),
        (None, None, Some(captures)) => {
            let scope = &captures.scope;
            ensure!(
                scope["baseUrl"] == BASE,
                "Browser capture source differs from the numeric index"
            );
            let ids = if let Some(ids) = scope.get("archiveIds") {
                serde_json::from_value::<Vec<u64>>(ids.clone())
                    .context("Browser capture plan must contain distinct positive numeric IDs")?
            } else {
                let start = scope["startId"]
                    .as_u64()
                    .context("Browser capture scope has no valid startId")?;
                let end = scope["endId"]
                    .as_u64()
                    .context("Browser capture scope has no valid endId")?;
                range(start, end, limit)?
            };
            (scope.clone(), ids)
        }
        _ => anyhow::bail!("Specify both numeric range endpoints, or use --browser-captures alone"),
    };
    ensure!(
        !ids.is_empty()
            && ids.iter().all(|&id| id > 0)
            && ids.iter().collect::<HashSet<_>>().len() == ids.len(),
        "Browser capture plan must contain distinct positive numeric IDs"
    );
    ensure!(
        ids.len() <= usize::from(limit),
        "Range contains {} pages, exceeding --max-pages {limit}",
        ids.len()
    );
    Ok((scope, ids))
}

fn is_catalog_path(path: &Path) -> bool {
    path.iter().any(|part| part.eq_ignore_ascii_case("catalog"))
}

fn validate_output(path: &Path) -> Result<()> {
    let message = "Write a separate research JSON report outside catalog/";
    ensure!(
        path.extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("json"))
            && !is_catalog_path(path),
        "{message}"
    );
    let absolute = std::path::absolute(path)?;
    for (level, ancestor) in absolute.ancestors().enumerate() {
        match fs::canonicalize(ancestor) {
            Ok(path) => {
                ensure!(!is_catalog_path(&path), "{message}");
                if level > 0 {
                    break;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("checking {}", ancestor.display()));
            }
        }
    }
    Ok(())
}

fn save(path: &Path, report: &Value, new_report: bool) -> Result<()> {
    let parent = path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    validate_output(path)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    {
        let mut out = std::io::BufWriter::new(&mut temporary);
        serde_json::to_writer_pretty(&mut out, report)?;
        writeln!(out)?;
        out.flush()?;
    }
    if new_report {
        temporary.persist_noclobber(path)
    } else {
        temporary.persist(path)
    }
    .with_context(|| format!("saving {}", path.display()))?;
    Ok(())
}

fn scan(
    ids: &[u64],
    reader: &mut Reader,
    report: &mut Value,
    output: &Path,
    new_report: bool,
) -> Result<bool> {
    let mut present = HashSet::new();
    let mut done = HashSet::new();
    for row in report["results"]
        .as_array()
        .context("Report results must be an array")?
    {
        if let Some(id) = row["archiveId"].as_u64() {
            present.insert(id);
            if matches!(
                row["status"].as_str(),
                Some("candidate" | "no_provider_links" | "missing")
            ) {
                done.insert(id);
            }
        }
    }
    report["status"] = json!("running");
    report["resumedAt"] = json!(now());
    save(output, report, new_report)?;
    // Only local captures can be replayed after interruption. Report
    // progress after its checkpoint, including on a stop or read error.
    let batch = if matches!(reader, Reader::Captures(_)) {
        16
    } else {
        1
    };
    let mut pending = Vec::new();
    let checkpoint = |report: &Value, pending: &mut Vec<Value>| -> Result<()> {
        save(output, report, false)?;
        let mut stdout = std::io::stdout().lock();
        for progress in pending.drain(..) {
            writeln!(stdout, "{progress}")?;
        }
        Ok(stdout.flush()?)
    };
    for id in ids.iter().copied().filter(|id| !done.contains(id)) {
        let fetched = match reader {
            Reader::Captures(reader) => reader.get(id),
            Reader::Http(reader) => Ok(reader.get(id)),
        };
        let result = match fetched.and_then(|row| {
            ensure!(row["status"].is_string(), "Archive result has no status");
            Ok(row)
        }) {
            Ok(row) => row,
            Err(error) => {
                if !pending.is_empty() {
                    checkpoint(report, &mut pending)?;
                }
                return Err(error);
            }
        };
        let status = &result["status"];
        let stop = result["stop"] == true;
        let progress = json!({
            "archiveId": id, "status": status,
            "providerLinks": result["options"].as_array().map_or(0, Vec::len),
            "httpStatus": result["httpStatus"],
        });
        let rows = report["results"]
            .as_array_mut()
            .context("Report results must be an array")?;
        if !present.insert(id) {
            rows.retain(|row| row["archiveId"] != id);
        }
        rows.push(result);
        report["status"] = json!(if stop { "stopped" } else { "running" });
        report["updatedAt"] = json!(now());
        pending.push(progress);
        if stop || pending.len() == batch {
            checkpoint(report, &mut pending)?;
        }
        if stop {
            return Ok(false);
        }
    }
    report["status"] = json!("complete");
    report["finishedAt"] = json!(now());
    checkpoint(report, &mut pending)?;
    Ok(true)
}

enum Reader {
    Captures(BrowserCaptures),
    Http(HttpReader),
}

struct BrowserCaptures {
    path: PathBuf,
    scope: Value,
    rows: HashMap<u64, Value>,
}

impl BrowserCaptures {
    fn open(path: &Path) -> Result<Self> {
        let path = path
            .canonicalize()
            .with_context(|| format!("opening {}", path.display()))?;
        let mut manifest: Value = serde_json::from_reader(File::open(&path)?)
            .with_context(|| format!("parsing {}", path.display()))?;
        let scope = manifest["scope"].take();
        let results = manifest["results"]
            .as_array_mut()
            .context("Browser capture results must be an array")?;
        let mut rows = HashMap::new();
        for row in results.drain(..) {
            let id = row["archiveId"]
                .as_u64()
                .context("Browser capture row has no valid archiveId")?;
            rows.insert(id, row);
        }
        Ok(Self { path, scope, rows })
    }

    fn get(&self, id: u64) -> Result<Value> {
        let Some(row) = self.rows.get(&id) else {
            return Ok(
                json!({ "archiveId": id, "status": "awaiting_browser_capture", "stop": true }),
            );
        };
        let mut row = row.clone();
        if row["status"] != "captured" {
            return Ok(row);
        }
        let original_path = Path::new(
            row["htmlPath"]
                .as_str()
                .context("Browser row has no htmlPath")?,
        );
        let path = original_path
            .canonicalize()
            .with_context(|| format!("opening {}", original_path.display()))?;
        ensure!(
            path.starts_with(self.path.with_file_name("pages")),
            "Browser HTML must stay in the research pages directory"
        );
        let raw = read_limited(File::open(&path)?, PAGE_LIMIT + 1_000)?;
        ensure!(
            raw.len() <= PAGE_LIMIT + 1_000,
            "Browser capture exceeds the metadata size limit"
        );
        if let Some(digest) = row.get("sha256").filter(|digest| !digest.is_null()) {
            let digest = digest
                .as_str()
                .context("Browser capture SHA-256 must be a string")?;
            if !digest.is_empty() {
                ensure!(
                    format!("{:x}", Sha256::digest(&raw)) == digest,
                    "Browser capture changed after it was recorded"
                );
            }
        }
        let source_url = source_url(id);
        ensure!(
            row["sourceUrl"] == source_url.as_str(),
            "Browser capture URL does not match its numeric ID"
        );
        row.as_object_mut()
            .expect("capture row is an object")
            .shift_remove("status");
        let page = parse_page(
            std::str::from_utf8(&raw).context("Browser HTML is not UTF-8")?,
            &source_url,
        );
        row.as_object_mut()
            .expect("capture row is an object")
            .extend(page);
        Ok(row)
    }
}

struct HttpReader {
    interval: Duration,
    last: Option<Instant>,
    client: Client,
}

impl HttpReader {
    fn new(interval: Duration) -> Result<Self> {
        let redirect_policy = redirect::Policy::custom(|attempt| {
            let url = attempt.url();
            if url.scheme() != "https"
                || !matches!(
                    url.host_str(),
                    Some("downloadgameps3.net" | "www.downloadgameps3.net")
                )
                || url.port().is_some()
                || !url.username().is_empty()
                || url.password().is_some()
            {
                return attempt.error("Source redirected outside its public HTTPS origin");
            }
            redirect::Policy::limited(10).redirect(attempt)
        });
        let client = Client::builder()
            .timeout(Duration::from_secs(25))
            .redirect(redirect_policy)
            .user_agent("OrbitCatalogueResearch/1.0 (public page discovery)")
            .build()?;
        Ok(Self {
            interval,
            last: None,
            client,
        })
    }

    fn get(&mut self, id: u64) -> Value {
        let url = source_url(id);
        let mut row = json!({ "archiveId": id, "sourceUrl": url.as_str(), "checkedAt": now() });
        if let Some(last) = self.last {
            std::thread::sleep(self.interval.saturating_sub(last.elapsed()));
        }
        self.last = Some(Instant::now());
        let response = self
            .client
            .get(url)
            .header(ACCEPT_ENCODING, "identity")
            .header(ACCEPT, "text/html")
            .send();
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                let error_type = if error.is_timeout() {
                    "TimeoutError"
                } else if error.is_redirect() {
                    "ValueError"
                } else {
                    "URLError"
                };
                return request_failed(row, error_type);
            }
        };
        let status = response.status();
        row["httpStatus"] = json!(status.as_u16());
        if !status.is_success() {
            let mut diagnostics = serde_json::Map::new();
            for name in ["server", "content-type", "cf-mitigated", "retry-after"] {
                if let Some(value) = header(response.headers(), name) {
                    diagnostics.insert(name.to_owned(), json!(value));
                }
            }
            let header_challenge = header(response.headers(), "cf-mitigated")
                .is_some_and(|value| value.eq_ignore_ascii_case("challenge"));
            let mut body = Vec::new();
            let _ = response.take(16_384).read_to_end(&mut body);
            let state = if matches!(status.as_u16(), 404 | 410) {
                row["status"] = json!("missing");
                return row;
            } else if header_challenge || is_challenge(&String::from_utf8_lossy(&body)) {
                "browser_verification_required"
            } else if matches!(status.as_u16(), 401 | 403 | 429 | 503) {
                "source_refused"
            } else {
                "http_error"
            };
            row["httpDiagnostics"] = json!(diagnostics);
            return stopped(row, state);
        }
        let content_type = header(response.headers(), CONTENT_TYPE.as_str())
            .unwrap_or_default()
            .to_owned();
        if !content_type.to_ascii_lowercase().contains("text/html") {
            return stopped(row, "unexpected_content_type");
        }
        let final_url = response.url().clone();
        let raw = match read_limited(response, PAGE_LIMIT) {
            Ok(raw) => raw,
            Err(error) => {
                return request_failed(
                    row,
                    if error.kind() == std::io::ErrorKind::TimedOut {
                        "TimeoutError"
                    } else {
                        "OSError"
                    },
                );
            }
        };
        if raw.len() > PAGE_LIMIT {
            return stopped(row, "response_limit");
        }
        let charset = content_type.split(';').skip(1).find_map(|parameter| {
            let (key, value) = parameter.trim().split_once('=')?;
            key.trim()
                .eq_ignore_ascii_case("charset")
                .then(|| value.trim().trim_matches('"'))
        });
        let encoding = charset
            .and_then(|value| encoding_rs::Encoding::for_label(value.as_bytes()))
            .unwrap_or(encoding_rs::UTF_8);
        let (body, _, _) = encoding.decode(&raw);
        if is_challenge(&body) {
            return stopped(row, "human_verification_required");
        }
        row["finalUrl"] = json!(final_url.as_str());
        row["pageBytes"] = json!(raw.len());
        row.as_object_mut()
            .expect("HTTP row is an object")
            .extend(parse_page(&body, &final_url));
        row
    }
}

fn source_url(id: u64) -> Url {
    Url::parse(&format!("{BASE}/archives/{id}")).expect("valid DLPS archive URL")
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok()
}

fn is_challenge(body: &str) -> bool {
    let body = body.to_ascii_lowercase();
    CHALLENGES.iter().any(|marker| body.contains(marker))
}

fn read_limited(reader: impl Read, limit: usize) -> std::io::Result<Vec<u8>> {
    let mut body = Vec::new();
    reader.take((limit + 1) as u64).read_to_end(&mut body)?;
    Ok(body)
}

fn stopped(mut row: Value, status: &str) -> Value {
    row["status"] = json!(status);
    row["stop"] = json!(true);
    row
}

fn request_failed(mut row: Value, error_type: &str) -> Value {
    row["errorType"] = json!(error_type);
    stopped(row, "request_failed")
}

#[derive(Default)]
struct Page {
    scopes: [usize; 7],
    text: String,
    id_text: String,
    title: String,
    heading: Option<String>,
    first_heading: Option<String>,
    anchor: Option<Link>,
    links: Vec<Link>,
    payloads: Vec<String>,
}

struct Link {
    url: Url,
    provider: &'static str,
    encoding: &'static str,
    label: String,
    context: String,
}

fn clean(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn provider(url: &Url) -> Option<&'static str> {
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let host = url.host_str()?;
    Some(match host.strip_prefix("www.").unwrap_or(host) {
        "vikingfile.com" | "vik1ngfile.site" => "Vikingfile",
        "akirabox.to" | "akirabox.com" => "AkiraBox",
        "archive.org" => "Archive.org",
        "1fichier.com" => "1fichier",
        "datanodes.to" => "DataNodes",
        "rootz.so" => "Rootz",
        "gofile.io" => "GoFile",
        "mediafire.com" => "MediaFire",
        "mega.nz" => "MEGA",
        "filecrypt.cc" | "filecrypt.co" => "Filecrypt",
        "fileditch.com" | "fileditchfiles.st" => "Fileditch",
        _ => return None,
    })
}

fn scope_index(name: &str) -> Option<usize> {
    Some(match name {
        "head" => 0,
        "title" => 1,
        "script" => 2,
        "style" => 3,
        "nav" => 4,
        "header" => 5,
        "footer" => 6,
        _ => return None,
    })
}

impl Page {
    fn ignored(&self) -> bool {
        self.scopes[2..].iter().any(|&depth| depth != 0)
    }

    fn start_tag(&mut self, tag: &Tag, source: &Url) {
        let attr = |name| {
            tag.attrs
                .iter()
                .find(|attr| attr.name.local.as_ref() == name)
                .map_or("", |attr| attr.value.as_ref())
        };
        let payload = attr("data-payload");
        if !payload.is_empty() && self.payloads.len() < 20 {
            self.payloads.push(payload.to_owned());
        }
        let name = tag.name.as_ref();
        if let Some(index) = scope_index(name) {
            self.scopes[index] += 1;
        }
        if self.ignored() {
            return;
        }
        if matches!(name, "p" | "div" | "tr" | "h1" | "h2" | "h3" | "br") {
            self.text.push('\n');
        }
        if name == "h1" {
            self.heading = Some(String::new());
        }
        if name == "a" {
            let href = attr("href");
            let parts = ["data-d1", "data-d2", "data-d3", "data-path"].map(attr);
            let use_parts = matches!(href, "" | "#") && parts.iter().all(|part| !part.is_empty());
            let split = use_parts.then(|| parts.concat());
            self.anchor = source
                .join(split.as_deref().unwrap_or(href))
                .ok()
                .and_then(|url| {
                    let provider = provider(&url)?;
                    let context_at = self
                        .text
                        .char_indices()
                        .rev()
                        .nth(599)
                        .map_or(0, |(at, _)| at);
                    Some(Link {
                        url,
                        provider,
                        encoding: if use_parts {
                            "split_data_attributes"
                        } else {
                            "href"
                        },
                        label: String::new(),
                        context: clean(&self.text[context_at..]),
                    })
                });
        }
    }

    fn end_tag(&mut self, name: &str) {
        if !self.ignored() {
            if name == "a"
                && let Some(mut anchor) = self.anchor.take()
            {
                anchor.label = clean(&anchor.label);
                self.links.push(anchor);
            }
            if name == "h1"
                && let Some(heading) = self.heading.take()
            {
                let heading = clean(&heading);
                if !heading.is_empty() && self.first_heading.is_none() {
                    self.first_heading = Some(heading);
                }
            }
        }
        if let Some(index) = scope_index(name) {
            self.scopes[index] = self.scopes[index].saturating_sub(1);
        }
    }

    fn add_text(&mut self, text: &str) {
        if self.scopes[1] != 0 {
            self.title.push_str(text);
        }
        if self.ignored() || self.scopes[0] != 0 {
            return;
        }
        self.text.push_str(text);
        self.id_text.push_str(text);
        if let Some(anchor) = &mut self.anchor {
            anchor.label.push_str(text);
        }
        if let Some(heading) = &mut self.heading {
            heading.push_str(text);
        }
    }
}

struct PageTokens<'a> {
    source: &'a Url,
    page: RefCell<Page>,
}

impl TokenSink for PageTokens<'_> {
    type Handle = ();

    fn process_token(&self, token: Token, _: u64) -> TokenSinkResult<()> {
        let mut page = self.page.borrow_mut();
        match token {
            Token::CharacterTokens(text) => page.add_text(&text),
            Token::TagToken(tag) => {
                page.id_text.push(' ');
                let name = tag.name.as_ref();
                if tag.kind == TagKind::EndTag {
                    page.end_tag(name);
                } else {
                    page.start_tag(&tag, self.source);
                    if tag.self_closing {
                        page.end_tag(name);
                    } else {
                        let raw = match name {
                            "script" => Some(RawKind::ScriptData),
                            "style" => Some(RawKind::Rawtext),
                            "title" => Some(RawKind::Rcdata),
                            _ => None,
                        };
                        if let Some(raw) = raw {
                            return TokenSinkResult::RawData(raw);
                        }
                    }
                }
            }
            Token::CommentToken(_) | Token::DoctypeToken(_) => page.id_text.push(' '),
            Token::NullCharacterToken => page.add_text("\0"),
            _ => {}
        }
        TokenSinkResult::Continue
    }
}

fn tokenize(body: &str, source: &Url) -> Page {
    let input = BufferQueue::default();
    input.push_back(body.into());
    let tokenizer = Tokenizer::new(
        PageTokens {
            source,
            page: RefCell::default(),
        },
        Default::default(),
    );
    let _ = tokenizer.feed(&input);
    tokenizer.end();
    tokenizer.sink.page.into_inner()
}

fn parse_page(body: &str, source: &Url) -> serde_json::Map<String, Value> {
    let mut page = tokenize(body, source);
    let mut decoded = 0;
    for payload in std::mem::take(&mut page.payloads) {
        if payload.len() > PAGE_LIMIT {
            continue;
        }
        let Ok(raw) = STANDARD.decode(&payload) else {
            continue;
        };
        if raw.len() > PAGE_LIMIT {
            continue;
        }
        let Ok(fragment) = std::str::from_utf8(&raw) else {
            continue;
        };
        let extra = tokenize(fragment, source);
        page.links.extend(extra.links);
        page.id_text.push(' ');
        page.id_text.push_str(&extra.id_text);
        decoded += 1;
    }
    let title = page.first_heading.unwrap_or_else(|| clean(&page.title));
    let mut seen = HashSet::new();
    let mut options = Vec::new();
    for link in page.links {
        if !seen.insert(link.url.clone()) {
            continue;
        }
        let url = link.url.as_str();
        page.id_text.push(' ');
        page.id_text.push_str(url);
        options.push(json!({
            "url": url, "linkEncoding": link.encoding, "context": link.context,
            "label": link.label, "provider": link.provider,
            "multipartHint": MULTIPART.is_match(&format!("{} {url}", link.label)),
            "availabilityVerified": false,
        }));
    }
    let normalized = percent_decode_str(&page.id_text)
        .decode_utf8_lossy()
        .to_uppercase();
    let ids: BTreeSet<&str> = TITLE_ID
        .find_iter(&normalized)
        .map(|id| id.as_str())
        .collect();
    let platform_hints: BTreeSet<_> = ids
        .iter()
        .map(|id| if id.starts_with("PPSA") { "ps5" } else { "ps4" })
        .collect();
    let status = if !options.is_empty() {
        "candidate"
    } else if MISSING.is_match(&title) {
        "missing"
    } else {
        "no_provider_links"
    };
    let Value::Object(page) = json!({
        "title": title, "titleIds": ids, "platformHints": platform_hints,
        "options": options, "decodedPublicHtmlBlocks": decoded, "status": status,
        "needsIdentityAndFileReview": true,
    }) else {
        unreachable!();
    };
    page
}
