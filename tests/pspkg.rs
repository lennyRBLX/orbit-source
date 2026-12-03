use std::{env, fs};

use orbit_archive::pspkg::*;

#[test]
fn pages_and_verified_routes_keep_their_listing_identity() {
    // page and link identity
    {
        let page = "https://pspkg.com/ps5/download-fixture-14552.html";
        for (platform, slug, id) in [("ps5", "fixture", "14552"), ("ps4", "other", "14441")] {
            let game = format!("https://pspkg.com/{platform}/{slug}-{id}.html");
            let download = download_page(&game).unwrap();
            assert_eq!(
                download,
                format!("https://pspkg.com/{platform}/download-{slug}-{id}.html")
            );
            assert_eq!(
                page_identity(&download),
                Some(Page {
                    platform,
                    game_id: id
                })
            );
        }
        for (redirect, ok) in [
            (
                "https://pspkg.com/ar/ps5/download-fixture-14552.html?slug=fixture&id=14552",
                true,
            ),
            (
                "https://pspkg.com/ps5/download-fixture-14552.html?id=14552&id=14552",
                true,
            ),
            (
                "https://pspkg.com/ar/ps5/download-fixture-14553.html",
                false,
            ),
            ("https://example.org/ps5/download-fixture-14552.html", false),
        ] {
            assert_eq!(page_redirect(page, redirect), ok);
        }
        let route = "https://pspkg.com/ps5/download.php?game_id=14552&edition_id=29336&link_id=85873";
        for (suffix, id, edition, ok) in [
            ("", "14552", "29336", true),
            ("&browser_type=other", "14552", "29336", true),
            ("&game_id=42", "14552", "29336", false),
            ("", "14553", "29336", false),
            ("", "14552", "29337", false),
        ] {
            assert_eq!(
                link_ids(&format!("{route}{suffix}"), page, "ps5", id)
                    .is_some_and(|ids| ids.edition == edition),
                ok,
            );
        }
        assert!(download_page("https://pspkg.com/ps5-arabic/fixture-14552.html").is_none());
        assert!(page_identity("https://pspkg.com/ps5/download-fixture-14552.html?id=7").is_none());
        assert!(download_page("http://127.0.0.1:8080/ps5/fixture-14552.html").is_none());
        assert!(
            link_ids(
                "https://pspkg.com.evil/ps5/download.php?game_id=14552&edition_id=1&link_id=2",
                page,
                "ps5",
                "14552"
            )
            .is_none()
        );
    }
    // verified routes accept query order and keep listing identity
    {
        for (page, game, edition, link) in [
            ("grand-theft-auto-vi-14552", "14552", "29356", "86105"),
            ("cyberpunk-2077-ultimate-edition-13811", "13811", "5", "42"),
        ] {
            let page = format!("https://pspkg.com/ps5/download-{page}.html");
            let route = format!("/ps5/download.php?edition_id={edition}&link_id={link}&game_id={game}");
            let url = format!("https://pspkg.com{route}");
            assert_eq!(
                link_ids(&url, &page, "ps5", game),
                Some(LinkIds { edition, link })
            );
            let href = route.replace('&', "&amp;");
            let other_link = |id| href.replace(&format!("link_id={link}"), id);
            let sample = format!(
                r#"<a href="{href}">Verified</a>
                    <a href="https://example.org{}">Other origin</a>
                    <a href="{}&amp;link_id=99">Duplicate ID</a>
                    <a href="{}#fragment">Fragment</a>
                    <a href="{}">Other platform</a>
                    <a href="{}">Other game</a>"#,
                other_link("link_id=91"),
                other_link("link_id=92"),
                other_link("link_id=93"),
                other_link("link_id=94").replace("/ps5/", "/ps4/"),
                other_link("link_id=95").replace(&format!("game_id={game}"), "game_id=1"),
            );
            let wide: Vec<_> = sample.encode_utf16().flat_map(u16::to_le_bytes).collect();
            for bytes in [sample.as_bytes(), &wide] {
                let listing = collect_links(bytes, "ps5", game);
                let [choice] = listing.as_slice() else {
                    panic!("expected one verified route, got {listing:?}");
                };
                assert_eq!(
                    (&*choice.edition, &*choice.id, &*choice.url),
                    (edition, link, url.as_str())
                );
            }
            assert!(link_ids(&url, &page.replace(game, "1"), "ps5", game).is_none());
        }
    }
}

#[test]
fn forms_match_the_live_page_and_wait_limits() {
    // form fields and wait limits
    {
        for (html, expected) in [
            (
                "let\nCSRF_TOKEN = 'fresh_12-3'; var TOTAL = 2;",
                Some(("csrf=fresh_12-3&dl_action=resolve", 3500)),
            ),
            (
                "const CSRF_TOKEN=\"abc\"",
                Some(("csrf=abc&dl_action=resolve", 6500)),
            ),
            (
                "var CSRF_TOKEN='abc';var TOTAL=300;",
                Some(("csrf=abc&dl_action=resolve", 30000)),
            ),
            ("var CSRF_TOKEN='a&b';", None),
        ] {
            let form = resolve_form(html.as_bytes());
            assert_eq!(
                form.as_ref().map(|(body, wait)| (body.as_str(), *wait)),
                expected
            );
        }
    }
    // download php resolve form matches the live page
    {
            // download.php as served on 2026-12-01: the token at the top of the
            // script, the countdown declared inside the Continue button handler.
            let page = r#"<script>
          (function() {
            var CSRF_TOKEN   = "0f1e2d3c4b5a69788796a5b4c3d2e1f0";
            var LINK_ID      = 86980;
            btnContinue.addEventListener('click', function() {
              var TOTAL = 5;
              var sec = TOTAL;
            });
          })();
        </script>"#;
            let (form, wait) = resolve_form(page.as_bytes()).expect("resolve form");
            assert_eq!(form, "csrf=0f1e2d3c4b5a69788796a5b4c3d2e1f0&dl_action=resolve");
            assert_eq!(wait, 6500);
            assert!(resolve_form(b"<html><title>Download - Game</title></html>").is_none());
    }
}

#[test]
fn classifies_versions_patches_bundles_and_addons() {
    // versions and patches
    {
        for (edition, file, normalized, display) in [
            ("", "Cyberpunk 2077 02.120 PPSA04029.rar", "2.12", "02.120"),
            (
                "PPSA04029 PKG",
                "02.120 PPSA04029-[DLPSGAME.COM].rar",
                "2.12",
                "02.120",
            ),
            (
                "PPSA04029 v02.120 EUR PKG",
                "Game v2.30.rar",
                "2.12",
                "02.120",
            ),
            ("02.120 [PPSA04029] PKG", "Game v2.30.rar", "2.12", "02.120"),
            ("", "Game v2.30 02.120 PPSA04029.rar", "2.12", "02.120"),
            (
                "PPSA38500 01.002.001 PKG",
                "Game 2.30.rar",
                "1.002.001",
                "01.002.001",
            ),
            ("Game v2.31 EUR PKG", "game.rar", "2.31", "2.31"),
            (
                "PPSA04029 54.25 GB PKG",
                "Game 02.120.rar",
                "2.12",
                "02.120",
            ),
            ("", "Game 02.120.7z", "2.12", "02.120"),
            ("PPSA04029 54.25 GB PKG", "Game 54.25 GB.rar", "", ""),
            ("PPSA04029 PKG", "Game PPSA04029.rar", "", ""),
            ("CUSA12345 v01.00 FPKG", "game.pkg", "1.00", "01.00"),
            (
                "Game V01.0002.001.004 PKG",
                "game.pkg",
                "",
                "01.0002.001.004",
            ),
            (
                "",
                "Game 01.0002.001.004 PPSA38500.7z",
                "",
                "01.0002.001.004",
            ),
            ("", "Game 01.0002.001.004.7z", "", ""),
        ] {
            assert_eq!(
                version(edition.as_bytes(), file.as_bytes(), false, 32).unwrap_or_default(),
                normalized
            );
            assert_eq!(
                version(edition.as_bytes(), file.as_bytes(), true, 32).unwrap_or_default(),
                display
            );
        }
        for (a, b, order) in [
            ("02.500.200", "02.500.100", 1),
            ("1.10", "1.9", 1),
            ("02.120.000", "2.120", 0),
            ("1.00", "", 1),
        ] {
            assert_eq!(compare_versions(a.as_bytes(), b.as_bytes()) as i32, order);
        }
        for (a, b, ps5, ok) in [
            ("2.12", "02.120.000", true, true),
            ("2.120.001", "02.120.000", true, false),
            ("1.61", "01.61", false, true),
            ("1.6", "01.60", false, false),
        ] {
            assert_eq!(patch_matches(a.as_bytes(), b.as_bytes(), ps5), ok);
        }
    }
    // classifies bundles and addons with file label precedence
    {
        use orbit_archive::pspkg::{ContentKind::*, content_kind};

        assert_eq!(content_kind(b"Game + update", b"", b"", b""), Game);
        assert_eq!(
            content_kind(b"Base", b"fixture-patch2.pkg", b"Game", b""),
            AddOn
        );
        assert_eq!(content_kind(b"Base", b"", b"DLC", b"Game"), AddOn);
        assert_eq!(content_kind(b"fixture-game.pkg", b"", b"", b""), Unknown);
        assert_eq!(content_kind(b"fixture-gamepad.pkg", b"", b"", b""), Unknown);
        assert_eq!(content_kind(b"", b"", "تحديث".as_bytes(), b""), AddOn);
    }
}

fn collect_links(bytes: &[u8], platform: &str, game: &str) -> Vec<CapturedLink> {
    let mut listing = Vec::new();
    append_captured_links(bytes, platform, game, &mut listing);
    listing
}

#[test]
fn listing_capture_scopes_and_deduplicates_ascii_and_utf16_links() {
    let query = "download.php?game_id=14552&edition_id=29336&link_id=";
    let html = format!(
        "<a href=\"{query}85873&amp;route=browser\">a</a><a href=\"{}85874\">b</a><a href=\"{}85875\">c</a>",
        query.replace("&", "&amp;"),
        query.replace("14552", "99999")
    );
    let mut listing = collect_links(html.as_bytes(), "ps5", "14552");
    assert_eq!(
        listing
            .iter()
            .map(|link| link.url.as_str())
            .collect::<Vec<_>>(),
        [
            format!("https://pspkg.com/ps5/{query}85873&route=browser"),
            format!("https://pspkg.com/ps5/{query}85874")
        ]
    );
    append_captured_links(html.as_bytes(), "ps5", "14552", &mut listing);
    assert_eq!(listing.len(), 2);
    if let Some(path) = env::var_os("ORBIT_TEST_PSPKG_CAPTURE") {
        let bytes = fs::read(path).expect("reading captured PSPKG response");
        assert!(!bytes.is_empty() && bytes.len() < 1024 * 1024);
        assert_eq!(collect_links(&bytes, "ps5", "14552").len(), 12);
    }

    let wide: Vec<_> = "download.php?game_id=14441&edition_id=28868&link_id=83940"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    let listing = collect_links(&wide, "ps4", "14441");
    assert_eq!(listing.len(), 1);
    assert_eq!(listing[0].id, "83940");
}
