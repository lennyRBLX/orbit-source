#ifndef ORBIT_REMOTE_SOURCES_H
#define ORBIT_REMOTE_SOURCES_H

#define PADRINO_SOURCE "padrino"
#define PSPKG_PS5_SOURCE "pspkg-ps5"
#define PSPKG_PS4_SOURCE "pspkg-ps4"
#define PADRINO_OPTION_LIMIT 24576
#define PSPKG_INDEX_LIMIT 8192
#define METADATA_REQUEST_LIMIT 32

#include "orbit.h"
#include "pspkg.h"
#include <curl/curl.h>

/* Startup loads the built-in catalogues and their cache before reading the queue. */
int remote_sources_load(void);
#ifdef ORBIT_TEST
cJSON *remote_pspkg_preview(const char *source_id, const char *url,
                            size_t game_limit);
#endif
#ifdef ORBIT_REMOTE_TEST_CLOCK
cJSON *remote_sources_test_status_locked(void);
void remote_sources_test_refresh_locked(void);
#endif
cJSON *remote_pspkg_links(const char *html, const char *page);
cJSON *remote_pspkg_session_links(const char *html, const char *page, const char *heading);
void remote_pspkg_identify_choice(Release *release, const char *url, size_t index);
int remote_sources_start(void);
void remote_sources_stop(void);
void remote_sources_tick(void);
bool remote_source_enabled_locked(const Release *release);
cJSON *remote_sources_diagnostics_locked(void);
unsigned long remote_sources_generation_locked(void);

/* Pegasus package adapter and validation of queued remote snapshots. */
int pegasus_entry_to_release(const cJSON *entry, const char *source_id, Release *release);
bool remote_page_pending(const Release *release);
const char *remote_browser_provider(const char *url);
bool remote_archive_url(const char *url);
bool remote_link_host(const Release *release, char *host, size_t cap);
bool remote_link_missing_locked(const Release *release);
void remote_mark_missing_locked(const Release *release);
/* The release must be a live catalogue entry. */
const char *remote_mirror_group_locked(const Release *release);
bool remote_next_mirror_locked(const Release *release, const char *after, Release *mirror);
bool remote_mirror_locked(const Release *release, const char *id, Release *mirror, bool torbox);
bool remote_torbox_route_locked(const Release *release, Release *route);
bool remote_direct_route_locked(const Release *release, Release *route);
int64_t remote_torbox_size_locked(const Release *release);
bool remote_link_listed_locked(const Release *release);
bool remote_link_archive_requires_login_locked(const Release *release);
void remote_torbox_changed_locked(void);
void remote_archive_account_changed_locked(void);
/* Acquires orbit.mutex to check provider metadata. */
bool remote_mirror_file(const Release *selected, const Release *file);
const char *remote_library_filename_locked(const Release *release, bool request);
bool remote_metadata_option(const Release *release);
bool remote_link_missing_locked(const Release *release);
void remote_mark_missing_locked(const Release *release);
bool remote_url_filename(const char *url, char *name, size_t cap);
bool release_filename_matches(const Release *release, const char *name);
const char *remote_multipart_number(const char *label);
const char *remote_label_format(const char *label);
int remote_file_format(Release *release, const char *name);
int remote_file_detected_format(Release *release, const char *name, const char *suffix);
int remote_provider_file_format(Release *release, const char *name, const char *detected);
int direct_file_format(Release *release, const char *name);
bool direct_release_init(Release *release, const char *url);
int direct_release_parse(const cJSON *entry, Release *release);
/* FreeBSD UFS2 places fs_magic 1372 bytes into the 64 KiB superblock. */
#define DOWNLOAD_UFS_MAGIC_OFFSET (65536 + 1372)
typedef struct {
    unsigned char prefix[16];
    unsigned char ufs_magic[4];
} DownloadSample;
bool download_file_magic(const Release *release, const DownloadSample *sample, size_t length);
enum { REMOTE_DOWNLOAD_MISSING = -2 };
#define REMOTE_DOWNLOAD_REMOVED "The source no longer has this file. Choose another download option if there is one."
bool remote_download_html_missing(long status, const char *html, bool challenge);
int remote_download_resolve(Release *release, Release *locator, atomic_bool *cancel,
                            char *error, size_t cap);
bool remote_download_confirm_missing(const char *url, atomic_bool *cancel);
int remote_download_verify(Release *release, const char *url, atomic_bool *cancel,
                           char *error, size_t cap);
typedef enum {
    REMOTE_METADATA_NONE, REMOTE_METADATA_FOUND, REMOTE_METADATA_MISSING, REMOTE_METADATA_INTERACTIVE,
    REMOTE_METADATA_CHALLENGE, REMOTE_METADATA_TIMEOUT, REMOTE_METADATA_NETWORK, REMOTE_METADATA_HTTP,
    REMOTE_METADATA_REDIRECT, REMOTE_METADATA_TOO_LARGE, REMOTE_METADATA_NO_SIZE,
    REMOTE_METADATA_AMBIGUOUS, REMOTE_METADATA_UNSUPPORTED,
    REMOTE_METADATA_ARCHIVE_LOGIN,
} RemoteMetadataStatus;
const char *remote_metadata_status(RemoteMetadataStatus status);
const char *remote_patch_artwork_term(const Release *release);
bool remote_patch_icon(const char *term, bool ps5, char *out, size_t cap);
void remote_pspkg_patch_metadata(PspkgLink *links, size_t count, bool ps5, atomic_bool *cancel);
cJSON *remote_pspkg_public_fields(const char *url, RemoteMetadataStatus *status, atomic_bool *cancel,
                                 cJSON **public_links);
const char *remote_pspkg_content_kind(const char *label, const char *filename, const char *group,
                                      const char *edition);
typedef struct {
    RemoteMetadataStatus status;
    unsigned confidence, candidate_count;
    long http_status;
    bool attempted, archive_requires_login;
    int64_t candidates[12];
    char effective_host[254];
    char pspkg_title_ids[12][10];
    char filename[160];
    char format[24], compression[16];
    int64_t size;
    bool exact;
} RemoteFileMetadata;
const char *remote_pspkg_route(const char *url, bool intermediate, atomic_bool *cancel,
                               char *out, size_t cap, RemoteFileMetadata *metadata);
bool remote_pspkg_provider_page(const char *url, char *out, size_t cap);
bool remote_pspkg_external_page(const char *url);
/* NULL means the browser session could not resolve the handoff. */
const char *remote_pspkg_verified_provider(const char *page, const PspkgLink *link, CURL *cookies, int user,
                                           atomic_bool *cancel, char *out, size_t cap);
bool remote_pspkg_provider_metadata(const char *url, atomic_bool *cancel, RemoteFileMetadata *metadata);
bool remote_download_metadata(const Release *release, RemoteFileMetadata *metadata, cJSON **links);
cJSON *remote_metadata_json_locked(const char *ids);
int remote_release_parse(const cJSON *entry, Release *release);
int remote_catalog_parse(const char *body, size_t length, const char *source_id,
                         Release **releases, size_t *count, size_t *skipped);
int remote_catalog_title(const char *body, size_t length, const char *source_id, const char *title_id,
                         Release **releases, size_t *count);
const cJSON *remote_library_pspkg_links_locked(const Release *listing, const Release *game, bool request);
bool remote_library_pspkg_build(const Release *listing, const cJSON *link, size_t index, Release *out);
const Release *remote_library_options_locked(const char *title_id, size_t *count);
unsigned long remote_library_generation_locked(void);
cJSON *remote_title_options_locked(const Release *selected);
Release *remote_title_find_locked(const char *id);
cJSON *remote_catalog_diagnostics_locked(const cJSON *entry, const char *source_id);
cJSON *remote_source_package_diagnostics_locked(const char *source, const char *package);
int padrino_catalog_load(Release **releases, size_t *count, time_t *snapshot_at);
const cJSON *padrino_game(const char *title_id);
bool catalog_apply_release_day(cJSON *entry, const char *title_id);
const cJSON *padrino_packages(void);
const char *padrino_artwork(const cJSON *entry, const cJSON *game, const char *field);
void padrino_catalog_clear(void);

#endif
