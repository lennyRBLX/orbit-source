use anyhow::{Context, Result, ensure};
use clap::Parser;
use regex::Regex;
use reqwest::{Method, blocking::Client};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    net::{IpAddr, SocketAddr, TcpStream},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const NAME: &str = "Orbit isolated transfer benchmark";
const ARCHIVE: &str = "ppsa32557-ffpfsc";
const VIKING: &str = "ppsa04930-viking-exfat";
const K256: u32 = 256 * 1024;
const M1: u32 = 1024 * 1024;
const BASELINE: Config = Config("4-default", 4, 0, 0);
const TCP256: Config = Config("4-tcp256k", 4, K256, 0);
const TCP1M: Config = Config("4-tcp1m", 4, M1, 0);
const DEFAULT: &[Config] = &[
    Config("2-default", 2, 0, 0),
    BASELINE,
    TCP256,
    Config("4-tcp256k-curl256k", 4, K256, K256),
];
const EXTENDED: &[Config] = &[
    BASELINE,
    TCP256,
    Config("8-default", 8, 0, 0),
    Config("8-tcp256k", 8, K256, 0),
    Config("16-default", 16, 0, 0),
    Config("16-tcp256k", 16, K256, 0),
    TCP1M,
];
const FOLLOW_UP: &[Config] = &[
    TCP1M,
    EXTENDED[3],
    EXTENDED[5],
    EXTENDED[4],
    EXTENDED[2],
    BASELINE,
    TCP256,
];
const LONG: &[Config] = &[
    TCP1M,
    Config("8-tcp1m", 8, M1, 0),
    Config("16-tcp1m", 16, M1, 0),
];
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
const POLL_INTERVAL: Duration = Duration::from_secs(1);
const RESULT_LIMIT: u64 = 4 * 1024 * 1024;

#[derive(Parser)]
#[command(
    name = "cargo xtask console benchmark",
    about = "Measure a running, authenticated Orbit transfer benchmark on an owner-managed console.",
    after_help = "Start the matching project benchmark from the console's Payload Manager before running this command. Records are stored under .state/console-tests/. The benchmark service receives a stop request when the session ends."
)]
struct Args {
    /// Console IP address on the owner-managed local network.
    #[arg(long, value_parser = local_host)]
    host: IpAddr,
    /// Confirm explicit authorization from the console owner.
    #[arg(long)]
    confirm_console_execution: bool,
    /// Include 8 and 16 connections and a 1 MiB TCP buffer comparison.
    #[arg(long)]
    extended: bool,
    /// Start with the larger buffers and higher connection counts.
    #[arg(long)]
    follow_up: bool,
    /// Use 60-second, 512 MiB trials with 4, 8 and 16 connections.
    #[arg(long)]
    long_confirm: bool,
    /// Skip the VikingFile comparison.
    #[arg(long)]
    skip_viking: bool,
    /// Record a new attempt after the previous one has been cleaned up.
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..))]
    attempt: u32,
    /// Confirm on the console that the preceding service stopped and any staged diagnostic ELF was removed.
    #[arg(long)]
    confirm_previous_cleanup: bool,
    /// Generated header from the running diagnostic's build.
    #[arg(long, default_value = "build/generated/benchmark-secret.h")]
    secret_header: PathBuf,
    /// Owner's paired Orbit authentication JSON containing a token field.
    #[arg(long, default_value = ".state/console-tests/startup-test-auth.json")]
    orbit_auth: PathBuf,
    /// Local copy of the running diagnostic ELF, hashed into the record when supplied.
    #[arg(long)]
    payload: Option<PathBuf>,
}

fn local_host(input: &str) -> Result<IpAddr> {
    let host: IpAddr = input.parse().context("expected a console IP address")?;
    let local = match host {
        IpAddr::V4(ip) => ip.is_private() || ip.is_loopback() || ip.is_link_local(),
        IpAddr::V6(ip) => ip.is_unique_local() || ip.is_loopback(),
    };
    ensure!(
        local,
        "use an IP address on the owner-managed local network"
    );
    Ok(host)
}

fn benchmark_identity(path: &Path) -> Result<(String, String)> {
    let source = crate::read(path)?;
    let header =
        Regex::new(r#"(?m)^\s*#\s*define[ \t]+ORBIT_BENCHMARK_(ID|SECRET)[ \t]+"([a-f0-9]+)""#)?;
    let mut id = None;
    let mut secret = None;
    for definition in header.captures_iter(&source) {
        let field = if &definition[1] == "ID" {
            &mut id
        } else {
            &mut secret
        };
        ensure!(
            field.replace(definition[2].to_owned()).is_none(),
            "duplicate benchmark {} in {}",
            &definition[1],
            path.display()
        );
    }
    let prefix = || format!("reading benchmark identity from {}", path.display());
    Ok((id.with_context(prefix)?, secret.with_context(prefix)?))
}

fn payload_sha256(path: Option<&Path>) -> Result<Option<String>> {
    let fallback = Path::new("build/orbit_transfer_benchmark.elf");
    let Some(path) = path.or_else(|| fallback.is_file().then_some(fallback)) else {
        return Ok(None);
    };
    let mut file = File::open(path).with_context(|| format!("reading {}", path.display()))?;
    let mut magic = [0; 4];
    file.read_exact(&mut magic)?;
    ensure!(
        &magic == b"\x7fELF",
        "{} must be an ELF file",
        path.display()
    );
    let mut digest = Sha256::new();
    digest.update(magic);
    io::copy(&mut file, &mut digest)?;
    Ok(Some(format!("{:x}", digest.finalize())))
}

#[derive(Deserialize)]
struct OrbitAuth {
    token: String,
}

#[derive(Deserialize)]
struct Status {
    name: String,
    busy: bool,
    results: Vec<Value>,
}

struct Console {
    http: Client,
    benchmark: SocketAddr,
    orbit: SocketAddr,
    secret: String,
    orbit_token: String,
}

impl Console {
    fn request(
        &self,
        addr: SocketAddr,
        token: &str,
        route: &str,
        body: Option<&Value>,
        timeout: Duration,
    ) -> Result<reqwest::blocking::Response> {
        let method = if body.is_some() {
            Method::POST
        } else {
            Method::GET
        };
        let request = self
            .http
            .request(method, format!("http://{addr}{route}"))
            .timeout(timeout)
            .bearer_auth(token);
        let request = match body {
            Some(value) => request.json(value),
            None => request,
        };
        let response = request
            .send()
            .with_context(|| format!("request to {addr}{route}"))?;
        ensure!(
            response.status().is_success(),
            "{addr}{route} returned HTTP {}",
            response.status()
        );
        Ok(response)
    }

    fn get<T: serde::de::DeserializeOwned>(
        &self,
        addr: SocketAddr,
        token: &str,
        route: &str,
        timeout: Duration,
    ) -> Result<T> {
        let response = self.request(addr, token, route, None, timeout)?;
        let mut data = Vec::new();
        response.take(RESULT_LIMIT + 1).read_to_end(&mut data)?;
        ensure!(
            data.len() as u64 <= RESULT_LIMIT,
            "oversized response from {addr}{route}"
        );
        serde_json::from_slice(&data)
            .with_context(|| format!("invalid JSON response from {addr}{route}"))
    }

    fn status(&self, timeout: Duration) -> Result<Status> {
        let status: Status = self
            .get(self.benchmark, &self.secret, "/status", timeout)
            .context("start the matching project benchmark in the console's Payload Manager")?;
        ensure!(
            status.name == NAME,
            "the authenticated service is not the Orbit transfer benchmark"
        );
        Ok(status)
    }

    fn queue(&self) -> Result<Vec<Value>> {
        let jobs: Vec<Value> = self.get(
            self.orbit,
            &self.orbit_token,
            "/api/v1/downloads",
            REQUEST_TIMEOUT,
        )?;
        jobs.into_iter().map(|job| {
            ensure!(job["status"].is_string(), "download queue has a job without a status");
            Ok(json!({
                "id":job["id"], "status":job["status"], "received":job["received"],
                "total":job["total"], "releaseId":job["releaseId"], "storageId":job["storageId"],
            }))
        }).collect()
    }

    fn idle(&self) -> Result<Vec<Value>> {
        let queue = self.queue()?;
        ensure!(
            !queue.iter().any(|job| matches!(
                job["status"].as_str(),
                Some("downloading" | "verifying" | "queued" | "retrying")
            )),
            "Orbit has an active download queue"
        );
        let browser: Value = self.get(
            self.orbit,
            &self.orbit_token,
            "/api/v1/browser",
            REQUEST_TIMEOUT,
        )?;
        ensure!(
            browser["active"].as_bool() == Some(false),
            "provider browser is active or its state could not be verified"
        );
        Ok(queue)
    }

    fn trial(&self, previous: &[Value], body: &Value, timeout: Duration) -> Result<Value> {
        let deadline = Instant::now() + timeout;
        self.request(
            self.benchmark,
            &self.secret,
            "/run",
            Some(body),
            REQUEST_TIMEOUT,
        )?;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            ensure!(
                !remaining.is_zero(),
                "benchmark exceeded its response deadline"
            );
            let status = self.status(remaining.min(REQUEST_TIMEOUT))?;
            if let Some(result) = new_result(previous, &status)? {
                return Ok(result);
            }
            thread::sleep(POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now())));
        }
    }

    fn stop(&self) -> Result<()> {
        let request = self.request(
            self.benchmark,
            &self.secret,
            "/stop",
            Some(&json!({})),
            REQUEST_TIMEOUT,
        );
        // A successful shutdown may close the connection before sending a response.
        if let Err(error) = &request {
            ensure!(
                error.downcast_ref::<reqwest::Error>().is_some(),
                "{error:#}"
            );
        }
        let deadline = Instant::now() + Duration::from_secs(35);
        while Instant::now() < deadline {
            match TcpStream::connect_timeout(&self.benchmark, POLL_INTERVAL) {
                Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => return Ok(()),
                _ => thread::sleep(POLL_INTERVAL),
            }
        }
        request?;
        anyhow::bail!("benchmark port did not close after the authenticated stop request")
    }
}

fn new_result(previous: &[Value], status: &Status) -> Result<Option<Value>> {
    if status.busy || status.results == previous {
        return Ok(None);
    }
    let (result, earlier) = status
        .results
        .split_last()
        .context("benchmark lost its result history")?;
    ensure!(
        earlier == previous || previous.get(1..) == Some(earlier),
        "benchmark result history changed during the trial"
    );
    Ok(Some(result.clone()))
}

struct Record {
    path: PathBuf,
    data: Value,
}

impl Record {
    fn save(&self, new: bool) -> Result<()> {
        let mut temporary = tempfile::NamedTempFile::new_in(self.path.parent().unwrap())?;
        serde_json::to_writer_pretty(&mut temporary, &self.data)?;
        writeln!(temporary)?;
        temporary.as_file().sync_all()?;
        if new {
            temporary.persist_noclobber(&self.path).with_context(|| {
                format!(
                    "creating {} (each attempt can run once)",
                    self.path.display()
                )
            })?;
        } else {
            temporary
                .persist(&self.path)
                .with_context(|| format!("updating {}", self.path.display()))?;
        }
        Ok(())
    }
}

fn record_path(dir: &Path, id: &str, attempt: u32) -> PathBuf {
    let suffix = if attempt == 1 {
        String::new()
    } else {
        format!("-attempt{attempt}")
    };
    dir.join(format!("transfer-benchmark-{id}{suffix}.json"))
}

fn prior_cleanup(dir: &Path, id: &str, attempt: u32, owner_confirmed: bool) -> Result<()> {
    if attempt == 1 {
        ensure!(
            !owner_confirmed,
            "--confirm-previous-cleanup requires --attempt greater than 1"
        );
        return Ok(());
    }
    let path = record_path(dir, id, attempt - 1);
    let previous: Value = serde_json::from_str(&crate::read(&path)?)?;
    ensure!(
        previous["id"].as_str() == Some(id),
        "previous record has the wrong benchmark ID"
    );
    let stopped = previous["benchmarkStopped"].as_bool() == Some(true);
    let elf_handled = previous["attachedToRunningBenchmark"].as_bool() == Some(true)
        || previous["temporaryElfRemoved"].as_bool() == Some(true);
    ensure!(
        owner_confirmed || (stopped && elf_handled),
        "verify previous cleanup on the console, then use --confirm-previous-cleanup"
    );
    Ok(())
}

#[derive(Clone, Copy)]
struct Config(&'static str, u32, u32, u32);

impl Config {
    fn body(self, release: &str, long: bool) -> Value {
        let Self(_, connections, socket, curl) = self;
        json!({
            "releaseId": release, "connections": connections, "socketBuffer": socket, "curlBuffer": curl,
            "bytes": if long { 512 * M1 } else { 128 * M1 }, "seconds": if long { 60 } else { 20 },
        })
    }

    fn accepts(self, result: &Value, body: &Value) -> bool {
        let Self(_, connections, socket, curl) = self;
        result["connections"].as_u64() == Some(connections.into())
            && result["socketBufferRequested"].as_u64() == Some(socket.into())
            && result["curlBufferRequested"].as_u64() == Some(curl.into())
            && result["bytes"]
                .as_u64()
                .zip(body["bytes"].as_u64())
                .is_some_and(|(bytes, limit)| bytes > 0 && bytes <= limit)
            && result["ranges"].as_array().is_some_and(|ranges| {
                !ranges.is_empty()
                    && ranges
                        .iter()
                        .all(|range| range["validated"].as_bool() == Some(true))
            })
            && result["writerSucceeded"].as_bool() == Some(true)
            && result["curlCode"]
                .as_i64()
                .is_some_and(|code| code == 0 || result["timeLimitReached"].as_bool() == Some(true))
            && result["MBps"]
                .as_f64()
                .is_some_and(|speed| speed.is_finite() && speed >= 0.0)
    }
}

fn final_speed(result: &Value) -> Option<f64> {
    let samples = result["speedSamples"].as_array()?;
    let points: Vec<(f64, f64)> = samples
        .iter()
        .map(|point| Some((point["seconds"].as_f64()?, point["bytes"].as_f64()?)))
        .collect::<Option<_>>()?;
    let &(end, end_bytes) = points.last()?;
    let start = (end - 10.0).max(0.0);
    if end <= start
        || points
            .windows(2)
            .any(|w| w[0].0 > w[1].0 || w[0].1 > w[1].1)
    {
        return None;
    }
    let (before_time, before_bytes) = points
        .iter()
        .rev()
        .copied()
        .find(|p| p.0 <= start)
        .unwrap_or(points[0]);
    let (after_time, after_bytes) = points
        .iter()
        .copied()
        .find(|p| p.0 >= start)
        .unwrap_or((end, end_bytes));
    let fraction = if after_time > before_time {
        (start - before_time) / (after_time - before_time)
    } else {
        0.0
    };
    let start_bytes = before_bytes + fraction * (after_bytes - before_bytes);
    Some((end_bytes - start_bytes) / (end - start) / 1e6)
}

fn retry_delay(result: &Value, now: f64) -> Result<Option<Duration>> {
    if !matches!(result["preflightStatus"].as_u64(), Some(500 | 502 | 504)) {
        return Ok(None);
    }
    let delay = (result["retryAt"].as_f64().unwrap_or(0.0) - now).max(60.0);
    ensure!(
        delay <= 120.0,
        "provider requested a longer wait than this session allows"
    );
    Ok(Some(Duration::from_secs_f64(delay)))
}

fn trial(
    console: &Console,
    record: &mut Record,
    config: Config,
    release: &str,
    long: bool,
) -> Result<()> {
    let body = config.body(release, long);
    let label = config.0;
    let timeout = Duration::from_secs(if long { 160 } else { 95 });
    for retry in [false, true] {
        console.idle()?;
        let previous = console.status(REQUEST_TIMEOUT)?;
        ensure!(!previous.busy, "the authenticated benchmark is busy");
        record.data["pendingTrial"] = json!({"label": label, "request": body, "retry": retry});
        record.save(false)?;
        let mut result = console.trial(&previous.results, &body, timeout)?;
        ensure!(result.is_object(), "benchmark returned an invalid sample");
        let valid = config.accepts(&result, &body);
        if let Some(speed) = final_speed(&result) {
            result["last10sNetworkMBps"] = json!(speed);
        }
        result["label"] = json!(label);
        result["validSample"] = json!(valid);
        let samples = record.data["samples"].as_array_mut().unwrap();
        samples.push(result.clone());
        let sample_number = samples.len();
        record.data.as_object_mut().unwrap().remove("pendingTrial");
        record.save(false)?;
        let buffers: Vec<&Value> = result["ranges"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|range| &range["socketBufferAfter"])
            .collect();
        println!(
            "{}",
            json!({
                "sample": sample_number, "label": label, "MBps": result["MBps"], "bytes": result["bytes"],
                "socketBuffers": buffers, "bufferWaitSeconds": result["bufferWaitSeconds"], "error": result["error"],
            })
        );
        ensure!(
            result["temporaryFileRemoved"].as_bool() == Some(true),
            "temporary file cleanup was not confirmed"
        );
        if valid {
            thread::sleep(Duration::from_secs(2));
            return Ok(());
        }
        if !retry {
            let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs_f64();
            if let Some(delay) = retry_delay(&result, now)? {
                println!(
                    "HTTP {}. Waiting {:.0}s before one retry.",
                    result["preflightStatus"],
                    delay.as_secs_f64()
                );
                thread::sleep(delay);
                continue;
            }
        }
        anyhow::bail!("file validation or transfer failed for {label}");
    }
    unreachable!()
}

fn median(samples: &[Value], label: &str) -> f64 {
    let mut speeds: Vec<_> = samples
        .iter()
        .filter(|r| r["label"].as_str() == Some(label) && r["validSample"].as_bool() == Some(true))
        .filter_map(|r| r["MBps"].as_f64())
        .collect();
    speeds.sort_by(f64::total_cmp);
    let middle = speeds.len() / 2;
    if speeds.len() % 2 == 0 {
        speeds[middle - 1] / 2.0 + speeds[middle] / 2.0
    } else {
        speeds[middle]
    }
}

fn best(configs: &[Config], samples: &[Value]) -> Config {
    *configs
        .iter()
        .rev()
        .max_by(|left, right| median(samples, left.0).total_cmp(&median(samples, right.0)))
        .unwrap()
}

fn compare(console: &Console, record: &mut Record, args: &Args) -> Result<()> {
    let mut configs = if args.long_confirm {
        LONG
    } else if args.follow_up {
        FOLLOW_UP
    } else if args.extended {
        EXTENDED
    } else {
        DEFAULT
    }
    .to_vec();
    for &config in configs.iter().chain(configs.iter().rev()) {
        trial(console, record, config, ARCHIVE, args.long_confirm)?;
    }
    if !(args.long_confirm || args.follow_up || args.extended) {
        let Config(_, _, socket, curl) =
            best(&configs[1..], record.data["samples"].as_array().unwrap());
        let extra = [
            Config("8-default", 8, 0, 0),
            Config("8-best-buffers", 8, socket, curl),
        ];
        for &config in extra.iter().chain(extra.iter().rev()) {
            trial(console, record, config, ARCHIVE, false)?;
        }
        configs.extend(extra);
    }
    let samples = record.data["samples"].as_array().unwrap();
    let Config(label, connections, socket, curl) = best(&configs, samples);
    record.data["archiveMedianMBps"] = configs
        .iter()
        .map(|config| (config.0.to_owned(), json!(median(samples, config.0))))
        .collect::<serde_json::Map<_, _>>()
        .into();
    record.data["archiveWinner"] = json!([label, connections, socket, curl]);
    record.save(false)?;
    if !args.skip_viking {
        let viking = [
            Config("viking-4-default", 4, 0, 0),
            Config("viking-archive-winner", connections, socket, curl),
        ];
        for &config in viking.iter().chain(viking.iter().rev()) {
            trial(console, record, config, VIKING, args.long_confirm)?;
        }
    }
    Ok(())
}

pub fn run(argv: &[&str]) -> Result<()> {
    let args = Args::parse_from(
        std::iter::once("cargo xtask console benchmark").chain(argv.iter().copied()),
    );
    ensure!(
        args.confirm_console_execution,
        "console execution requires --confirm-console-execution"
    );
    let dir = Path::new(".state/console-tests");
    let (id, secret) = benchmark_identity(&args.secret_header)?;
    prior_cleanup(dir, &id, args.attempt, args.confirm_previous_cleanup)?;
    let path = record_path(dir, &id, args.attempt);
    ensure!(
        !path.try_exists()?,
        "{} already exists (each attempt can run once)",
        path.display()
    );
    let hash = payload_sha256(args.payload.as_deref())?;
    let auth: OrbitAuth = serde_json::from_str(&crate::read(&args.orbit_auth)?)
        .context("reading paired Orbit token")?;
    ensure!(
        !auth.token.is_empty() && auth.token.bytes().all(|byte| byte.is_ascii_graphic()),
        "invalid paired Orbit token"
    );
    let console = Console {
        http: Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()?,
        benchmark: SocketAddr::new(args.host, 34179),
        orbit: SocketAddr::new(args.host, 34177),
        secret,
        orbit_token: auth.token,
    };
    let queue = console.idle()?;
    ensure!(
        !console.status(REQUEST_TIMEOUT)?.busy,
        "the authenticated benchmark is busy"
    );
    fs::create_dir_all(dir)?;
    let mut record = Record {
        path,
        data: json!({
            "id": id, "attempt": args.attempt, "sha256": hash, "beforeQueue": queue,
            "attachedToRunningBenchmark": true, "previousCleanupOwnerConfirmed": args.confirm_previous_cleanup,
            "benchmarkStopped": false, "samples": [],
        }),
    };
    record.save(true)?;
    println!("Recording session in {}", record.path.display());
    let result = compare(&console, &mut record, &args);
    if let Err(error) = &result {
        record.data["error"] = json!(format!("{error:#}"));
    }
    let cleanup = console.stop();
    record.data["benchmarkStopped"] = json!(cleanup.is_ok());
    if let Err(error) = &cleanup {
        record.data["cleanupError"] = json!(format!("{error:#}"));
    }
    let queue = console.queue();
    match &queue {
        Ok(after) => {
            record.data["queuePreserved"] = json!(record.data["beforeQueue"] == json!(after));
            record.data["afterQueue"] = json!(after);
        }
        Err(error) => record.data["afterQueueError"] = json!(format!("{error:#}")),
    }
    record.save(false)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "archiveMedianMBps": record.data["archiveMedianMBps"], "archiveWinner": record.data["archiveWinner"],
            "benchmarkStopped": record.data["benchmarkStopped"], "queuePreserved": record.data["queuePreserved"],
            "error": record.data["error"], "cleanupError": record.data["cleanupError"],
        }))?
    );
    result?;
    cleanup?;
    queue?;
    ensure!(
        record.data["queuePreserved"].as_bool() == Some(true),
        "Orbit queue changed during the session"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_new_samples_in_append_only_and_rolling_history() -> Result<()> {
        let previous = [json!(1), json!(2)];
        let mut status = Status {
            name: NAME.into(),
            busy: true,
            results: vec![json!(1), json!(2), json!(3)],
        };
        assert_eq!(new_result(&previous, &status)?, None);
        status.busy = false;
        assert_eq!(new_result(&previous, &status)?, Some(json!(3)));
        status.results.remove(0);
        assert_eq!(new_result(&previous, &status)?, Some(json!(3)));
        status.results.push(json!(4));
        assert!(new_result(&previous, &status).is_err());
        Ok(())
    }

    #[test]
    fn applies_single_retry_window_only_to_transient_provider_errors() -> Result<()> {
        assert_eq!(
            retry_delay(&json!({"preflightStatus": 429}), 1_000.0)?,
            None
        );
        assert_eq!(
            retry_delay(&json!({"preflightStatus": 502}), 1_000.0)?,
            Some(Duration::from_secs(60))
        );
        assert_eq!(
            retry_delay(&json!({"preflightStatus": 504, "retryAt": 1_106}), 1_000.0)?,
            Some(Duration::from_secs(106))
        );
        assert!(retry_delay(&json!({"preflightStatus": 500, "retryAt": 1_121}), 1_000.0).is_err());
        Ok(())
    }

    #[test]
    fn preserves_cleanup_checks_for_existing_python_records() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = record_path(dir.path(), "a123", 1);
        let mut record = Record {
            path,
            data: json!({"id": "a123", "benchmarkStopped": true, "temporaryElfRemoved": false}),
        };
        record.save(true)?;
        assert!(prior_cleanup(dir.path(), "a123", 2, false).is_err());
        assert!(record.save(true).is_err());
        assert!(prior_cleanup(dir.path(), "a123", 2, true).is_ok());
        record.data["temporaryElfRemoved"] = json!(true);
        record.save(false)?;
        assert!(prior_cleanup(dir.path(), "a123", 2, false).is_ok());
        Ok(())
    }
}
