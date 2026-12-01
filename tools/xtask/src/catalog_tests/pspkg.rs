use super::*;

pub const CASES: &[Case] = &[
    (
        "pspkg_general_sources_exclude_arabic_and_keep_platforms_separate",
        general_sources,
    ),
    (
        "pspkg_links_keep_prefilter_edition_and_part_diagnostics",
        link_diagnostics,
    ),
    (
        "pspkg_classifies_scoped_groups_bundles_and_unlabelled_mirrors",
        group_classification,
    ),
    (
        "pspkg_filters_ads_in_public_and_verified_html",
        ad_filtering,
    ),
    (
        "pspkg_handoff_accepts_provider_pages_or_verifiable_file_candidates",
        handoff_candidates,
    ),
    (
        "pspkg_verified_session_keeps_cookies_and_post_on_one_endpoint",
        verified_session,
    ),
    (
        "pspkg_verified_download_routes_stay_bound_to_the_selected_listing",
        verified_download_routes,
    ),
    (
        "pspkg_public_routes_report_challenge_missing_and_unsafe_redirects",
        public_route_status,
    ),
    (
        "pspkg_job_persists_stable_page_and_separate_provider",
        saved_job,
    ),
    (
        "provider_forms_and_consistent_cyberpunk_mapping",
        provider_forms,
    ),
];

fn general_sources(suite: &Suite) -> Result<()> {
    let entry = |id, category, page, title_id| {
        json!({
            "id":id,"title":id,"titleId":title_id,"category":category,
            "description":format!("Public listing.\nSource: https://pspkg.com/{page}\nFirmware compatibility not verified."),
            "downloadLinks":[link("PKG", format!("https://example.org/{id}.pkg"))],
        })
    };
    let ps5 = entry("pspkg-012345abcdef", "PS5", "ps5/a-game-123.html", "");
    let ps4 = entry(
        "pspkg-abcdef012345",
        "PS4",
        "ps4/another-game-456.html",
        "CUSA12345",
    );
    let arabic = entry(
        "pspkg-arabic-77e84b9af10e1f00",
        "PS5",
        "arabic-games/arabic-789.html",
        "",
    );
    let mislabeled = entry(
        "pspkg-fedcba987654",
        "PS5",
        "arabic-games/other-789.html",
        "",
    );
    let feed = json!({"packages":[ps5, ps4, arabic, mislabeled]});
    let dir = tempfile::tempdir()?;
    let service = suite.driver(dir.path())?;
    for (id, platform, expected) in [
        ("pspkg-ps5", "ps5", "P5012345abcdef"),
        ("pspkg-ps4", "ps4", "CUSA12345"),
    ] {
        let parsed = call!(service, "parse", source = id, feed = feed);
        assert_eq!(parsed["code"], 0);
        assert_eq!(parsed["skipped"], 0);
        let [release] = rows(&parsed["releases"]) else {
            panic!("expected one release: {parsed}")
        };
        assert_eq!(release["titleId"], expected);
        assert_eq!(release["platform"], platform);
    }
    assert_eq!(
        call!(
            service,
            "parse",
            source = "pspkg-ps5",
            feed = json!({"packages":[arabic]})
        )["releases"],
        json!([])
    );
    Ok(())
}

fn link_diagnostics(suite: &Suite) -> Result<()> {
    let html = concat!(
        r#"<section><h3>Game PKG PPSA12345 v2.31 EUR 54.25 GB</h3>"#,
        r#"<a href="https://vikingfile.com/f/game123456">VikingFile</a>"#,
        r#"<a href="https://rootz.so/d/mirror">Rootz</a></section>"#,
        r#"<section><h3>Game PKG ZSTD</h3><a href="https://datanodes.to/abcd12345678">Download</a></section>"#,
        r#"<section><h3>Game PKG</h3><a href="https://filekeeper.net/abcd12345678">Part 1</a></section>"#,
        r#"<section><h3>Update PKG</h3><a href="https://rootz.so/d/update">Update</a></section>"#,
        r#"<section><h3>Game PFS</h3><a href="https://files.example.org/Game.ffpfs">Download</a></section>"#,
        r#"<section><h3>Game FFPKG</h3><a href="https://files.example.org/Game.ffpkg">Download</a></section>"#,
    );
    let dir = tempfile::tempdir()?;
    let service = suite.driver(dir.path())?;
    let links = call!(service, "pspkg-links", html = html);
    let links = rows(&links);
    assert_eq!(
        links
            .iter()
            .map(|r| text(&r["filterReason"]))
            .collect::<Vec<_>>(),
        ["", "", "unsupported-format", "multipart", "", "", ""]
    );
    assert_eq!(links[4]["contentKind"], "addon");
    assert_eq!(links[4]["metadataEligible"], true);
    assert_eq!(links[0]["titleId"], "PPSA12345");
    assert_eq!(links[0]["version"], "2.31");
    assert_eq!(links[0]["sizeEstimateBytes"], 54_250_000_000i64);
    assert!(text(&links[2]["edition"]).contains("ZSTD"));
    for (row, filename, format) in [
        (&links[5], "Game.ffpfs", "FFPFS"),
        (&links[6], "Game.ffpkg", "FFPKG"),
    ] {
        assert_eq!(row["filename"], filename);
        assert_eq!(row["format"], format);
    }
    Ok(())
}

fn group_classification(suite: &Suite) -> Result<()> {
    let html = concat!(
        r#"<section class="dpx-edition"><header><span class="dpx-edition-title">"#,
        r#"The Last of Us Part II · Game + DLC</span></header><div class="dpx-edition-body">"#,
        r#"<a href="https://rootz.so/d/bundle">Mirror</a>"#,
        r#"<div><h4 class="dpx-group-label">Backports</h4>"#,
        r#"<a href="https://rootz.so/d/backport" download="Game.pkg">Download Game</a></div>"#,
        r#"<p>DLC <a href="https://rootz.so/d/dlc-mirror">Mirror</a></p>"#,
        r#"<a href="https://rootz.so/d/patch" download="Title-Patch.pkg">Mirror</a>"#,
        r#"<a href="https://rootz.so/d/game">Mirror</a></div></section>"#,
        r#"<section class="dpx-edition-body"><a href="https://rootz.so/d/misc">Mirror</a></section>"#,
    );
    let dir = tempfile::tempdir()?;
    let service = suite.driver(dir.path())?;
    let result = call!(service, "pspkg-links", html = html);
    let links = rows(&result);
    assert_eq!(
        links
            .iter()
            .map(|r| text(&r["contentKind"]))
            .collect::<Vec<_>>(),
        ["game", "addon", "addon", "addon", "game", "unknown"]
    );
    assert!(links.iter().all(|r| r["metadataEligible"] == true));
    assert_eq!(links[1]["group"], "Backports");
    assert!(links[4].get("group").is_none());
    assert!(links[5].get("edition").is_none());
    let many = format!(
        r#"<section class="dpx-edition-body">{}</section>"#,
        (0..75)
            .map(|i| format!(r#"<a href="https://rootz.so/d/mirror-{i}">Mirror</a>"#))
            .collect::<String>()
    );
    assert_eq!(rows(&call!(service, "pspkg-links", html = many)).len(), 75);
    let handoff = "/ps5/download.php?link_id=12&amp;game_id=123&amp;edition_id=3";
    let other = handoff.replace("game_id=123", "game_id=999");
    let external = "https://mega.nz/file/example#fixture-key";
    let scoped = format!(
        concat!(
            r#"<section class="dpx-edition-body"><a href="{}">Mirror</a>"#,
            r#"<a href="{}">Other title</a><a href="{}">MEGA</a>"#,
            r#"<a href="https://127.0.0.1/private">Other</a></section>"#,
        ),
        handoff, other, external
    );
    let result = call!(service, "pspkg-links", html = scoped);
    let [bound, manual] = rows(&result) else {
        panic!("expected two links: {result}")
    };
    assert_eq!(bound["intermediate"], true);
    assert_eq!(bound["metadataEligible"], false);
    assert_eq!(manual["url"], external);
    assert_eq!(manual["externalPage"], true);
    assert_eq!(manual["metadataEligible"], false);
    Ok(())
}

fn ad_filtering(suite: &Suite) -> Result<()> {
    let provider = "https://vikingfile.com/f/game123456";
    let direct = "https://files.example.org/Title.PKG?token=fixture";
    let handoff = "https://pspkg.com/ps5/download.php?game_id=123&edition_id=5&link_id=42";
    let ads = concat!(
        r#"<a href="https://ads.example/download">Download</a>"#,
        r#"<a href="https://vikingfile.com.ads.example/f/game123456">Download</a>"#,
        r#"<a href="https://ads.example/click?next=Title.pkg">Download</a>"#,
        r#"<a href="https://ads.example/game.pkg.html">Download</a>"#,
        r#"<a href="/ps5/advert?next=/download.php?game_id=123">Download</a>"#,
    );
    let public = format!(
        concat!(
            r#"<section><h3>اللعبة</h3><p><img alt=""><a href="{}">VikingFile</a></p>{}</section>"#,
            r#"<section><a href="{}">Game PKG</a></section>"#,
            r#"<aside><a href="https://vikingfile.com/f/other12345">Download</a></aside>"#,
            r#"<section><a href="https://rootz.so/d/unrelated">Download</a>{} Game</section>"#,
            r#"<p>Game PKG <a href="{}">Verify</a></p>"#,
        ),
        provider,
        ads,
        direct,
        "x".repeat(351),
        handoff
    );
    let verified = format!(
        r#"<div>{ads}<a href="{provider}">VikingFile</a><a href="{}">Provider</a></div>"#,
        handoff.replace('&', "&amp;")
    );
    let dir = tempfile::tempdir()?;
    let service = suite.driver(dir.path())?;
    let links = call!(service, "pspkg-links", html = public);
    assert_eq!(
        rows(&links)
            .iter()
            .map(|r| text(&r["url"]))
            .collect::<Vec<_>>(),
        [provider, direct]
    );
    assert!(rows(&links).iter().all(|r| r["metadataEligible"] == true));
    assert_eq!(links[1]["filename"], "Title.PKG");
    let links = call!(
        service,
        "pspkg-links",
        html = verified,
        heading = "PPSA12345 Game PKG"
    );
    assert_eq!(
        rows(&links)
            .iter()
            .map(|r| text(&r["url"]))
            .collect::<Vec<_>>(),
        [provider, handoff]
    );
    assert_eq!(links[1]["intermediate"], true);
    Ok(())
}

fn handoff_candidates(suite: &Suite) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let service = suite.driver(dir.path())?;
    for (url, expected) in [
        ("https://vik1ngf1le.online/f/54VHFcPHGM", true),
        ("https://vikingfile.com/f/not-a-file", false),
        ("https://files.example.org/game.pkg?token=abc", true),
        ("https://pspkg.com/ps5/game.pkg", false),
        ("https://files.example.org/landing", false),
    ] {
        assert_eq!(
            call!(service, "pspkg-candidate", url = url),
            expected,
            "{url}"
        );
    }
    Ok(())
}

fn verified_session(suite: &Suite) -> Result<()> {
    let server = Fixture::new()?;
    let path = "/ps5/download.php?game_id=123&edition_id=5&link_id=42";
    let endpoint = format!("{path}&browser_type=other");
    let provider = "https://vikingfile.com/f/game123456";
    let page = server.url("/ps5/download-fixture-123.html");
    server.download(
        &endpoint,
        Reply::html(r#"<script>const CSRF_TOKEN = "fixture"; const TOTAL = 0;</script>"#)
            .header("Set-Cookie", "verification=fixture; Path=/ps5"),
    );
    server.post(
        &endpoint,
        Reply::json(json!({"success":true,"url":provider})),
    );
    let directory = tempfile::tempdir()?;
    let service = suite.driver(directory.path())?;
    assert_eq!(
        call!(
            service,
            "pspkg-verified",
            page = &page,
            url = server.url(path),
            edition = "99"
        ),
        Value::Null
    );
    assert!(server.requests().is_empty());
    assert_eq!(
        call!(
            service,
            "pspkg-verified",
            page = &page,
            url = server.url(path),
            edition = "5"
        ),
        json!({"status":"","target":provider})
    );
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].path, endpoint);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].cookie, None);
    assert_eq!(requests[1].path, endpoint);
    assert_eq!(requests[1].method, "POST");
    assert_eq!(requests[1].cookie.as_deref(), Some("verification=fixture"));
    Ok(())
}

fn verified_download_routes(suite: &Suite) -> Result<()> {
    let server = Fixture::new()?;
    let directory = tempfile::tempdir()?;
    let service = suite.driver(directory.path())?;
    let provider = "https://vikingfile.com/f/game123456";
    for (slug, game, edition, link) in [
        ("grand-theft-auto-vi", "14552", "29356", "86105"),
        ("cyberpunk-2077-ultimate-edition", "13811", "5", "42"),
    ] {
        let page = server.url(&format!("/ps5/download-{slug}-{game}.html"));
        let route = format!("/ps5/download.php?edition_id={edition}&link_id={link}&game_id={game}");
        let endpoint = format!("{route}&browser_type=other");
        let resolve = |href: &str| {
            call!(
                service,
                "pspkg-verified",
                page = &page,
                url = server.url(href),
                edition = edition
            )
        };
        let before = server.requests().len();
        assert_eq!(resolve(&format!("{route}&game_id=1")), Value::Null);
        assert_eq!(server.requests().len(), before);

        let form = r#"<script>let CSRF_TOKEN = "fixture"; const TOTAL = 0;</script>"#;
        server.download(&endpoint, Reply::html(form));
        server.post(
            &endpoint,
            Reply::json(json!({"success":true,"url":provider})),
        );
        assert_eq!(resolve(&route), json!({"status":"","target":provider}));
        assert_eq!(
            &server.paths()[before..],
            [endpoint.as_str(), endpoint.as_str()]
        );

        // A renewed challenge or an unrelated redirect must not trigger a POST.
        server.download(
            &endpoint,
            Reply::new(302, []).header("Location", "/ps5/download-other-1.html"),
        );
        assert_eq!(resolve(&route), Value::Null);
        server.download(
            &endpoint,
            Reply::html(form).header("cf-mitigated", "challenge"),
        );
        assert_eq!(resolve(&route), Value::Null);
        assert_eq!(
            &server.paths()[before + 2..],
            [endpoint.as_str(), endpoint.as_str()]
        );
        assert!(
            server.requests()[before + 2..]
                .iter()
                .all(|r| r.method == "GET")
        );

        server.download(&endpoint, Reply::html(form));
        server.post(
            &endpoint,
            Reply::json(json!({"success":true,"url":provider})).header("cf-mitigated", "challenge"),
        );
        assert_eq!(resolve(&route), Value::Null);
    }
    Ok(())
}

fn public_route_status(suite: &Suite) -> Result<()> {
    let server = Fixture::new()?;
    let verified = "/pspkg-provider/buzzheavier.com/example";
    server.download(
        verified,
        Reply::html("<p>Awaiting verification</p>").header("cf-mitigated", "challenge"),
    );
    server.download("/missing", Reply::new(410, []));
    server.download(
        "/invalid",
        Reply::new(302, []).header("Location", "http://127.0.0.1:1/blocked"),
    );
    let directory = tempfile::tempdir()?;
    let driver = suite.driver(directory.path())?;
    for (path, status, target) in [
        (verified, "verify-required", server.url(verified)),
        ("/missing", "missing-page", String::new()),
        ("/invalid", "unsafe-url", String::new()),
    ] {
        assert_eq!(
            call!(
                driver,
                "pspkg-route",
                url = server.url(path),
                intermediate = true
            ),
            json!({"status":status,"target":target}),
            "{path}"
        );
    }
    Ok(())
}

fn saved_job(suite: &Suite) -> Result<()> {
    let url = "https://pspkg.com/ps5/download-cyberpunk-fixture-123.html";
    let entry = json!({"id":"pspkg-012345abcdef","category":"PS5","title":"Cyberpunk 2077",
        "description":"Public PSPKG index.\nSource: https://pspkg.com/ps5/cyberpunk-fixture-123.html\n",
        "downloadLinks":[{"url":url,"name":"PSPKG","page":true}]});
    let provider = "https://buzzheavier.com/fixture12345";
    let dir = tempfile::tempdir()?;
    let service = suite.driver(dir.path())?;
    let saved = |url: &str| {
        call!(
            service,
            "pspkg-job-page",
            source = "pspkg-ps5",
            entry = entry,
            url = url
        )
    };
    let job = saved(provider);
    assert_eq!(job["valid"], true);
    assert_eq!(job["browserUrl"], url);
    assert_eq!(job["providerPage"], provider);
    assert_eq!(job["torboxUrl"], provider);
    for host in ["v1kingf1le.online", "vik1ngf1le.online", "vikingfile.com"] {
        let page = format!("https://{host}/f/54VHFcPHGM");
        let job = saved(&page);
        assert_eq!(job["valid"], true);
        assert_eq!(job["providerPage"], page);
        assert_eq!(job["torboxHost"], "vikingfile.com");
        assert_eq!(job["torboxUrl"], "https://vikingfile.com/f/54VHFcPHGM");
    }
    assert_eq!(saved(&format!("{provider}?private=secret"))["valid"], false);
    Ok(())
}

fn provider_forms(suite: &Suite) -> Result<()> {
    let fixture = load("tests/fixtures/community-provider-pages.json")?;
    let dir = tempfile::tempdir()?;
    let service = suite.driver(dir.path())?;
    for (source, indexes) in fixture["sources"].as_object().unwrap() {
        for index in rows(indexes) {
            let pair = &fixture["providers"][index.as_u64().unwrap() as usize];
            let (provider, url) = (text(&pair[0]), text(&pair[1]));
            assert!(
                !text(&call!(service, "provider-page", url = url)).is_empty(),
                "{source}: {url}"
            );
            if !source.starts_with("pspkg-") {
                let entry = package(
                    "Cyberpunk 2077",
                    "PPSA12345",
                    [patch(&link(provider, url), json!({"page":true}))],
                );
                let generic = call!(service, "map", entry = entry);
                let padrino = call!(service, "map", entry = entry, padrino = true);
                assert_eq!(generic["browserUrl"], padrino["browserUrl"]);
                assert_eq!(generic["remotePage"], true);
            }
        }
    }
    for url in [
        "https://buzzheavier.com.evil.test/abc12345",
        "https://user@buzzheavier.com/abc12345",
        "https://buzzheavier.com:443/abc12345",
        "https://buzzheavier.com/abc12345#",
        "https://filekeeper.net/../abc12345",
        "https://datanodes.to/abc12345\\danger",
        "https://datanodes.to/abc12345\n",
        "https://akirabox.com/short/file",
        "https://rapidgator.net/file/0123456789abcdef0123456789abcdef/%2Funsafe.html",
        &format!("https://buzzheavier.com/{}", "a".repeat(2048)),
    ] {
        assert_eq!(call!(service, "provider-page", url = url), "", "{url}");
    }
    let url = text(&fixture["providers"][9][1]);
    for (fields, reason) in [
        (json!({"label":"Game part 1"}), "multipart"),
        (json!({"volume":1}), "multipart"),
        (json!({"label":"Game - LZ4"}), "unsupported-format"),
        (json!({"compression":"ZSTD"}), "unsupported-format"),
    ] {
        let entry = package(
            "Cyberpunk 2077",
            "PPSA12345",
            [patch(&json!({"url":url}), fields)],
        );
        for source in ["dlps", "padrino", "pippo-exfat", "pfs"] {
            let result = call!(service, "replay", source = source, entry = entry);
            assert_eq!(result["links"][0]["rawUrl"], url);
            assert_eq!(result["links"][0]["filterReason"], reason);
        }
    }
    let entry = package(
        "Cyberpunk 2077",
        "PPSA12345",
        [json!({"url":url,"label":"exFAT","version":"2.31","region":"EUR"})],
    );
    for padrino in [true, false] {
        let mapped = call!(service, "map", entry = entry, padrino = padrino);
        assert_eq!(mapped["format"], "exFAT");
        assert_eq!(mapped["version"], "2.31");
        assert_eq!(mapped["region"], "EUR");
    }
    Ok(())
}
