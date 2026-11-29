use super::wire::{WireArchives, integer, string};
use super::*;
use std::collections::BTreeSet;

pub const CASES: &[Case] = &[
    (
        "options_filter_individually_and_resolve_selected_opaque_links",
        selected_links,
    ),
    (
        "shadowmount_images_are_verified_before_resolving_provider_links",
        shadowmount_images,
    ),
    (
        "provider_sizes_are_available_without_changing_transfer_length",
        provider_sizes,
    ),
    ("provider_layouts_and_confirmed_deletions", provider_layouts),
    (
        "rootz_metadata_from_nextjs_page_and_wrapped_api_response",
        rootz,
    ),
    ("direct_metadata_range_preserves_exact_length", direct_range),
    (
        "html_size_fixtures_cover_provider_markup_units_and_failures",
        html_sizes,
    ),
    (
        "buzzheavier_metadata_uses_the_download_button_size",
        buzz_size,
    ),
    (
        "buzzheavier_recovery_notice_marks_the_file_missing",
        buzz_recovery,
    ),
    (
        "metadata_batches_cover_all_releases_on_selected_title",
        metadata_batches,
    ),
];

fn archive_metadata(
    suite: &Suite,
    directory: &Path,
    server: &Fixture,
    paths: &[&str],
    estimate: Option<u64>,
    version: Option<&str>,
) -> Result<(Driver, Vec<Value>)> {
    let id = "ordinary-metadata-fixture";
    let mut game = Vec::new();
    string(&mut game, 1, id);
    string(&mut game, 2, "Ordinary Metadata Fixture");
    string(&mut game, 9, "PPSA12345");
    let mut index = Vec::new();
    integer(&mut index, 1, 2); // PackageIndexKind.Orbit
    string(&mut index, 2, id);
    string(&mut index, 3, "ps5");
    let mut group = Vec::new();
    string(&mut group, 1, index);
    string(&mut group, 2, id);
    for path in paths {
        let mut link = Vec::new();
        string(&mut link, 1, server.url(path));
        if let Some(version) = version {
            string(&mut link, 4, version);
        }
        if let Some(estimate) = estimate {
            integer(&mut link, 3, estimate);
            integer(&mut link, 12, 1);
        }
        string(&mut group, 3, link);
    }
    WireArchives::new(1, [&[game], &[group], &[], &[]], 0, paths.len(), 0)?.serve(server);
    let manifest = server.url("/data/manifest.json");
    let service =
        suite.driver_with(directory, &[("ORBIT_TEST_CATALOG_MANIFEST_URL", &manifest)])?;
    let catalogue = until(
        Duration::from_secs(6),
        || call!(service, "catalogue"),
        |rows_json| rows(rows_json).iter().any(|row| row["gameId"] == id),
    );
    let anchor = find(rows(&catalogue), "gameId", &json!(id));
    let title = call!(service, "title-options", id = anchor["id"]);
    let options = rows(&title["releases"]).to_vec();
    assert_eq!(options.len(), paths.len());
    if let Some(version) = version {
        assert!(options.iter().all(|row| row["version"] == version));
    }
    assert!(server.paths().iter().all(|path| path.starts_with("/data/")));
    Ok((service, options))
}

fn selected_links(suite: &Suite) -> Result<()> {
    let server = Fixture::new()?;
    for (path, reply) in [
        (
            "/folder",
            Reply::html(r#"<a href="/game.zip">Download</a>"#),
        ),
        (
            "/game.zip",
            Reply::new(206, b"PK\x03\x04test")
                .header("Content-Type", "application/zip")
                .header("Content-Range", "bytes 0-7/29"),
        ),
        (
            "/mirror",
            Reply::new(302, []).header("Location", "/opaque-file"),
        ),
        (
            "/opaque-file",
            Reply::new(206, SAMPLE_PKG)
                .header("Content-Disposition", "attachment; filename=game.pkg")
                .header("Content-Range", "bytes 0-7/42"),
        ),
        ("/unknown", Reply::html("<p>No supported link</p>")),
        (
            "/ambiguous",
            Reply::html(r#"<a href="/game.zip">ZIP</a><a href="/alt.rar">RAR</a>"#),
        ),
        (
            "/wrong",
            Reply::new(200, b"not a zip")
                .header("Content-Disposition", "attachment; filename=bad.zip"),
        ),
        (
            "/invalid",
            Reply::new(200, b"not accepted")
                .header("Content-Disposition", "attachment; filename=game.7z"),
        ),
        (
            "/image-page",
            Reply::html(r#"<h1>game.7z</h1><a href="/game.7z" download="game.7z">Download</a>"#),
        ),
        (
            "/game.7z",
            Reply::new(206, b"7z\xbc\xaf\x27\x1ctt")
                .header("Content-Type", "application/x-7z-compressed")
                .header("Content-Range", "bytes 0-7/42"),
        ),
    ] {
        server.download(path, reply);
    }
    let dir = tempfile::tempdir()?;
    let service = suite.driver(dir.path())?;
    let entry = |path: &str, label| {
        patch(
            &package("Game", "PPSA12345", [link(label, server.url(path))]),
            json!({"category":"game"}),
        )
    };
    for label in ["Folder · LZ4", "FpKg / ZsTd"] {
        assert_eq!(call!(service, "map", entry = entry("/game.zip", label)), 1);
    }
    for suffix in [".rar.001", ".part2.rar"] {
        assert_eq!(
            call!(
                service,
                "map",
                entry = entry(&format!("/game{suffix}"), "Mirror")
            ),
            1
        );
    }
    let direct = call!(service, "map", entry = entry("/game.zip", "Mirror"));
    assert_eq!(direct["format"], "Game folder");
    assert_eq!(direct["compression"], "zip");
    for (path, label, format, filename, size, resolved_path) in [
        (
            "/folder",
            "Mirror",
            "Game folder",
            "game.zip",
            29,
            "/game.zip",
        ),
        (
            "/mirror",
            "FPKG · Mirror",
            "FPKG",
            "game.pkg",
            42,
            "/mirror",
        ),
        (
            "/image-page",
            "exFAT",
            "Game folder",
            "game.7z",
            42,
            "/game.7z",
        ),
    ] {
        let row = entry(path, label);
        let pending = call!(service, "map", entry = row);
        assert_eq!(pending["remotePage"], true);
        assert_eq!(pending["url"], "");
        assert_eq!(pending["remoteLabel"], label);
        let resolved = call!(service, "resolve", entry = row);
        assert_eq!(resolved["id"], pending["id"]);
        assert_eq!(resolved["format"], format);
        assert_eq!(resolved["filename"], filename);
        assert_eq!(resolved["sizeBytes"], size);
        assert_eq!(resolved["url"], server.url(resolved_path));
    }
    for path in ["/unknown", "/ambiguous", "/wrong", "/invalid"] {
        assert_eq!(call!(service, "resolve", entry = entry(path, "Mirror")), -1);
    }
    Ok(())
}

fn shadowmount_images(suite: &Suite) -> Result<()> {
    let server = Fixture::new()?;
    let pfs = [2u64.to_le_bytes(), 20130315u64.to_le_bytes()].concat();
    let mut ufs = vec![0; 65536 + 1372];
    ufs.extend_from_slice(&0x19540119u32.to_le_bytes());
    server.download("/ufs-page", Reply::html(r#"<a href="/ufs">Download</a>"#));
    for (path, filename, body) in [
        ("/pfs", "Game.FFPFS", &pfs),
        ("/ufs", "Game Image", &ufs),
        ("/bad-image", "Wrong.ffpkg", &pfs),
    ] {
        let mut reply = Reply::new(if path == "/ufs" { 206 } else { 200 }, body)
            .header("Content-Type", "application/octet-stream")
            .header(
                "Content-Disposition",
                format!("attachment; filename=\"{filename}\""),
            );
        if path == "/ufs" {
            reply = reply.header(
                "Content-Range",
                format!("bytes 0-{}/100000", body.len() - 1),
            );
        }
        server.download(path, reply);
    }
    let dir = tempfile::tempdir()?;
    let service = suite.driver(dir.path())?;
    for (path, hint, expected) in [
        ("/pfs", "PFS", Some(("FFPFS", "Game.FFPFS"))),
        ("/ufs-page", "UFS2", Some(("FFPKG", "Game Image.ffpkg"))),
        ("/bad-image", "FFPKG", None),
    ] {
        let result = call!(
            service,
            "resolve",
            entry = package("Game", "PPSA12345", [link(hint, server.url(path))])
        );
        if let Some((format, filename)) = expected {
            assert_eq!(result["format"], format);
            assert_eq!(result["filename"], filename);
        } else {
            assert_eq!(result, -1);
        }
    }
    assert!(
        server
            .ranges()
            .contains(&("/ufs".into(), Some("bytes=0-66911".into())))
    );
    Ok(())
}

fn provider_sizes(suite: &Suite) -> Result<()> {
    let server = Fixture::new()?;
    for (name, reply) in [
        (
            "akira",
            Reply::html(concat!(
                r#"<meta property="og:title" content="game.rar">"#,
                r#"<meta property="og:description" content="RAR file &nbsp; 1.48 GB">"#
            )),
        ),
        (
            "viking",
            Reply::html(format!(
                r#"<img src="{}"><h2 id="filename">game.pkg</h2><p id="size">42.25 GiB</p>"#,
                "a".repeat(660_000)
            )),
        ),
        (
            "data",
            Reply::html(r#"<h1>game.pkg</h1><span data-size-bytes="43123456789">43.1 GB</span>"#),
        ),
        (
            "unavailable",
            Reply::new(404, "Unavailable").header("Content-Type", "text/html"),
        ),
    ] {
        server.download(format!("/metadata/{name}"), reply);
    }
    let dir = tempfile::tempdir()?;
    let paths = [
        "/metadata/akira",
        "/metadata/viking",
        "/metadata/data",
        "/metadata/unavailable",
    ];
    let (service, options) = archive_metadata(
        suite,
        dir.path(),
        &server,
        &paths,
        Some(1_000_000),
        Some("1.00"),
    )?;
    for row in &options {
        assert_eq!(row["providerMetadata"], true);
        assert_eq!(row["sizeBytes"], 0);
        assert_eq!(row["sizeEstimateBytes"], 1_000_000);
    }
    let ids = ids(&options);
    let result = service.metadata(&ids);
    let files = rows(&result["files"]);
    same_items(
        files.iter().filter(|r| r["status"] == "found").map(|r| {
            (
                r["sizeBytes"].as_i64().unwrap(),
                r["exact"].as_bool().unwrap(),
            )
        }),
        [
            (1_480_000_000, false),
            (42 * 1024_i64.pow(3) + 256 * 1024_i64.pow(2), false),
            (43_123_456_789, true),
        ],
    );
    let unavailable = &options[3];
    assert_eq!(find(files, "id", &unavailable["id"])["status"], "missing");
    assert_eq!(call!(service, "metadata", ids = ids), result);
    assert_eq!(
        server
            .paths()
            .iter()
            .filter(|path| path.starts_with("/metadata/"))
            .count(),
        4
    );
    assert_eq!(
        rows(&result["options"])
            .iter()
            .map(|row| text(&row["status"]))
            .collect::<BTreeSet<_>>(),
        BTreeSet::from(["found", "missing"])
    );
    Ok(())
}

fn rootz(suite: &Suite) -> Result<()> {
    let server = Fixture::new()?;
    let token = "rootz-fixture-token";
    let size = 127_126_157_134i64;
    let cases = [
        ("active", true, "found", size, true),
        ("deleted", true, "missing", 0, false),
        ("failed", false, "parse-no-size", 0, false),
    ];
    for (id, success, _, _, _) in cases {
        let flight = format!(
            "5:{}\n",
            json!(["$","$L1a",null,{"shortId":id,"pageToken":token}])
        );
        server.download(
            format!("/metadata/rootz/{id}"),
            Reply::html(format!(
                "<script>self.__next_f.push({})</script>",
                json!([1, flight])
            )),
        );
        server.download(format!("/api/files/download-by-short?shortId={id}"), Reply::json(json!({"success":success,"data":{
            "url":null,"fileName":"Fixture.rar","size":size,"mimeType":"application/vnd.rar",
            "status":if id=="deleted" {"deleted"} else {"active"},"downloadAllowed":id!="deleted",
        }})));
    }
    let dir = tempfile::tempdir()?;
    let service = suite.driver(dir.path())?;
    for (id, _, status, size, exact) in cases {
        assert_eq!(
            call!(
                service,
                "metadata-page",
                url = server.url(&format!("/metadata/rootz/{id}"))
            ),
            json!({"status":status,"sizeBytes":size,"exact":exact}),
            "{id}"
        );
    }
    same_items(
        server.page_tokens(),
        cases.map(|(id, ..)| {
            (
                format!("/api/files/download-by-short?shortId={id}"),
                Some(token.into()),
            )
        }),
    );
    Ok(())
}

fn direct_range(suite: &Suite) -> Result<()> {
    let server = Fixture::new()?;
    server.download(
        "/Direct.pkg",
        Reply::new(206, SAMPLE_PKG)
            .header("Content-Type", "application/octet-stream")
            .header("Content-Range", "bytes 0-7/2000"),
    );
    let dir = tempfile::tempdir()?;
    let (service, options) =
        archive_metadata(suite, dir.path(), &server, &["/Direct.pkg"], None, None)?;
    let option = &options[0];
    assert_eq!(option["providerMetadata"], true);
    let result = service.metadata(text(&option["id"]));
    let [file] = rows(&result["files"]) else {
        panic!("expected one metadata file")
    };
    assert_eq!(file["status"], "found");
    assert_eq!(file["sizeBytes"], 2000);
    assert_eq!(file["exact"], true);
    assert!(
        server
            .ranges()
            .contains(&("/Direct.pkg".into(), Some("bytes=0-66911".into())))
    );
    Ok(())
}

fn provider_layouts(suite: &Suite) -> Result<()> {
    let server = Fixture::new()?;
    let pages = [
        ("akira", 200, concat!(r#"<title>Fixture.rar · AkiraBox</title>"#,
            r#"<meta name="description" content="RAR file · 118.40 GB — download it free on AkiraBox.">"#).to_owned()),
        ("akira-image", 200, format!(concat!(r#"<title>Fixture.7z</title><meta name="description" content="7Z file: 109.65 GB">"#,
            r#"<h1>Fixture.7z</h1><span>109.65 GB</span>{}<div><span>your-big-file.zip</span><span>12.00 GB</span></div>"#), " ".repeat(300))),
        ("1fichier", 200, concat!(r#"<div><span id="file-title" class="heading tier-name">Cyberpunk 2077 02.120 PPSA04029.rar</span>"#,
            r#"<span class="tier-feat"><strong>127.13 GB</strong></span></div>"#).to_owned()),
        ("rapidgator", 200, concat!("<title>Download Fixture.rar - Rapidgator</title>",
            "<p>Maximum file size: <strong>900 TB</strong></p>",
            "<table><tr><td>File size:</td><td><strong>118.4 GB</strong></td></tr></table>").to_owned()),
        ("buzz", 200, "<h1>Fixture.zip</h1><button><span>Download File</span><strong>(3.75 GiB)</strong></button>".into()),
        ("buzz-sibling", 200, "<h1>Fixture.zip</h1><div><button>Download File</button><span><strong>42 MiB</strong></span></div>".into()),
        ("data", 200, r#"<h1>Fixture.pkg</h1><span id="filesize">1 GB</span><span data-file-size="1323456789"></span>"#.into()),
        ("datavaults", 200, concat!(
            r#"<title>Download PPSA04029</title><form method="POST">"#,
            r#"<input type="hidden" name="fname" value="PPSA04029.7z">"#,
            r#"<h1><span>Downloading</span><br><span>PPSA04029.7z</span></h1>"#,
            r#"<p><span>Size:</span> 109.7 GB<br><span>Uploaded:</span> 2026-08-27</p></form>"#).to_owned()),
        ("other", 200, concat!(r#"<title>Fixture.zip</title><div data-size="99999999999">Premium plan</div>"#,
            "<p>Upload limit: 10 TB</p><p>Page 24</p><p>Cloud storage 50 GB</p>",
            r#"<span data-size-bytes="4321000000">Premium quota</span><script>var plans = {"sizeBytes": 245000000};</script>"#).to_owned()),
        ("keeper", 200, "<h1>Fixture.rar</h1><p>File <span>size:</span> <b>71 KiB</b></p>".into()),
        ("mediafire", 200, r#"<div class="filename">Fixture.zip</div><p><span>File size:</span> <strong>13.04 MB</strong></p>"#.into()),
        ("unsupported-title", 200, "<title>Fixture.rar - ZSTD</title>".into()),
        ("gofile", 200, r#"<h1>Fixture.pkg</h1><script type="application/ld+json">{"name":"Fixture.pkg","contentSize":"345678901"}</script>"#.into()),
        ("bytes", 200, "<p>File size: <b>123 B</b></p>".into()),
        ("kb", 200, "<p>File size: <b>1.2 KB</b></p>".into()),
        ("tb", 200, "<p>File size: <b>1.2 TB</b></p>".into()),
        ("tib", 200, "<p>File size: <b>1.5 TiB</b></p>".into()),
        ("viking", 404, r#"<title>VikingFile</title><h1 id="filename">File not found</h1>"#.into()),
        ("no-type", 410, "<h1>File removed</h1>".into()),
        ("not-found", 200, "<h1>Fixture.pkg</h1><p>FiLe<br><b>not</b> \n\t found</p>".into()),
        ("deleted", 200, "<h1 class=\"filename\"> \n DeLeTeD \t</h1><p>File size: 118 GB</p>".into()),
        ("removed", 200, "<title>Fixture.rar</title><p>  FiLe&nbsp; <b>removed</b> </p>".into()),
        ("data-passive-cf", 404, r#"<h1>File not found</h1><script src="/cdn-cgi/challenge-platform/scripts/jsd/main.js"></script>"#.into()),
        ("archive-404", 404, "<h1>This item is no longer available.</h1>".into()),
        ("challenge", 403, "<title>Just a moment...</title><p>File not found</p>".into()),
        ("challenge-ok", 200, "<script>window._cf_chl_opt = {};</script><h1>File removed</h1>".into()),
        ("provider-error", 503, "<h1>File not found</h1>".into()),
        ("fake-name", 200, concat!(r#"<script>const message = "File not found";</script>"#,
            r#"<input type="hidden" name="fname" value="Fixture.7z"><span data-filename="Deleted"></span>"#).to_owned()),
        ("live", 200, "<title>Mirror.pkg</title><p>File size: 1.2 MB</p>".into()),
        ("rootz/active", 200, concat!(r#"<script>const shortId = "active"; const pageToken = "rootz-fixture-token";</script>"#,
            r#"<span data-file-size="9 GB"></span>"#).to_owned()),
        ("rootz/dead", 200, r#"<script>var data = {"shortId":"dead","pageToken":"rootz-fixture-token"};</script><title>Former File.rar</title>"#.into()),
    ];
    let datavaults = "/pspkg-provider/datavaults.co/f14d7lfgvlxg";
    let mut paths = Vec::new();
    for (key, status, body) in &pages {
        let path = if *key == "datavaults" {
            datavaults.into()
        } else {
            format!("/metadata/{key}")
        };
        let mut response = Reply::new(*status, body);
        if *key != "no-type" {
            response = response.header("Content-Type", "text/html");
        }
        server.download(&path, response);
        paths.push(path);
    }
    for key in ["active", "dead"] {
        server.download(format!("/api/files/download-by-short?shortId={key}"), Reply::json(json!({
            "fileName":"Fixture.rar","size":118_401_234_567i64,"mimeType":"application/vnd.rar",
            "status":if key=="active" {"active"} else {"deleted"},"downloadAllowed":key=="active",
        })));
    }
    let dir = tempfile::tempdir()?;
    let paths: Vec<_> = paths.iter().map(String::as_str).collect();
    let (service, options) = archive_metadata(suite, dir.path(), &server, &paths, None, None)?;
    let id = |key: &str| {
        let index = pages.iter().position(|(label, ..)| *label == key).unwrap();
        text(&options[index]["id"])
    };
    let result = service.metadata(
        &pages
            .iter()
            .map(|(key, ..)| id(key))
            .collect::<Vec<_>>()
            .join(","),
    );
    let files = rows(&result["files"]);
    assert_eq!(files.len(), pages.len());
    let file = |key: &str| find(files, "id", &json!(id(key)));
    for (key, filename, format, compression, size, exact) in [
        (
            "akira",
            "Fixture.rar",
            "Game folder",
            Some("rar"),
            118_400_000_000i64,
            false,
        ),
        (
            "akira-image",
            "Fixture.7z",
            "Game folder",
            Some("7z"),
            109_650_000_000,
            false,
        ),
        (
            "1fichier",
            "Cyberpunk 2077 02.120 PPSA04029.rar",
            "Game folder",
            Some("rar"),
            127_130_000_000,
            false,
        ),
        (
            "rapidgator",
            "Fixture.rar",
            "Game folder",
            Some("rar"),
            118_400_000_000,
            false,
        ),
        (
            "buzz",
            "Fixture.zip",
            "Game folder",
            Some("zip"),
            3 * 1024_i64.pow(3) + 768 * 1024_i64.pow(2),
            false,
        ),
        (
            "buzz-sibling",
            "Fixture.zip",
            "Game folder",
            Some("zip"),
            42 * 1024_i64.pow(2),
            false,
        ),
        ("data", "Fixture.pkg", "PKG", None, 1_323_456_789, true),
        (
            "datavaults",
            "PPSA04029.7z",
            "Game folder",
            Some("7z"),
            109_700_000_000,
            false,
        ),
        (
            "keeper",
            "Fixture.rar",
            "Game folder",
            Some("rar"),
            71 * 1024,
            false,
        ),
        (
            "rootz/active",
            "Fixture.rar",
            "Game folder",
            Some("rar"),
            118_401_234_567,
            true,
        ),
        ("other", "Fixture.zip", "Game folder", Some("zip"), 0, false),
        (
            "mediafire",
            "Fixture.zip",
            "Game folder",
            Some("zip"),
            13_040_000,
            false,
        ),
        ("gofile", "Fixture.pkg", "PKG", None, 345_678_901, true),
    ] {
        let row = file(key);
        assert_eq!(
            row["status"],
            if size > 0 { "found" } else { "parse-no-size" },
            "{key}"
        );
        assert_eq!(row["filename"], filename, "{key}");
        assert_eq!(row["format"], format, "{key}");
        assert_eq!(row["compression"], json!(compression), "{key}");
        assert_eq!(row["sizeBytes"], size, "{key}");
        assert_eq!(row["exact"], exact, "{key}");
    }
    assert_eq!(file("1fichier")["resolvedVersion"], "02.120");
    assert!(file("datavaults").get("resolvedVersion").is_none());
    for (key, status) in [
        ("viking", "missing"),
        ("no-type", "missing"),
        ("not-found", "missing"),
        ("deleted", "missing"),
        ("removed", "missing"),
        ("rootz/dead", "missing"),
        ("challenge", "challenge"),
        ("challenge-ok", "challenge"),
        ("provider-error", "http-error"),
        ("fake-name", "parse-no-size"),
        ("unsupported-title", "unsupported-format"),
        ("data-passive-cf", "missing"),
        ("archive-404", "missing"),
    ] {
        let row = file(key);
        assert_eq!(row["status"], status, "{key}");
        assert!(row.get("filename").is_none(), "{key}");
        assert_eq!(row["sizeBytes"], 0, "{key}");
    }
    for (key, size) in [
        ("bytes", 123i64),
        ("kb", 1200),
        ("tb", 1_200_000_000_000),
        ("tib", 1536 * 1024_i64.pow(3)),
    ] {
        assert_eq!(file(key)["sizeBytes"], size, "{key}");
        assert_eq!(file(key)["exact"], false, "{key}");
    }
    same_items(
        server.page_tokens(),
        ["active", "dead"].map(|key| {
            (
                format!("/api/files/download-by-short?shortId={key}"),
                Some("rootz-fixture-token".into()),
            )
        }),
    );
    assert!(server.ranges().contains(&(datavaults.into(), None)));
    Ok(())
}

fn html_sizes(suite: &Suite) -> Result<()> {
    let server = Fixture::new()?;
    let found = [
        (
            "buzz",
            r#"<div class="size">1.48 GB</div>"#,
            1_480_000_000i64,
        ),
        (
            "akira",
            r#"<h1>Game.pkg</h1><span>1,25 GiB</span><aside class="premium-plan"><span class="size">2 TB</span></aside>"#,
            1_342_177_280,
        ),
        (
            "fichier",
            r#"<span class="tier-feat">100 MB</span>"#,
            100_000_000,
        ),
        ("rootz", "<main>23.5 gb</main>", 23_500_000_000),
        (
            "rapid",
            "<p>File size: <b>1.5 TiB</b></p><p>Storage quota: 1 TB</p>",
            1_649_267_441_664,
        ),
        ("data", "<p>1.5 tb</p>", 1_500_000_000_000),
        ("filekeeper", "<span>5 MiB</span>", 5_242_880),
        ("datavaults", "<p>8.5 mB</p>", 8_500_000),
        (
            "datavaults-download",
            concat!(
                r#"<title>Download Fixture</title><div class="d-none">"#,
                "<div><div>Max upload file size</div><div><b>1 GB</b></div></div>",
                "<div><div>Max upload file size</div><div><b>5 GB</b></div></div></div>",
                r#"<form method="POST"><h1><span>Downloading</span><br /><span>Fixture.7z</span></h1>"#,
                "<div><p>Fixture.7z</p><p><span>Size:</span> 109.7 GB<br /><span>Uploaded:</span> 2026-08-27<br /></p></div></form>",
            ),
            109_700_000_000,
        ),
    ];
    for (name, body, _) in found {
        server.download(format!("/metadata/{name}"), Reply::html(body));
    }
    server.download(
        "/metadata/exact",
        Reply::html(r#"<span data-size-bytes="54321">54.2 MB</span>"#),
    );
    let other = [
        (
            "ambiguous",
            Reply::html("<p>20 GB</p><p>40 GB</p>"),
            "ambiguous-size",
        ),
        (
            "challenge",
            Reply::new(403, "File not found")
                .header("Content-Type", "text/html")
                .header("cf-mitigated", "challenge"),
            "challenge",
        ),
        (
            "missing",
            Reply::new(404, "Not here").header("Content-Type", "text/html"),
            "missing",
        ),
        (
            "viking-deleted",
            Reply::html("<h1>File&nbsp;<strong>not found</strong>.</h1>"),
            "missing",
        ),
        (
            "fichier-deleted",
            Reply::html("<div>FILE DELETED</div><button disabled>Download</button>"),
            "missing",
        ),
        (
            "data-deleted",
            Reply::new(200, "File missing").header("Content-Type", "text/plain"),
            "missing",
        ),
        (
            "json-deleted",
            Reply::json(json!({"message":"File missing"})),
            "missing",
        ),
        (
            "with-size",
            Reply::html("<p>File not found</p><p>1.234 GB</p>"),
            "found",
        ),
        (
            "with-button",
            Reply::html("<p>File deleted</p><button>Download file</button>"),
            "parse-no-size",
        ),
        (
            "with-link",
            Reply::html(r#"<p>File missing</p><a href="/get" download>Get file</a>"#),
            "parse-no-size",
        ),
        (
            "hidden-button",
            Reply::html(r#"<p>File missing</p><nav><a href="/app">Download</a></nav>"#),
            "missing",
        ),
        (
            "script-only",
            Reply::html(r#"<script>const error = "File missing";</script>"#),
            "parse-no-size",
        ),
        (
            "retry",
            Reply::new(503, "<h1>File not found</h1>").header("Content-Type", "text/html"),
            "http-error",
        ),
        (
            "redirect",
            Reply::new(302, []).header("Location", "http://127.0.0.1:1/private"),
            "redirected-to-invalid-host",
        ),
        (
            "too-large",
            Reply::html(format!("<body>{}", "x".repeat(1024 * 1024))),
            "page-too-large",
        ),
    ];
    let expected: Vec<_> = other
        .into_iter()
        .map(|(name, reply, status)| {
            server.download(format!("/metadata/{name}"), reply);
            (name, status)
        })
        .collect();
    let dir = tempfile::tempdir()?;
    let service = suite.driver(dir.path())?;
    let metadata = |name: &str| {
        call!(
            service,
            "metadata-page",
            url = server.url(&format!("/metadata/{name}"))
        )
    };
    for (name, _, size) in found {
        assert_eq!(
            metadata(name),
            json!({"status":"found","exact":false,"sizeBytes":size}),
            "{name}"
        );
    }
    assert!(
        server
            .ranges()
            .contains(&("/metadata/datavaults-download".into(), None))
    );
    assert_eq!(
        metadata("exact"),
        json!({"status":"found","exact":true,"sizeBytes":54321})
    );
    for (name, status) in expected {
        assert_eq!(metadata(name)["status"], status, "{name}");
    }
    Ok(())
}

fn buzz_size(suite: &Suite) -> Result<()> {
    let server = Fixture::new()?;
    let path = "/pspkg-provider/buzzheavier.com/fixture12345";
    let exact_path = format!("{path}-exact");
    let challenge = format!("{path}-challenge");
    let other = "/metadata/other";
    let page = concat!(
        r#"<title>Game.rar</title><p class="file-name">Game.rar</p>"#,
        r#"<div class="download-row"><a class="download-btn gay-button" hx-get="/fixture12345/download?t=fixture">Download File "#,
        r#"<span class="size">118.4GB</span></a><a>Slow? Try mirror 2</a></div>"#,
        "<p>Note: File size of the previous version was 20 GB.</p>",
    );
    server.download(path, Reply::html(page));
    server.download(
        &exact_path,
        Reply::html(format!(
            r#"{page}<span data-size-bytes="118400012345"></span>"#
        )),
    );
    server.download(
        &challenge,
        Reply::new(403, page)
            .header("Content-Type", "text/html")
            .header("cf-mitigated", "challenge"),
    );
    server.download(other, Reply::html(page));
    let dir = tempfile::tempdir()?;
    let service = suite.driver(dir.path())?;
    let entry = package(
        "Cyberpunk 2077",
        "PPSA04029",
        [link("BuzzHeavier", "https://buzzheavier.com/srowhmpdsdnb")],
    );
    assert_eq!(
        call!(service, "map", entry = entry)["sizeEstimateBytes"],
        118_400_000_000i64
    );
    let cases = [
        (path, "found", 118_400_000_000i64, false),
        (&exact_path, "found", 118_400_012_345, true),
        (&challenge, "challenge", 0, false),
        (other, "ambiguous-size", 0, false),
    ];
    for (path, status, size, exact) in cases {
        assert_eq!(
            call!(service, "metadata-page", url = server.url(path)),
            json!({"status":status,"sizeBytes":size,"exact":exact}),
            "{path}"
        );
    }
    assert_eq!(server.ranges(), cases.map(|(path, ..)| (path.into(), None)));
    let requests = server.requests();
    assert_eq!(
        requests
            .iter()
            .map(|r| (r.path.as_str(), r.version.as_str()))
            .collect::<Vec<_>>(),
        cases.map(|(path, ..)| (path, "HTTP/1.1"))
    );
    Ok(())
}

fn buzz_recovery(suite: &Suite) -> Result<()> {
    let server = Fixture::new()?;
    let deleted = "/pspkg-provider/buzzheavier.com/deleted";
    let live = "/pspkg-provider/buzzheavier.com/live";
    let other = "/metadata/other";
    let notice = "<p>Try <strong>recovering this file</strong>.</p><p>File size: 1 MB</p><button>Download file</button>";
    server.download(deleted, Reply::html(notice));
    server.download(
        live,
        Reply::html("<h1>Try recovering this file.pkg</h1><p>File size: 1 MB</p>"),
    );
    server.download(other, Reply::html(notice));
    let dir = tempfile::tempdir()?;
    let service = suite.driver(dir.path())?;
    assert_eq!(
        call!(service, "metadata-page", url = server.url(deleted)),
        json!({"status":"missing","sizeBytes":0,"exact":false})
    );
    let entry = package(
        "BuzzHeavier fixture",
        "PPSA12345",
        [link("BuzzHeavier", server.url(deleted))],
    );
    assert_eq!(call!(service, "resolve", entry = entry), -2);
    for path in [live, other] {
        assert_eq!(
            call!(service, "metadata-page", url = server.url(path)),
            json!({"status":"found","sizeBytes":1_000_000,"exact":false})
        );
    }
    Ok(())
}

fn metadata_batches(suite: &Suite) -> Result<()> {
    let server = Fixture::new()?;
    let paths: Vec<_> = (0..42).map(|i| format!("/metadata/option-{i}")).collect();
    for path in &paths {
        server.download(path, Reply::html("<p>File size: 1 GB</p>"));
    }
    let dir = tempfile::tempdir()?;
    let route_paths: Vec<_> = paths.iter().map(String::as_str).collect();
    let (service, remote) =
        archive_metadata(suite, dir.path(), &server, &route_paths, None, Some("1.00"))?;
    for batch in remote.chunks(32) {
        let response = service.metadata(&ids(batch));
        assert_eq!(rows(&response["files"]).len(), batch.len());
        assert_eq!(
            rows(&response["options"])
                .iter()
                .map(|r| text(&r["status"]))
                .collect::<BTreeSet<_>>(),
            BTreeSet::from(["found"])
        );
    }
    same_items(
        server
            .paths()
            .into_iter()
            .filter(|path| path.starts_with("/metadata/")),
        paths,
    );
    Ok(())
}
