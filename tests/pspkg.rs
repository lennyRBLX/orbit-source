use std::{
    env,
    ffi::{CStr, CString, c_char, c_int, c_void},
    fs,
    ptr::NonNull,
};

unsafe extern "C" {
    fn pspkg_download_page(game: *const c_char, out: *mut c_char, cap: usize) -> bool;
    fn pspkg_page_identity(
        page: *const c_char,
        platform: *mut c_char,
        pcap: usize,
        id: *mut c_char,
        icap: usize,
    ) -> bool;
    fn pspkg_page_redirect(page: *const c_char, redirect: *const c_char) -> bool;
    fn pspkg_link_matches(
        url: *const c_char,
        page: *const c_char,
        platform: *const c_char,
        id: *const c_char,
        edition: *const c_char,
    ) -> bool;
    fn pspkg_resolve_form(
        html: *const c_char,
        form: *mut c_char,
        cap: usize,
        wait: *mut u32,
    ) -> bool;
    fn pspkg_version(edition: *const c_char, name: *const c_char, out: *mut c_char, cap: usize);
    fn pspkg_display_version(
        edition: *const c_char,
        name: *const c_char,
        out: *mut c_char,
        cap: usize,
    );
    fn pspkg_compare_versions(a: *const c_char, b: *const c_char) -> c_int;
    fn pspkg_patch_matches(a: *const c_char, b: *const c_char, ps5: bool) -> bool;
    fn fixture_links_new() -> *mut c_void;
    fn fixture_links_free(links: *mut c_void);
    fn fixture_scan_links(
        bytes: *const u8,
        len: usize,
        platform: *const c_char,
        game: *const c_char,
        links: *mut c_void,
        count: *mut usize,
    );
    fn fixture_link_url(links: *const c_void, index: usize) -> *const c_char;
    fn fixture_link_id(links: *const c_void, index: usize) -> *const c_char;
}

fn c(s: &str) -> CString {
    CString::new(s).unwrap()
}
fn text(buf: &[c_char]) -> &str {
    let end = buf
        .iter()
        .position(|&b| b == 0)
        .expect("unterminated native result");
    unsafe { CStr::from_ptr(buf[..=end].as_ptr()) }
        .to_str()
        .unwrap()
}

#[test]
fn page_and_link_identity() {
    let page = c("https://pspkg.com/ps5/download-fixture-14552.html");
    for (platform, slug, id) in [("ps5", "fixture", "14552"), ("ps4", "other", "14441")] {
        let mut buf = [0; 256];
        let mut p = [0; 4];
        let mut i = [0; 13];
        let game = c(&format!("https://pspkg.com/{platform}/{slug}-{id}.html"));
        unsafe {
            assert!(pspkg_download_page(
                game.as_ptr(),
                buf.as_mut_ptr(),
                buf.len()
            ));
            assert!(pspkg_page_identity(
                buf.as_ptr(),
                p.as_mut_ptr(),
                p.len(),
                i.as_mut_ptr(),
                i.len()
            ));
        }
        assert_eq!(
            text(&buf),
            format!("https://pspkg.com/{platform}/download-{slug}-{id}.html")
        );
        assert_eq!((text(&p), text(&i)), (platform, id));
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
        assert_eq!(
            unsafe { pspkg_page_redirect(page.as_ptr(), c(redirect).as_ptr()) },
            ok
        );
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
            unsafe {
                pspkg_link_matches(
                    c(&format!("{route}{suffix}")).as_ptr(),
                    page.as_ptr(),
                    c"ps5".as_ptr(),
                    c(id).as_ptr(),
                    c(edition).as_ptr(),
                )
            },
            ok
        );
    }
    let mut buf = [0; 256];
    let mut p = [0; 4];
    let mut id = [0; 13];
    assert!(!unsafe {
        pspkg_download_page(
            c"https://pspkg.com/ps5-arabic/fixture-14552.html".as_ptr(),
            buf.as_mut_ptr(),
            buf.len(),
        )
    });
    assert!(!unsafe {
        pspkg_page_identity(
            c"https://pspkg.com/ps5/download-fixture-14552.html?id=7".as_ptr(),
            p.as_mut_ptr(),
            p.len(),
            id.as_mut_ptr(),
            id.len(),
        )
    });
}

#[test]
fn form_fields_and_wait_limits() {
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
        let mut out = [0; 160];
        let mut wait = 0;
        let ok =
            unsafe { pspkg_resolve_form(c(html).as_ptr(), out.as_mut_ptr(), out.len(), &mut wait) };
        assert_eq!(ok.then(|| (text(&out), wait)), expected);
    }
}

#[test]
fn versions_and_patches() {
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
        let mut out = [0; 32];
        unsafe {
            pspkg_version(
                c(edition).as_ptr(),
                c(file).as_ptr(),
                out.as_mut_ptr(),
                out.len(),
            )
        };
        assert_eq!(text(&out), normalized);
        unsafe {
            pspkg_display_version(
                c(edition).as_ptr(),
                c(file).as_ptr(),
                out.as_mut_ptr(),
                out.len(),
            )
        };
        assert_eq!(text(&out), display);
    }
    for (a, b, order) in [
        ("02.500.200", "02.500.100", 1),
        ("1.10", "1.9", 1),
        ("02.120.000", "2.120", 0),
        ("1.00", "", 1),
    ] {
        assert_eq!(
            unsafe { pspkg_compare_versions(c(a).as_ptr(), c(b).as_ptr()) }.signum(),
            order
        );
    }
    for (a, b, ps5, ok) in [
        ("2.12", "02.120.000", true, true),
        ("2.120.001", "02.120.000", true, false),
        ("1.61", "01.61", false, true),
        ("1.6", "01.60", false, false),
    ] {
        assert_eq!(
            unsafe { pspkg_patch_matches(c(a).as_ptr(), c(b).as_ptr(), ps5) },
            ok
        );
    }
}

struct Listing {
    links: NonNull<c_void>,
    count: usize,
}

impl Listing {
    fn new() -> Self {
        Self {
            links: NonNull::new(unsafe { fixture_links_new() })
                .expect("allocating PSPKG link storage"),
            count: 0,
        }
    }

    fn scan(&mut self, bytes: &[u8], platform: &CStr, game: &CStr) {
        unsafe {
            fixture_scan_links(
                bytes.as_ptr(),
                bytes.len(),
                platform.as_ptr(),
                game.as_ptr(),
                self.links.as_ptr(),
                &mut self.count,
            );
        }
    }

    fn urls(&self) -> Vec<&str> {
        (0..self.count)
            .map(|index| {
                unsafe { CStr::from_ptr(fixture_link_url(self.links.as_ptr(), index)) }
                    .to_str()
                    .unwrap()
            })
            .collect()
    }

    fn id(&self, index: usize) -> &str {
        assert!(index < self.count);
        unsafe { CStr::from_ptr(fixture_link_id(self.links.as_ptr(), index)) }
            .to_str()
            .unwrap()
    }
}

impl Drop for Listing {
    fn drop(&mut self) {
        unsafe { fixture_links_free(self.links.as_ptr()) };
    }
}

#[test]
fn listing_links_are_deduplicated_and_scoped_to_the_selected_game() {
    let query = "download.php?game_id=14552&edition_id=29336&link_id=";
    let html = format!(
        "<a href=\"{query}85873&amp;route=browser\">a</a><a href=\"{}85874\">b</a><a href=\"{}85875\">c</a>",
        query.replace("&", "&amp;"),
        query.replace("14552", "99999")
    );
    let mut listing = Listing::new();
    listing.scan(html.as_bytes(), c"ps5", c"14552");
    assert_eq!(
        listing.urls(),
        [
            format!("https://pspkg.com/ps5/{query}85873&route=browser"),
            format!("https://pspkg.com/ps5/{query}85874")
        ]
    );
    listing.scan(html.as_bytes(), c"ps5", c"14552");
    assert_eq!(listing.count, 2);
    if let Some(path) = env::var_os("ORBIT_TEST_PSPKG_CAPTURE") {
        let bytes = fs::read(path).expect("reading captured PSPKG response");
        assert!(!bytes.is_empty() && bytes.len() < 1024 * 1024);
        let mut captured = Listing::new();
        captured.scan(&bytes, c"ps5", c"14552");
        assert_eq!(captured.count, 12);
    }
}

#[test]
fn scans_utf16_browser_memory() {
    let wide: Vec<_> = "download.php?game_id=14441&edition_id=28868&link_id=83940"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    let mut listing = Listing::new();
    listing.scan(&wide, c"ps4", c"14441");
    assert_eq!(listing.count, 1);
    assert_eq!(listing.id(0), "83940");
}
