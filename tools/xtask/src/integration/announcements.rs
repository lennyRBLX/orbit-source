use super::{Fixture, Service, str_at, wait};
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::{fs, net::TcpListener, path::Path};

pub fn announcements() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let drive = root.join("drive/homebrew");
    fs::create_dir_all(&drive)?;
    fs::create_dir(root.join("state"))?;
    let cache = root.join("state/announcements.json");
    let fixture = Fixture::start(&drive)?;
    fs::write(
        &cache,
        br#"{"announcements":[{"id":"cached","title":"Previous notice"}]}"#,
    )?;

    let mut service = start(root, &fixture)?;
    let system = service.call("/system", None)?;
    let version = str_at(&system, "version")?;
    let primary = json!({
        "id":"live",
        "title":"Live notice",
        "message":"Details",
        "startsAt":"2020-02-29T23:59:59Z",
        "endsAt":"2200-12-31",
        "minVersion":version,
        "maxVersion":version,
        "ignored":"other feed fields stay private",
        "translations":{
            "pt-BR":{"title":"Olá","message":"","unknown":true},
            "zh-Hans":{"title":"提醒","message":"详情"},
            "bad-lang-tag":{"title":"Bad code"},
            "es":{"title":""},
            "de":{"title":"Line\nbreak"}
        }
    });
    let mut notices = vec![
        json!({"id":"live","title":"Future duplicate","startsAt":"2200-01-01"}),
        primary,
        json!({"id":"live","title":"Active duplicate"}),
        json!({"id":"non-leap","title":"Invalid date","startsAt":"2100-02-29"}),
        json!({"id":"expired","title":"Expired notice","endsAt":"2020-01-01"}),
        json!({"id":"version","title":"Invalid bound","minVersion":"1.2.3-rc.1"}),
        json!({"id":"too-new","title":"Outside version range","minVersion":"999999.0.0"}),
        json!({"id":"too-old","title":"Outside version range","maxVersion":"0.0.0"}),
        json!({"id":"long","title":"é".repeat(61)}),
        json!({"id":"-invalid","title":"Invalid ID"}),
        json!({"id":"bad-message","title":"Invalid message","message":null}),
    ];
    notices.extend((1..=12).map(|n| json!({"id":format!("notice-{n}"),"title":"Other notice"})));
    let valid_body = serde_json::to_vec(&json!({"announcements": notices}))?;
    reply(&fixture, 200, valid_body.clone());

    let initial = service.call("/announcements", None)?;
    ensure!(initial["refreshing"] == true);
    ensure!(initial["announcements"] == json!([{"id":"cached","title":"Previous notice"}]));

    let current = idle(&service)?;
    let items = current["announcements"].as_array().unwrap();
    ensure!(items.len() == 10);
    ensure!(
        items[0]
            == json!({
                "id":"live",
                "title":"Live notice",
                "message":"Details",
                "translations":{
                    "pt-BR":{"title":"Olá"},
                    "zh-Hans":{"title":"提醒","message":"详情"}
                }
            })
    );
    ensure!(items[9]["id"] == "notice-9");
    ensure!(service.call("/announcements", None)? == current);
    ensure!(fixture.provider.lock().unwrap().announcement_requests == 1);
    ensure!(fs::read(&cache)? == valid_body);
    ensure!(!root.join("state/announcements.json.tmp").exists());
    service.stop()?;

    // Oversize, malformed and non-success responses must preserve the last valid cache.
    for (status, body) in [
        (200, b"{}".to_vec()),
        (
            200,
            [b"{\"announcements\":[]}".as_slice(), &[b' '; 65_536]].concat(),
        ),
        (503, b"{\"announcements\":[]}".to_vec()),
    ] {
        reply(&fixture, status, body);
        let mut service = start(root, &fixture)?;
        let cached = service.call("/announcements", None)?;
        ensure!(cached["refreshing"] == true);
        ensure!(cached["announcements"] == current["announcements"]);
        ensure!(idle(&service)? == current);
        ensure!(fs::read(&cache)? == valid_body);
        service.stop()?;
    }

    reply(&fixture, 404, Vec::new());
    let mut service = start(root, &fixture)?;
    let cached = service.call("/announcements", None)?;
    ensure!(cached["announcements"] == current["announcements"]);
    ensure!(idle(&service)?["announcements"] == json!([]));
    ensure!(!cache.exists());
    service.stop()?;

    println!("Announcement filtering, refresh, cache fallback, restart and removal passed");
    Ok(())
}

fn start(root: &Path, fixture: &Fixture) -> Result<Service> {
    let port = TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port();
    Service::start(root, fixture, port, false)
}

fn reply(fixture: &Fixture, status: u16, body: Vec<u8>) {
    fixture.provider.lock().unwrap().announcement_reply = Some((status, body));
}

fn idle(service: &Service) -> Result<Value> {
    wait(|| {
        let response = service.call("/announcements", None)?;
        Ok((response["refreshing"] == false).then_some(response))
    })
}
