#include "pspkg.h"
#include <assert.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

int main(int argc, char **argv) {
    char page[256], platform[4], game_id[13];
    const char *game = "https://pspkg.com/ps5/grand-theft-auto-vi-14552.html";
    assert(pspkg_download_page(game, page, sizeof page));
    assert(!strcmp(page, "https://pspkg.com/ps5/download-grand-theft-auto-vi-14552.html"));
    assert(pspkg_page_identity(page, platform, sizeof platform, game_id, sizeof game_id));
    assert(!strcmp(platform, "ps5") && !strcmp(game_id, "14552"));
    assert(pspkg_page_redirect(page, "https://pspkg.com/ar/ps5/download-grand-theft-auto-vi-14552.html?slug=grand-theft-auto-vi&id=14552"));
    assert(pspkg_page_redirect(page, "https://pspkg.com/ps5/download-grand-theft-auto-vi-14552.html?id=14552&id=14552"));
    assert(!pspkg_page_redirect(page, "https://pspkg.com/ar/ps5/download-grand-theft-auto-vi-14553.html"));
    assert(!pspkg_page_redirect(page, "https://example.com/ar/ps5/download-grand-theft-auto-vi-14552.html"));
    const char *route = "https://pspkg.com/ps5/download.php?game_id=14552&edition_id=29336&link_id=85873";
    assert(pspkg_link_matches(route, page, platform, game_id, "29336"));
    char browser_route[256], form[160];
    unsigned wait_ms;
    snprintf(browser_route, sizeof browser_route, "%s&browser_type=other", route);
    assert(pspkg_link_matches(browser_route, page, platform, game_id, "29336"));
    strcat(browser_route, "&game_id=42");
    assert(!pspkg_link_matches(browser_route, page, platform, game_id, "29336"));
    assert(pspkg_resolve_form("let\nCSRF_TOKEN = 'fresh_12-3'; var TOTAL = 2;", form, sizeof form, &wait_ms));
    assert(!strcmp(form, "csrf=fresh_12-3&dl_action=resolve") && wait_ms == 3500);
    assert(pspkg_resolve_form("const CSRF_TOKEN=\"abc\"", form, sizeof form, &wait_ms) && wait_ms == 6500);
    assert(pspkg_resolve_form("var CSRF_TOKEN='abc';var TOTAL=300;", form, sizeof form, &wait_ms) && wait_ms == 30000);
    assert(!pspkg_resolve_form("var CSRF_TOKEN='a&b';", form, sizeof form, &wait_ms));
    assert(!pspkg_link_matches(route, page, platform, "14553", "29336"));
    assert(!pspkg_link_matches(route, page, platform, game_id, "29337"));
    assert(!pspkg_download_page("https://pspkg.com/ps5-arabic/grand-theft-auto-vi-14552.html", page, sizeof page));
    assert(!pspkg_page_identity("https://pspkg.com/ps5/download-grand-theft-auto-vi-14552.html?id=7",
                                platform, sizeof platform, game_id, sizeof game_id));
    assert(pspkg_download_page("https://pspkg.com/ps4/dark-light-14441.html", page, sizeof page));
    assert(pspkg_page_identity(page, platform, sizeof platform, game_id, sizeof game_id));
    assert(!strcmp(platform, "ps4") && !strcmp(game_id, "14441"));

    const struct { const char *edition, *filename, *version, *display; } versions[] = {
        {"", "Cyberpunk 2077 02.120 PPSA04029.rar", "2.12", "02.120"},
        {"PPSA04029 PKG", "02.120 PPSA04029-[DLPSGAME.COM].rar", "2.12", "02.120"},
        {"PPSA04029 v02.120 EUR PKG", "Cyberpunk 2077 v2.30.rar", "2.12", "02.120"},
        {"02.120 [PPSA04029] PKG", "Cyberpunk 2077 v2.30.rar", "2.12", "02.120"},
        {"", "Cyberpunk 2077 v2.30 02.120 PPSA04029.rar", "2.12", "02.120"},
        {"PPSA38500 01.002.001 PKG", "Game 2.30.rar", "1.002.001", "01.002.001"},
        {"Game v2.31 EUR PKG", "game.rar", "2.31", "2.31"},
        {"PPSA04029 54.25 GB PKG", "Cyberpunk 2077 02.120.rar", "2.12", "02.120"},
        {"", "Cyberpunk 2077 02.120.7z", "2.12", "02.120"},
        {"PPSA04029 54.25 GB PKG", "Cyberpunk 2077 54.25 GB.rar", "", ""},
        {"PPSA04029 PKG", "Cyberpunk 2077 PPSA04029.rar", "", ""},
        {"CUSA12345 v01.00 FPKG", "game.pkg", "1.00", "01.00"},
        {"Game V01.0002.001.004 PKG", "game.pkg", "", "01.0002.001.004"},
        {"", "Game 01.0002.001.004 PPSA38500.7z", "", "01.0002.001.004"},
        {"", "Game 01.0002.001.004.7z", "", ""},
    };
    char version[32];
    for (size_t i = 0; i < sizeof versions / sizeof *versions; i++) {
        pspkg_version(versions[i].edition, versions[i].filename, version, sizeof version);
        assert(!strcmp(version, versions[i].version));
        pspkg_display_version(versions[i].edition, versions[i].filename, version, sizeof version);
        assert(!strcmp(version, versions[i].display));
    }

    assert(pspkg_compare_versions("02.500.200", "02.500.100") > 0);
    assert(pspkg_compare_versions("1.10", "1.9") > 0);
    assert(pspkg_compare_versions("02.120.000", "2.120") == 0);
    assert(pspkg_compare_versions("1.00", "") > 0);
    assert(pspkg_patch_matches("2.12", "02.120.000", true));
    assert(!pspkg_patch_matches("2.120.001", "02.120.000", true));
    assert(pspkg_patch_matches("1.61", "01.61", false));
    assert(!pspkg_patch_matches("1.6", "01.60", false));

    /* PSPKG's successful reveal response contains relative links in HTML,
     * sometimes with HTML-escaped query separators. Reject other game IDs. */
    const char *html = "<a href=\"download.php?game_id=14552&edition_id=29336&link_id=85873&amp;route=browser\">Viki</a>"
                       "<a href=\"download.php?game_id=14552&amp;edition_id=29336&amp;link_id=85874\">File k</a>"
                       "<a href=\"download.php?game_id=14553&edition_id=29336&link_id=85875\">Other</a>";
    PspkgLink links[PSPKG_LINK_LIMIT] = {{0}};
    size_t count = 0;
    pspkg_scan_links((const unsigned char *)html, strlen(html), "ps5", "14552", links, &count, PSPKG_LINK_LIMIT);
    assert(count == 2);
    assert(!strcmp(links[0].url, "https://pspkg.com/ps5/download.php?game_id=14552&edition_id=29336&link_id=85873&route=browser"));
    assert(!strcmp(links[1].url, "https://pspkg.com/ps5/download.php?game_id=14552&edition_id=29336&link_id=85874"));
    pspkg_scan_links((const unsigned char *)html, strlen(html), "ps5", "14552", links, &count, PSPKG_LINK_LIMIT);
    assert(count == 2);
    unsigned char wide[512] = {0};
    const char *link = "download.php?game_id=14441&edition_id=28868&link_id=83940";
    for (size_t i = 0; i < strlen(link); i++) wide[2 * i] = (unsigned char)link[i];
    count = 0;
    pspkg_scan_links(wide, 2 * strlen(link), "ps4", "14441", links, &count, PSPKG_LINK_LIMIT);
    assert(count == 1);
    assert(!strcmp(links[0].link_id, "83940"));
    if (argc == 2) {
        FILE *fixture = fopen(argv[1], "rb");
        assert(fixture);
        assert(!fseek(fixture, 0, SEEK_END));
        long length = ftell(fixture);
        assert(length > 0 && length < 1024 * 1024);
        assert(!fseek(fixture, 0, SEEK_SET));
        unsigned char *body = malloc((size_t)length);
        assert(body && fread(body, 1, (size_t)length, fixture) == (size_t)length);
        fclose(fixture);
        count = 0;
        pspkg_scan_links(body, (size_t)length, "ps5", "14552", links, &count, PSPKG_LINK_LIMIT);
        free(body);
        assert(count == 12);
        printf("Captured PSPKG response: %zu links\n", count);
    }
    puts("PSPKG parser checks passed");
}
