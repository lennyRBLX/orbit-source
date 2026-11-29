#include "catalog_archive.h"
#include "catalog_view.h"
#include "debrid.h"
#include "firmware.h"
#include "links.h"
#include "orbit.h"
#include "packages.h"
#include "remote_sources.h"

#include <assert.h>
#include <curl/curl.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

/* The fixture uses the real catalogue, URL policies and queue
 * snapshots. Console firmware, receipts and browser sessions are absent. */
bool orbit_is_stopping(void) { return orbit.stop; }
bool library_icon_url(const char *id, char *out, size_t cap) {
    (void)id; (void)out; (void)cap;
    return false;
}
bool firmware_known(uint32_t raw) { return raw != 0; }
void firmware_describe(cJSON *row, uint32_t raw) { (void)row; (void)raw; }
void firmware_describe_download(cJSON *row, const Job *job, uint32_t raw) {
    (void)row; (void)job; (void)raw;
}
cJSON *packages_for_download(const char *origin) { (void)origin; return NULL; }
bool job_active(const Job *j) { return !strcmp(j->status, "downloading"); }
bool job_can_refresh_link(const Job *j) { (void)j; return false; }
const char *notify_event_name(unsigned index) { (void)index; return NULL; }
/* User-pasted links are covered by the full service integration test. */
void link_kind(Release *r) { (void)r; }
bool link_release_valid(const Release *r) { (void)r; return false; }
bool link_url_allowed(const char *url) { (void)url; return false; }
void link_host(const char *url, char *out, size_t cap) { (void)url; if (cap) out[0] = 0; }
bool job_can_replace_link(const Job *j) { (void)j; return false; }
bool debrid_size_allowed(int64_t size) { return size <= 0 || size >= INT64_C(500000000); }
bool debrid_link_covered_locked(const Release *r) { (void)r; return false; }
unsigned debrid_cache_revision_locked(const Release *r) { (void)r; return 0; }
bool debrid_web_metadata(const Release *r, unsigned revision, bool check_account_list, int64_t *size, time_t *retry_at) {
    (void)r; (void)revision; (void)check_account_list; *size = 0; if (retry_at) *retry_at = 0; return false;
}

static void print_json(cJSON *value) {
    assert(value);
    char *json = cJSON_PrintUnformatted(value);
    assert(json);
    puts(json);
    free(json);
    cJSON_Delete(value);
}

static CatalogBody *view(bool addons) {
    bool gzip = false;
    CatalogBody *body = catalog_view_get(addons, &gzip);
    assert(body && !gzip);
    return body;
}

int main(int argc, char **argv) {
    assert(argc == 2);
    orbit.state_fd = open(argv[1], O_RDONLY | O_DIRECTORY);
    assert(orbit.state_fd >= 0);
    assert(!curl_global_init(CURL_GLOBAL_DEFAULT));
    assert(!catalog_init());
    catalog_load_cache();
    assert(!state_load());
    assert(!catalog_start());
    assert(!remote_sources_start());
    if (getenv("ORBIT_TEST_ART_ORIGIN")) {
        copy_text(orbit.state_dir, sizeof orbit.state_dir, argv[1]);
        assert(!art_start());
    }

    puts("true");
    fflush(stdout);
    char line[8192];
    while (fgets(line, sizeof line, stdin)) {
        cJSON *request = cJSON_Parse(line);
        assert(request);
        const char *op = json_text(request, "op");
        if (!strcmp(op, "catalog-status")) {
            print_json(catalog_status());
        } else if (!strcmp(op, "catalog-refresh")) {
            char error[256] = {0};
            printf("%d\n", catalog_refresh(error, sizeof error));
        } else if (!strcmp(op, "catalog-page")) {
            pthread_mutex_lock(&orbit.mutex);
            print_json(catalog_archive_page_locked(json_text(request, "ids")));
            pthread_mutex_unlock(&orbit.mutex);
        } else if (!strcmp(op, "catalog-detail")) {
            pthread_mutex_lock(&orbit.mutex);
            Release storage;
            const Release *found = release_find_into_locked(json_text(request, "id"), &storage);
            assert(found);
            Release selected = *found;
            cJSON *answer = cJSON_CreateObject();
            cJSON_AddArrayToObject(answer, "releases");
            cJSON_AddArrayToObject(answer, "pspkg");
            assert(catalog_archive_detail_locked(answer, &selected));
            print_json(answer);
            pthread_mutex_unlock(&orbit.mutex);
        } else if (!strcmp(op, "catalog-choice")) {
            pthread_mutex_lock(&orbit.mutex);
            Release storage;
            const Release *found = release_find_into_locked(json_text(request, "id"), &storage);
            Release saved;
            cJSON *row = found ? release_json(found) : cJSON_CreateNull();
            if (found) cJSON_AddBoolToObject(row, "fixtureParsed", !remote_release_parse(row, &saved));
            print_json(row);
            pthread_mutex_unlock(&orbit.mutex);
        } else if (!strcmp(op, "catalogue") || !strcmp(op, "catalog-addons")) {
            CatalogBody *body = view(!strcmp(op, "catalog-addons"));
            fwrite(catalog_body_data(body), 1, catalog_body_size(body), stdout);
            putchar('\n');
            catalog_body_release(body);
        } else if (!strcmp(op, "art")) {
            unsigned char *data = NULL;
            size_t size = 0;
            char mime[32];
            const char *game = json_text(request, "gameId"), *kind = json_text(request, "kind");
            const char *request_id = json_text(request, "request");
            int code = *game ? art_get(game, kind, cJSON_IsTrue(cJSON_GetObjectItemCaseSensitive(request, "catalogueOnly")),
                                       request_id, &data, &size, mime, sizeof mime) :
                art_get_urls(json_text(request, "url"), json_text(request, "fallback"), kind, request_id, &data, &size, mime, sizeof mime);
            if (cJSON_IsTrue(cJSON_GetObjectItemCaseSensitive(request, "inspect"))) {
                cJSON *result = cJSON_CreateObject();
                cJSON_AddNumberToObject(result, "code", code);
                if (data && size) {
                    cJSON_AddStringToObject(result, "mime", mime);
                    cJSON_AddNumberToObject(result, "lastByte", data[size - 1]);
                }
                print_json(result);
            } else printf("%d\n", code);
            art_response_free(data);
        } else if (!strcmp(op, "version")) {
            char title_id[16], version[32];
            int code = game_version_get(json_text(request, "gameId"), json_text(request, "platform"),
                                        json_text(request, "releaseId"), json_text(request, "request"), title_id, version);
            cJSON *result = cJSON_CreateObject();
            cJSON_AddNumberToObject(result, "code", code);
            if (code == 200) {
                cJSON_AddStringToObject(result, "titleId", title_id);
                cJSON_AddStringToObject(result, "version", version);
            }
            print_json(result);
        } else if (!strcmp(op, "pspkg-live")) {
            Release release;
            pthread_mutex_lock(&orbit.mutex);
            bool allowed = remote_pspkg_discovery_locked(json_text(request, "gameId"), json_text(request, "releaseId"), &release);
            pthread_mutex_unlock(&orbit.mutex);
            cJSON *result = cJSON_CreateObject();
            cJSON_AddBoolToObject(result, "allowed", allowed);
            if (allowed) {
                RemoteMetadataStatus status;
                cJSON *links = NULL;
                cJSON_Delete(remote_pspkg_public_fields(release.browser_url, &status, &orbit.stop, &links));
                cJSON_AddStringToObject(result, "status", remote_metadata_status(status));
                if (links) cJSON_AddItemToObject(result, "links", links);
            }
            print_json(result);
        } else if (!strcmp(op, "provider-page")) {
            print_json(cJSON_CreateString(remote_browser_provider(json_text(request, "url"))));
        } else if (!strcmp(op, "title-options")) {
            pthread_mutex_lock(&orbit.mutex);
            Release storage;
            const Release *found = release_find_into_locked(json_text(request, "id"), &storage);
            assert(found);
            Release selected = *found;
            cJSON *result = remote_title_options_locked(&selected);
            assert(catalog_archive_detail_locked(result, &selected));
            print_json(result);
            pthread_mutex_unlock(&orbit.mutex);
        } else if (!strcmp(op, "metadata-page")) {
            Release release = {.remote_page = true};
            copy_text(release.browser_url, sizeof release.browser_url, json_text(request, "url"));
            RemoteFileMetadata file;
            remote_download_metadata(&release, &file);
            cJSON *result = cJSON_CreateObject();
            cJSON_AddStringToObject(result, "status", remote_metadata_status(file.status));
            cJSON_AddNumberToObject(result, "sizeBytes", (double)file.size);
            cJSON_AddBoolToObject(result, "exact", file.exact);
            print_json(result);
        } else if (!strcmp(op, "replay")) {
            pthread_mutex_lock(&orbit.mutex);
            print_json(remote_catalog_diagnostics_locked(cJSON_GetObjectItemCaseSensitive(request, "entry"),
                                                         json_text(request, "source")));
            pthread_mutex_unlock(&orbit.mutex);
        } else if (!strcmp(op, "pspkg-links")) {
            const char *page = "https://pspkg.com/ps5/download-game-123.html";
            const char *html = json_text(request, "html");
            const cJSON *heading = cJSON_GetObjectItemCaseSensitive(request, "heading");
            print_json(cJSON_IsString(heading) ? remote_pspkg_session_links(html, page, heading->valuestring)
                                             : remote_pspkg_links(html, page));
        } else if (!strcmp(op, "pspkg-job-page")) {
            Release release, saved;
            const char *source = json_text(request, "source");
            const cJSON *entry = cJSON_GetObjectItemCaseSensitive(request, "entry");
            assert(!pegasus_entry_to_release(entry, source, &release));
            copy_text(release.remote_provider_page, sizeof release.remote_provider_page, json_text(request, "url"));
            cJSON *snapshot = release_json(&release);
            bool valid = !remote_release_parse(snapshot, &saved);
            cJSON_AddBoolToObject(snapshot, "valid", valid);
            if (valid) {
                char canonical[sizeof saved.url], host[254];
                cJSON_AddStringToObject(snapshot, "torboxUrl", provider_torbox_url(&saved, canonical));
                if (remote_link_host(&saved, host, sizeof host)) cJSON_AddStringToObject(snapshot, "torboxHost", host);
            }
            print_json(snapshot);
        } else if (!strcmp(op, "pspkg-candidate")) {
            Release release = {0};
            copy_text(release.source, sizeof release.source, "pspkg");
            copy_text(release.remote_catalog_id, sizeof release.remote_catalog_id, PSPKG_PS5_SOURCE);
            copy_text(release.title_id, sizeof release.title_id, "P5012345abcdef");
            release.remote_page = true;
            cJSON *answer = cJSON_CreateBool(provider_capture_url(&release, json_text(request, "url")));
            print_json(answer);
        } else if (!strcmp(op, "parse")) {
            const cJSON *feed = cJSON_GetObjectItemCaseSensitive(request, "feed");
            char *body = cJSON_PrintUnformatted(feed);
            Release *releases = NULL;
            size_t count = 0, skipped = 0;
            const char *source = json_text(request, "source");
            int code = body ? remote_catalog_parse(body, strlen(body), source,
                                                    &releases, &count, &skipped) : -1;
            cJSON *result = cJSON_CreateObject();
            cJSON_AddNumberToObject(result, "code", code);
            cJSON_AddNumberToObject(result, "skipped", skipped);
            cJSON *rows = cJSON_AddArrayToObject(result, "releases");
            for (size_t i = 0; !code && i < count; i++)
                cJSON_AddItemToArray(rows, release_json(&releases[i]));
            print_json(result);
            free(releases);
            free(body);
        } else if (!strcmp(op, "map") || !strcmp(op, "resolve")) {
            Release release, saved;
            const cJSON *row = cJSON_GetObjectItemCaseSensitive(request, "entry");
            const char *source = cJSON_IsTrue(cJSON_GetObjectItemCaseSensitive(request, "padrino"))
                ? PADRINO_SOURCE : "evox-coreos";
            int code = pegasus_entry_to_release(row, source, &release);
            bool resolve = !strcmp(op, "resolve"), pending = !code && remote_page_pending(&release);
            if (resolve && pending) {
                Release locator;
                char error[256] = "";
                code = remote_download_resolve(&release, &locator, NULL, error, sizeof error);
            }
            if (code) printf("%d\n", code);
            else if (resolve && !pending) print_json(cJSON_CreateNull());
            else {
                cJSON *snapshot = release_json(&release);
                if (!remote_page_pending(&release))
                    cJSON_AddBoolToObject(snapshot, "fixtureRoundTrip",
                        !remote_release_parse(snapshot, &saved) && !memcmp(&release, &saved, sizeof release));
                print_json(snapshot);
            }
        } else if (!strcmp(op, "resave-state")) {
            pthread_mutex_lock(&orbit.mutex);
            printf("%d\n", state_save_locked());
            pthread_mutex_unlock(&orbit.mutex);
        } else if (!strcmp(op, "save-job")) {
            pthread_mutex_lock(&orbit.mutex);
            Release storage;
            const Release *release = release_find_into_locked(json_text(request, "id"), &storage);
            assert(release);
            Job *j = &orbit.jobs[orbit.job_count++];
            j->release = *release;
            copy_text(j->id, sizeof j->id, "0123456789abcdef");
            copy_text(j->release_id, sizeof j->release_id, release->id);
            copy_text(j->status, sizeof j->status, "paused");
            copy_text(j->delivery, sizeof j->delivery, "direct");
            copy_text(j->filename, sizeof j->filename, release->filename);
            j->inspected_size = 41;
            copy_text(j->inspected_format, sizeof j->inspected_format, "Game folder");
            printf("%d\n", state_save_locked());
            pthread_mutex_unlock(&orbit.mutex);
        } else {
            pthread_mutex_lock(&orbit.mutex);
            if (!strcmp(op, "jobs")) {
                print_json(jobs_json_locked());
            } else if (!strcmp(op, "metadata")) {
                print_json(remote_metadata_json_locked(json_text(request, "ids")));
            } else {
                assert(!"Unknown test command");
            }
            pthread_mutex_unlock(&orbit.mutex);
        }
        cJSON_Delete(request);
        fflush(stdout);
    }
    orbit.stop = true;
    if (getenv("ORBIT_TEST_ART_ORIGIN")) art_stop();
    remote_sources_stop();
    catalog_view_clear();
    cJSON_Delete(orbit.catalog);
    cJSON_Delete(orbit.addons);
    close(orbit.state_fd);
    catalog_stop();
    curl_global_cleanup();
    return 0;
}
