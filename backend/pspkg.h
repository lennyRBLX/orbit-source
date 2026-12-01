#ifndef ORBIT_PSPKG_H
#define ORBIT_PSPKG_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#define PSPKG_LINK_LIMIT 64
/* A listing can contain many editions, groups and mirrors. Browser handoff
 * batches remain limited separately. */
#define PSPKG_CHOICE_LIMIT 256

typedef struct {
    char edition_id[13];
    char link_id[13];
    char url[2048], provider[256];
    char label[128], edition[128], title_id[16], version[32], region[32], format[24], compression[16];
    char game_name[128], patch_version[32], patch_title_id[10], patch_region[5];
    char group[128], filename[160], archive_password[129], content_kind[8];
    char reason[32];
    char option_id[24]; /* Queued release ID, assigned only to resolved download options. */
    int64_t size, torbox_size;
    unsigned torbox_cached_revision;
    uint16_t mirror_of; /* One-based primary slot for a resolved duplicate. */
    bool intermediate, external_page, size_exact, archive_requires_login;
} PspkgLink;

/* Only the general PS4/PS5 game paths are accepted. No Arabic paths. */
bool pspkg_download_page(const char *game, char *out, size_t cap);
bool pspkg_page_matches(const char *game, const char *page);
bool pspkg_page_identity(const char *page, char *platform, size_t platform_cap,
                         char *game_id, size_t id_cap);
bool pspkg_page_redirect(const char *page, const char *redirect);
bool pspkg_link_ids(const char *url, const char *page, const char *platform, const char *game_id,
                    char edition_id[13], char link_id[13]);
bool pspkg_link_matches(const char *url, const char *page, const char *platform,
                        const char *game_id, const char *edition_id);
bool pspkg_resolve_form(const char *html, char *form, size_t cap, unsigned *wait_ms);
const char *pspkg_title_id(const char *text);
void pspkg_version(const char *edition, const char *filename, char *out, size_t cap);
void pspkg_display_version(const char *edition, const char *filename, char *out, size_t cap);
bool pspkg_patch_matches(const char *version, const char *patch, bool ps5);
int pspkg_compare_versions(const char *a, const char *b);
/* Reads only PSPKG link IDs for the selected game from browser memory. */
void pspkg_scan_links(const unsigned char *bytes, size_t length, const char *platform,
                      const char *game_id, PspkgLink *links, size_t *count, size_t cap);

#ifdef ORBIT_TEST
void pspkg_enable_test_origin(void);
#endif
#endif
