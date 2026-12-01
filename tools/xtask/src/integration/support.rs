use super::{Fixture, Service, str_at};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{fs, net::TcpListener, path::Path};

const CRYPTO_URL: &str =
    "https://github.com/saawant12/orbit-store-ps5/issues/131#user-content-support-with-crypto";

pub fn support() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let drive = root.join("drive/homebrew");
    fs::create_dir_all(&drive)?;
    let state = root.join("state");
    fs::create_dir(&state)?;
    let cache = state.join("funding.yml");
    let fixture = Fixture::start(&drive)?;

    let mut service = start(root, &fixture)?;
    let fallback = service.call("/support", None)?;
    check_links(&fallback, &[("Support with crypto", CRYPTO_URL)])?;
    ensure!(service.call("/support", None)? == fallback);
    ensure!(fixture.provider.lock().unwrap().funding_requests == 1);
    ensure!(!cache.exists());
    service.stop()?;

    let yaml = br#"---
github: ['first', second, first] # keep publication order
custom:
  - 'https://example.com/path?q=a,b#anchor'
  - https://github.com/sponsors/first
  - http://example.com/insecure
  - https://example.LOCAL/private
  - https://user@example.com/credentials
  - https://127.0.0.1/private
  - https://example.com:443/port
ko_fi: author
patreon: ../traversal
"#;
    reply(&fixture, 200, yaml.to_vec());
    let mut service = start(root, &fixture)?;
    let live = service.call("/support", None)?;
    check_links(
        &live,
        &[
            ("GitHub Sponsors", "https://github.com/sponsors/first"),
            ("GitHub Sponsors", "https://github.com/sponsors/second"),
            ("example.com", "https://example.com/path?q=a,b#anchor"),
            ("Ko-fi", "https://ko-fi.com/author"),
        ],
    )?;
    ensure!(fs::read(&cache)? == yaml);
    ensure!(!state.join("funding.yml.tmp").exists());
    service.stop()?;

    for (code, body) in [
        (200, b"custom: https://127.0.0.1/\n".to_vec()),
        (200, [b"github: bad\n".as_slice(), &[b' '; 16_384]].concat()),
        (503, b"github: bad\n".to_vec()),
    ] {
        reply(&fixture, code, body);
        let mut service = start(root, &fixture)?;
        ensure!(service.call("/support", None)? == live);
        ensure!(fs::read(&cache)? == yaml);
        service.stop()?;
    }

    println!("Support ordering, URL validation, QR data, refresh and cache fallback passed");
    Ok(())
}

fn check_links(response: &Value, expected: &[(&str, &str)]) -> Result<()> {
    let links = response["links"]
        .as_array()
        .context("missing support links")?;
    ensure!(links.len() == expected.len());
    for (link, &(label, url)) in links.iter().zip(expected) {
        ensure!(str_at(link, "label")? == label && str_at(link, "url")? == url);
        let qr = link["qr"].as_array().context("missing support QR matrix")?;
        ensure!((21..=77).contains(&qr.len()) && qr.len() % 4 == 1);
        ensure!(qr.iter().all(|row| {
            row.as_str().is_some_and(|row| {
                row.len() == qr.len() && row.bytes().all(|byte| matches!(byte, b'0' | b'1'))
            })
        }));
    }
    Ok(())
}

fn start(root: &Path, fixture: &Fixture) -> Result<Service> {
    let port = TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port();
    Service::start(root, fixture, port, false)
}

fn reply(fixture: &Fixture, status: u16, body: Vec<u8>) {
    fixture.provider.lock().unwrap().funding_reply = Some((status, body));
}
