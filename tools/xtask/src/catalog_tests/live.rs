use super::wire::{WireArchives, string as message};
use super::*;

pub const CASES: &[Case] = &[
    ("live_pspkg_uses_only_the_selected_games_index", pspkg),
    (
        "live_artwork_handoffs_refetch_and_release_abandoned_requests",
        artwork,
    ),
    (
        "live_game_versions_use_the_selected_games_platform",
        versions,
    ),
];

const GAME: &str = "indexed-fixture";
const OTHER: &str = "different-fixture";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\nfixtureA";

fn game(id: &str, title: &str, index_id: &str, title_ids: &[&str]) -> Vec<u8> {
    let mut game = Vec::new();
    message(&mut game, 1, id);
    message(&mut game, 2, title);
    let mut listing = Vec::new();
    message(&mut listing, 1, index_id);
    message(&mut listing, 2, "ps5");
    message(&mut listing, 3, title);
    message(
        &mut listing,
        4,
        format!("https://pspkg.com/ps5/{id}-{index_id}.html"),
    );
    listing.extend([5 << 3, 1]); // MatchConfidence.Source
    message(&mut game, 8, listing);
    for title_id in title_ids {
        message(&mut game, 9, title_id);
    }
    message(&mut game, 10, "https://assets.example.com/art/icon.png");
    message(
        &mut game,
        11,
        "https://assets.example.com/art/thumbnail.png",
    );
    message(&mut game, 12, "https://assets.example.com/art/fallback.png");
    game
}

fn archive(server: &Fixture) -> Result<String> {
    let games = [
        game(GAME, "Indexed Fixture", "123", &["CUSA01234", "PPSA01234"]),
        game(OTHER, "Different Fixture", "456", &[]),
    ];
    WireArchives::new(1, [&games, &[], &[], &[]], 2, 0, 0)?.serve(server);
    Ok(server.url("/data/manifest.json"))
}

fn ready(service: &Driver) {
    until(
        Duration::from_secs(6),
        || call!(service, "catalogue"),
        |catalogue| rows(catalogue).iter().any(|row| row["gameId"] == GAME),
    );
}

fn pspkg(suite: &Suite) -> Result<()> {
    let server = Fixture::new()?;
    let manifest = archive(&server)?;
    let fixture = tempfile::tempdir()?;
    let service = suite.driver_with(
        fixture.path(),
        &[
            ("ORBIT_TEST_CATALOG_MANIFEST_URL", &manifest),
            ("ORBIT_TEST_PSPKG_PAGE_ORIGIN", &server.origin),
        ],
    )?;
    ready(&service);
    assert!(server.paths().iter().all(|path| path.starts_with("/data/")));
    let catalogue = call!(service, "catalogue");
    let selected = rows(&catalogue)
        .iter()
        .find(|row| row["gameId"] == GAME && row["platform"] == "ps5")
        .unwrap();
    let title = call!(service, "title-options", id = selected["id"]);
    assert_eq!(rows(&title["pspkg"])[0]["id"], "pspkg-ps5-123");
    assert!(server.paths().iter().all(|path| path.starts_with("/data/")));

    for (game, listing) in [
        (GAME, "pspkg-ps5-456"),
        (OTHER, "pspkg-ps5-123"),
        (GAME, "pspkg-ps4-123"),
        ("unknown", "pspkg-ps5-123"),
        (
            GAME,
            "https://pspkg.com/ps5/download-indexed-fixture-123.html",
        ),
    ] {
        assert_eq!(
            call!(service, "pspkg-live", gameId = game, releaseId = listing),
            json!({"allowed":false})
        );
    }
    assert!(server.paths().iter().all(|path| path.starts_with("/data/")));
    let path = "/ps5/download-indexed-fixture-123.html";
    let lookup = || {
        call!(
            service,
            "pspkg-live",
            gameId = GAME,
            releaseId = "pspkg-ps5-123"
        )
    };
    server.download(path, Reply::new(404, []));
    assert_eq!(lookup(), json!({"allowed":true,"status":"missing"}));
    server.download(
        path,
        Reply::html("<h2>Game PKG</h2><p>Awaiting verification</p>"),
    );
    assert_eq!(lookup()["status"], "interactive-verification");
    server.download(
        path,
        Reply::new(302, []).header("Location", "/ps5/download-different-fixture-456.html"),
    );
    let _ = lookup();
    // A same-path redirect also has to retain the selected game's ID.
    server.download(
        path,
        Reply::new(302, []).header("Location", &format!("{path}?id=456")),
    );
    let _ = lookup();
    same_items(
        server
            .paths()
            .iter()
            .filter(|p| !p.starts_with("/data/"))
            .map(String::as_str),
        [path, path, path, path],
    );
    Ok(())
}

fn artwork(suite: &Suite) -> Result<()> {
    let server = Fixture::new()?;
    let fixture = tempfile::tempdir()?;
    let manifest = archive(&server)?;
    let service = suite.driver_with(
        fixture.path(),
        &[
            ("ORBIT_TEST_CATALOG_MANIFEST_URL", &manifest),
            ("ORBIT_TEST_ART_ORIGIN", &server.origin),
        ],
    )?;
    ready(&service);
    server.download("/art/icon.png", Reply::new(404, []));
    server.download("/art/fallback.png", Reply::new(200, PNG));
    server.download("/art/thumbnail.png", Reply::new(200, PNG));
    let art = |game: &str, kind: &str, request: &str| {
        call!(
            service,
            "art",
            gameId = game,
            kind = kind,
            request = request,
            catalogueOnly = true,
            inspect = true
        )
    };
    let done = |game, kind, token| {
        until(
            Duration::from_secs(5),
            || art(game, kind, token),
            |row| row["code"] != 202,
        )
    };
    let inspect = |byte| json!({"code":200,"mime":"image/png","lastByte":byte});
    assert_eq!(art("unknown", "cover", "denied")["code"], 404);
    assert_eq!(
        call!(
            service,
            "art",
            url = "https://assets.example.com/art/icon.png",
            kind = "cover"
        ),
        404
    );
    assert_eq!(done(GAME, "cover", "first"), inspect(b'A'));
    assert_eq!(done(GAME, "thumbnail", "selected"), inspect(b'A'));
    let mut updated = PNG.to_owned();
    *updated.last_mut().unwrap() = b'B';
    server.download(
        "/art/icon.png",
        Reply::new(200, &updated).delay(Duration::from_millis(150)),
    );
    assert_eq!(art(GAME, "cover", "shared")["code"], 202);
    assert_eq!(art(GAME, "cover", "shared")["code"], 202);
    assert_eq!(done(GAME, "cover", "shared"), inspect(b'B'));
    assert_eq!(done(OTHER, "cover", "shared"), inspect(b'B'));
    assert_eq!(
        server
            .paths()
            .iter()
            .filter(|p| p.starts_with("/art/"))
            .map(String::as_str)
            .collect::<Vec<_>>(),
        [
            "/art/icon.png",
            "/art/fallback.png",
            "/art/thumbnail.png",
            "/art/icon.png",
            "/art/icon.png"
        ],
    );

    // Fill the queue with requests whose consumers leave. A visible thumbnail
    // can still load once those requests stop polling and their slots expire.
    server.download(
        "/art/icon.png",
        Reply::new(200, PNG).delay(Duration::from_secs(1)),
    );
    let full = (0..72)
        .map(|i| art(GAME, "cover", &format!("offscreen-{i}")))
        .filter(|row| row["code"] == 503)
        .count();
    assert!(full > 0);
    thread::sleep(Duration::from_secs(11));
    assert_eq!(done(GAME, "thumbnail", "after-offscreen"), inspect(b'A'));
    assert!(
        server
            .paths()
            .iter()
            .filter(|p| p.as_str() == "/art/icon.png")
            .count()
            < 24,
        "abandoned requests should not all reach the artwork origin",
    );
    assert!(!fixture.path().join("art-cache").exists());
    Ok(())
}

fn versions(suite: &Suite) -> Result<()> {
    let console5 = Fixture::new()?;
    let console4 = Fixture::new()?;
    let manifest = archive(&console5)?;
    let fixture = tempfile::tempdir()?;
    let service = suite.driver_with(
        fixture.path(),
        &[
            ("ORBIT_TEST_CATALOG_MANIFEST_URL", &manifest),
            ("ORBIT_TEST_ART_ORIGIN", &console5.origin),
            ("ORBIT_TEST_PROSPEROPATCHES_URL", &console5.origin),
            ("ORBIT_TEST_ORBISPATCHES_URL", &console4.origin),
        ],
    )?;
    ready(&service);
    let key = "a".repeat(64);
    console5.download(
        "/PPSA01234",
        Reply::html(format!(
            r#"<div id="dynpatch" data-titleid="PPSA01234" data-key="{key}"></div>"#
        )),
    );
    console4.download(
        "/CUSA01234",
        Reply::html(format!(
            r#"<div id="dynpatch" data-loadparams="{{'titleid':'CUSA01234','key':'{key}'}}"></div>"#
        )),
    );
    let reply = |id, patches| Reply::json(json!({"success":true,"titleid":id,"patches":patches}));
    let path = "/api/internal/loadpatches";
    console4.download(
        path,
        reply(
            "CUSA01234",
            json!([{"version":"02.09"},{"version":"02.10"}]),
        ),
    );
    console5.download(
        path,
        reply(
            "PPSA01234",
            json!([
                {"content_ver":"2.9.0"}, {"content_ver":"2.10.0"}, {"content_ver":"6.INVALID.000"},
            ]),
        ),
    );
    assert!(console4.paths().is_empty());
    assert!(
        console5
            .paths()
            .iter()
            .all(|path| path.starts_with("/data/"))
    );
    let version = |game, platform, request| {
        call!(
            service,
            "version",
            gameId = game,
            platform = platform,
            request = request
        )
    };
    assert_eq!(version(OTHER, "ps5", "bad-title"), json!({"code":404}));
    assert_eq!(version(GAME, "ps3", "bad-platform"), json!({"code":404}));
    let fetch = |platform, request| {
        until(
            Duration::from_secs(4),
            || version(GAME, platform, request),
            |row| row["code"] != 202,
        )
    };
    assert_eq!(
        fetch("ps4", "four"),
        json!({"code":200,"titleId":"CUSA01234","version":"02.10"})
    );
    assert_eq!(
        fetch("ps5", "five"),
        json!({"code":200,"titleId":"PPSA01234","version":"2.10.0"})
    );
    console5.download(
        path,
        reply("PPSA01234", json!([{"content_ver":"03.010.000"}])),
    );
    assert_eq!(
        fetch("ps5", "refetch"),
        json!({"code":200,"titleId":"PPSA01234","version":"03.010.000"})
    );
    assert_eq!(console4.paths(), ["/CUSA01234", path]);
    assert_eq!(
        console5
            .paths()
            .iter()
            .filter(|p| !p.starts_with("/data/"))
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["/PPSA01234", path, "/PPSA01234", path],
    );
    Ok(())
}
