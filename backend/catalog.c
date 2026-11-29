/* The runtime catalog is published as a single validated archive snapshot. */
#include "catalog_archive.h"
#include "catalog_view.h"
#include "trust_store.h"
#include "links.h"
#include "state_file.h"
#include <ctype.h>
#include <curl/curl.h>
#include <errno.h>
#include <fcntl.h>
#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

#define CATALOG_URL "https://raw.githubusercontent.com/lennyRBLX/orbit-store-ps5/main/data/manifest.json"
#define CHECK_INTERVAL (6 * 60 * 60)
#define RETRY_MIN 15
#define REFRESH_COOLDOWN 60
#define CACHE_NAME "catalogue.pb.cache"
#define CACHE_MAGIC "ORBITPB1"
#define CACHE_HEADER (8 + 4 * CATALOG_ARCHIVE_FILE_COUNT)
#define CACHE_LIMIT (CACHE_HEADER + CATALOG_ARCHIVE_MANIFEST_MAX + 4 * CATALOG_ARCHIVE_COMPRESSED_MAX)

static struct {
    pthread_cond_t changed;
    pthread_t thread;
    bool started, stop, pending, busy, cached;
    unsigned failures;
    time_t checked, updated, check_after, next_check;
    char error[256];
} refresh = {.changed = PTHREAD_COND_INITIALIZER}; /* orbit.mutex */

static bool text_field(const cJSON *o, const char *key, char *out, size_t cap, bool required) {
    const cJSON *v = cJSON_GetObjectItemCaseSensitive(o, key);
    if (!required && (!v || cJSON_IsNull(v))) {
        out[0] = 0;
        return true;
    }
    if (!cJSON_IsString(v) || strlen(v->valuestring) >= cap || (required && !*v->valuestring))
        return false;
    for (const unsigned char *p = (const void *)v->valuestring; *p; p++)
        if (*p < 32 || *p == 127)
            return false;
    copy_text(out, cap, v->valuestring);
    return true;
}
static bool identifier(const char *id) {
    if (!*id)
        return false;
    for (; *id; id++)
        if (!isalnum((unsigned char)*id) && *id != '-' && *id != '_' && *id != '.')
            return false;
    return true;
}
/* Display and installation context is never a transfer path or proof of compatibility. */
int release_context_parse(const cJSON *x, Release *r) {
    if (!x || cJSON_IsNull(x)) return 0;
    if (!cJSON_IsObject(x)) return -1;
#define FIELD(k, f) if (!text_field(x, k, r->f, sizeof r->f, false)) return -1
    FIELD("title", title); FIELD("titleId", title_id); FIELD("platform", platform);
    FIELD("gameId", game_id); FIELD("format", format);
    FIELD("contentFormat", content_format);
    FIELD("assetCompression", asset_compression);
    FIELD("addonId", addon_id); FIELD("baseGameId", base_game_id);
    FIELD("baseGameTitle", base_title); FIELD("addonType", addon_type); FIELD("contentId", content_id);
#undef FIELD
    const cJSON *requirements = cJSON_GetObjectItemCaseSensitive(x, "requirements");
    if (r->addon_id[0]) {
        if (!identifier(r->addon_id) || strcmp(r->addon_id, r->game_id) ||
            !identifier(r->base_game_id) || !strcmp(r->base_game_id, r->game_id) || !r->base_title[0] ||
            (strcmp(r->addon_type, "expansion") && strcmp(r->addon_type, "content-pack") &&
             strcmp(r->addon_type, "activation") && strcmp(r->addon_type, "bundle")) ||
            (strcmp(r->format, "PKG") && strcmp(r->format, "FPKG") && strcmp(r->format, "Unknown")) ||
            !cJSON_IsObject(requirements)) return -1;
        if (r->content_id[0]) {
            if ((strlen(r->content_id) < 21 || strlen(r->content_id) > 36) || r->content_id[6] != '-' || r->content_id[16] != '_' ||
                r->content_id[19] != '-' || strncmp(r->content_id + 7, r->title_id, 9)) return -1;
            for (const char *p = r->content_id; *p; p++)
                if (!(*p >= 'A' && *p <= 'Z') && !isdigit((unsigned char)*p) && *p != '_' && *p != '-') return -1;
        }
        const cJSON *tids = cJSON_GetObjectItemCaseSensitive(requirements, "titleIds");
        const cJSON *tid = cJSON_GetArrayItem(tids, 0);
        char edition[256], minimum[32], notes[1024];
        if (!cJSON_IsArray(tids) || cJSON_GetArraySize(tids) != 1 || !cJSON_IsString(tid) ||
            strcmp(tid->valuestring, r->title_id) ||
            !text_field(requirements, "edition", edition, sizeof edition, false) ||
            !text_field(requirements, "minimumVersion", minimum, sizeof minimum, false) ||
            !text_field(requirements, "notes", notes, sizeof notes, false)) return -1;
        char *encoded = cJSON_PrintUnformatted(requirements);
        if (!encoded) return -1;
        bool fits = strlen(encoded) < sizeof r->requirements;
        if (fits) copy_text(r->requirements, sizeof r->requirements, encoded);
        free(encoded);
        if (!fits) return -1;
    } else if (r->base_game_id[0] || r->base_title[0] || r->addon_type[0] || r->content_id[0] || requirements) return -1;
    return 0;
}
cJSON *release_context_json(const Release *r) {
    cJSON *o = cJSON_CreateObject();
#define FIELD(k, f) cJSON_AddStringToObject(o, k, r->f)
    FIELD("title", title); FIELD("titleId", title_id); FIELD("platform", platform);
    FIELD("gameId", game_id); FIELD("format", format);
    if (r->content_format[0]) { FIELD("contentFormat", content_format); }
    if (r->asset_compression[0]) { FIELD("assetCompression", asset_compression); }
    if (r->addon_id[0]) {
        FIELD("addonId", addon_id); FIELD("baseGameId", base_game_id); FIELD("baseGameTitle", base_title);
        FIELD("addonType", addon_type); FIELD("contentId", content_id);
        cJSON_AddItemToObject(o, "requirements", cJSON_Parse(r->requirements));
    }
#undef FIELD
    return o;
}
int release_parse(const cJSON *x, Release *r, bool diagnostic) {
    memset(r, 0, sizeof *r);
    if (!cJSON_IsObject(x))
        return -1;
#define FIELD(k, f, required) if (!text_field(x, k, r->f, sizeof r->f, required)) return -1
    FIELD("id", id, true);
    FIELD("title", title, true);
    /* Optional display metadata. An unusable value disqualifies version
     * matching without making the rest of an older catalogue unreadable. */
    if (!text_field(x, "version", r->remote_version, sizeof r->remote_version, false))
        copy_text(r->remote_version, sizeof r->remote_version, "?");
    if (!text_field(x, "edition", r->remote_edition, sizeof r->remote_edition, false))
        copy_text(r->remote_edition, sizeof r->remote_edition, "?");
    FIELD("titleId", title_id, false);
    FIELD("platform", platform, false);
    FIELD("gameId", game_id, false);
    FIELD("filename", filename, true);
    FIELD("url", url, true);
    FIELD("sha256", sha256, false);
    FIELD("sourceId", source, false);
    FIELD("format", format, false);
    FIELD("contentFormat", content_format, false);
    FIELD("assetCompression", asset_compression, false);
    FIELD("browserUrl", browser_url, false);
    FIELD("compression", compression, false);
    FIELD("archivePassword", archive_password, false);
    FIELD("addonId", addon_id, false);
    FIELD("baseGameId", base_game_id, false);
    FIELD("baseGameTitle", base_title, false);
    FIELD("addonType", addon_type, false);
    FIELD("contentId", content_id, false);
#undef FIELD
    const cJSON *size = cJSON_GetObjectItemCaseSensitive(x, "sizeBytes");
    if (!identifier(r->id) || !cJSON_IsNumber(size) || !isfinite(size->valuedouble) ||
        size->valuedouble < 1 || size->valuedouble > 9007199254740991.0 ||
        floor(size->valuedouble) != size->valuedouble || strchr(r->filename, '/') ||
        strchr(r->filename, '\\') || strstr(r->filename, ".."))
        return -1;
    r->size = (int64_t)size->valuedouble;
    /* A download from a link the user pasted: only ever from the saved queue. */
    if (!strcmp(r->source, "link")) {
        const cJSON *contents = cJSON_GetObjectItemCaseSensitive(x, "archiveContents");
        const cJSON *extracted = cJSON_GetObjectItemCaseSensitive(x, "extractedBytes");
        r->archive_unverified = cJSON_IsString(contents) && !strcmp(contents->valuestring, "unverified");
        if ((contents && !r->archive_unverified) || (extracted && !cJSON_IsNull(extracted)) ||
            cJSON_GetObjectItemCaseSensitive(x, "requirements")) return -1;
        if (!diagnostic || !link_release_valid(r)) return -1;
        link_kind(r);
        return 0;
    }
    if (*r->sha256) {
        if (strlen(r->sha256) != 64)
            return -1;
        for (const char *p = r->sha256; *p; p++)
            if (!isxdigit((unsigned char)*p))
                return -1;
    }
    /* A compressed option names its archive type and the total size of the
     * files inside, which space checks reserve alongside the archive. */
    const cJSON *contents = cJSON_GetObjectItemCaseSensitive(x, "archiveContents");
    r->archive_unverified = cJSON_IsString(contents) && !strcmp(contents->valuestring, "unverified");
    if ((contents && !r->archive_unverified) ||
        (r->archive_unverified != !strcmp(r->format, "Unknown")) ||
        (r->archive_unverified && !*r->compression)) return -1;
    if (r->content_format[0] && (strcmp(r->content_format, "LZ4") ||
        strncmp(r->title_id, "PPSA", 4) || r->addon_id[0] || !r->compression[0] ||
        (strcmp(r->format, "Unknown") && strcmp(r->format, "Game folder")))) return -1;
    /* Older v8 readers ignore this additive field and keep the game-folder
     * identity. Extending contentFormat would make those readers reject feeds. */
    if (r->asset_compression[0] && (strcmp(r->asset_compression, "ZSTD") ||
        r->content_format[0] || strncmp(r->title_id, "PPSA", 4) || r->addon_id[0] ||
        !r->compression[0] || (strcmp(r->format, "Unknown") && strcmp(r->format, "Game folder")))) return -1;
    const cJSON *extracted = cJSON_GetObjectItemCaseSensitive(x, "extractedBytes");
    if (*r->compression) {
        const char *suffix = !strcmp(r->compression, "zip") ? ".zip"
                             : !strcmp(r->compression, "7z") ? ".7z"
                             : !strcmp(r->compression, "rar") ? ".rar" : NULL;
        size_t length = strlen(r->filename), k = suffix ? strlen(suffix) : 0;
        /* Preserve a provider's .7z name when the actual decoder is RAR.
         * Extraction continues to require RAR data. */
        if (suffix && !strcmp(r->compression, "rar") && length > 3 &&
            !strcasecmp(r->filename + length - 3, ".7z")) {
            suffix = ".7z";
            k = 3;
        }
        if (!suffix || length <= k || strcasecmp(r->filename + length - k, suffix) ||
            (r->archive_unverified ? extracted && !cJSON_IsNull(extracted) :
             !cJSON_IsNumber(extracted) || !isfinite(extracted->valuedouble) ||
             extracted->valuedouble < 1 || extracted->valuedouble > 9007199254740991.0 ||
             floor(extracted->valuedouble) != extracted->valuedouble))
            return -1;
        r->extracted_size = r->archive_unverified ? 0 : (int64_t)extracted->valuedouble;
    } else if ((extracted && !cJSON_IsNull(extracted)) || *r->archive_password)
        return -1;
    if (!strcmp(r->id, "orbit-network-check"))
        return diagnostic && r->size == 1084 &&
            !strcmp(r->filename, "Orbit-connection-test.txt") &&
            !strcmp(r->url, "https://raw.githubusercontent.com/DaveGamble/cJSON/v1.7.19/LICENSE") &&
            !strcmp(r->sha256, "a36dda207c36db5818729c54e7ad4e8b0c6fba847491ba64f372c1a2037b6d5c") ? 0 : -1;
    if (!identifier(r->game_id) || !*r->title_id ||
        (strcmp(r->format, "FFPFSC") && strcmp(r->format, "exFAT") && strcmp(r->format, "FPKG") && strcmp(r->format, "PKG") &&
         ((strcmp(r->format, "Game folder") || !r->compression[0]) && !r->archive_unverified)))
        return -1;
    if (strlen(r->title_id) != 9 ||
        (strncmp(r->title_id, "PPSA", 4) && strncmp(r->title_id, "CUSA", 4))) return -1;
    for (int k = 4; k < 9; k++) if (!isdigit((unsigned char)r->title_id[k])) return -1;
    const char *platform = !strncmp(r->title_id, "CUSA", 4) ? "ps4" : "ps5";
    if ((*r->platform && strcmp(r->platform, platform)) ||
        (!strcmp(platform, "ps4") && strcmp(r->format, "FPKG") && strcmp(r->format, "PKG") && !r->archive_unverified) ||
        (!strcmp(platform, "ps5") && !strcmp(r->format, "PKG") && !r->addon_id[0])) return -1;
    copy_text(r->platform, sizeof r->platform, platform);
    if (release_context_parse(x, r)) return -1;
    const char *prefixes[] = {"PPSA", "CUSA"};
    for (size_t k = 0; k < 2; k++)
        for (const char *p = strstr(r->filename, prefixes[k]); p; p = strstr(p + 4, prefixes[k]))
            if (strncmp(p, r->title_id, 9) || isdigit((unsigned char)p[9])) return -1;
#ifdef ORBIT_TEST
    if (provider_supported(r)) return 0;
#endif
    return (provider_url_supported(r) || provider_browser_supported(r)) &&
        (!r->browser_url[0] || provider_browser_supported(r)) ? 0 : -1;
}
cJSON *release_json(const Release *r) {
    cJSON *o = cJSON_CreateObject();
#define FIELD(k, f) cJSON_AddStringToObject(o, k, r->f)
    FIELD("id", id); FIELD("title", title); FIELD("titleId", title_id);
    FIELD("gameId", game_id); FIELD("filename", filename); FIELD("url", url);
    FIELD("platform", platform);
    FIELD("sha256", sha256); FIELD("sourceId", source); FIELD("format", format);
    if (r->content_format[0]) { FIELD("contentFormat", content_format); }
    if (r->asset_compression[0]) { FIELD("assetCompression", asset_compression); }
    if (r->addon_id[0]) {
        FIELD("addonId", addon_id); FIELD("baseGameId", base_game_id);
        FIELD("baseGameTitle", base_title); FIELD("addonType", addon_type);
        if (r->content_id[0]) { FIELD("contentId", content_id); }
        cJSON_AddItemToObject(o, "requirements", cJSON_Parse(r->requirements));
    }
    if (r->browser_url[0]) { FIELD("browserUrl", browser_url); }
    if (r->remote_catalog_id[0]) { FIELD("remoteCatalogId", remote_catalog_id); }
    if (r->remote_label[0]) { FIELD("remoteLabel", remote_label); }
    if (r->remote_choice[0]) { FIELD("sourceChoice", remote_choice); }
    if (r->remote_provider_page[0]) { FIELD("providerPage", remote_provider_page); }
    if (r->remote_edition[0]) { FIELD("edition", remote_edition); }
    if (r->remote_version[0]) { FIELD("version", remote_version); }
    if (r->remote_region[0]) { FIELD("region", remote_region); }
    if (r->remote_source_page[0]) { FIELD("sourcePage", remote_source_page); }
    if (r->remote_format_hint[0]) { FIELD("formatHint", remote_format_hint); }
    if (r->remote_compression_hint[0]) { FIELD("compressionHint", remote_compression_hint); }
    if (r->remote_filename[0]) { FIELD("filenameHint", remote_filename); }
    if (r->remote_filename_synthetic) cJSON_AddTrueToObject(o, "syntheticFilename");
    if (r->remote_image_suffix_added) cJSON_AddTrueToObject(o, "addedImageSuffix");
    if (r->remote_page) cJSON_AddTrueToObject(o, "remotePage");
    if (r->mirror_key[0]) { FIELD("mirrorKey", mirror_key); }
    if (r->archive_password[0]) { FIELD("archivePassword", archive_password); }
    if (r->compression[0]) {
        FIELD("compression", compression);
        if (r->archive_unverified) cJSON_AddStringToObject(o, "archiveContents", "unverified");
        else cJSON_AddNumberToObject(o, "extractedBytes", (double)r->extracted_size);
    }
#undef FIELD
    cJSON_AddNumberToObject(o, "sizeBytes", (double)r->size);
    if (r->display_size > 0) cJSON_AddNumberToObject(o, "sizeEstimateBytes", (double)r->display_size);
    return o;
}
void release_download_title(const Release *r, char *out, size_t cap) {
    if (r->addon_id[0]) snprintf(out, cap, "%s · %s · DLC", r->base_title, r->title);
    else copy_text(out, cap, r->title);
}

int catalog_init(void) {
    orbit.catalog = cJSON_CreateArray();
    orbit.addons = cJSON_CreateArray();
    if (!orbit.catalog || !orbit.addons) return -1;
    Release *test = &orbit.releases[0];
    copy_text(test->id, sizeof test->id, "orbit-network-check");
    copy_text(test->title, sizeof test->title, "Orbit connection test");
    copy_text(test->filename, sizeof test->filename, "Orbit-connection-test.txt");
    copy_text(test->url, sizeof test->url, "https://raw.githubusercontent.com/DaveGamble/cJSON/v1.7.19/LICENSE");
    copy_text(test->sha256, sizeof test->sha256, "a36dda207c36db5818729c54e7ad4e8b0c6fba847491ba64f372c1a2037b6d5c");
    test->size = 1084;
    orbit.release_count = 1;
    return 0;
}

static bool stopping(void) {
    pthread_mutex_lock(&orbit.mutex);
    bool stopped = refresh.stop || orbit.stop;
    pthread_mutex_unlock(&orbit.mutex);
    return stopped;
}

static int save_cache(const CatalogArchiveFile files[CATALOG_ARCHIVE_FILE_COUNT]) {
    size_t bytes = CACHE_HEADER;
    for (size_t i = 0; i < CATALOG_ARCHIVE_FILE_COUNT; i++) bytes += files[i].size;
    unsigned char *data = malloc(bytes);
    if (!data) return -1;
    memcpy(data, CACHE_MAGIC, 8);
    size_t position = CACHE_HEADER;
    for (size_t i = 0; i < CATALOG_ARCHIVE_FILE_COUNT; i++) {
        for (unsigned n = 0; n < 4; n++) data[8 + i * 4 + n] = (unsigned char)(files[i].size >> (8 * n));
        memcpy(data + position, files[i].data, files[i].size);
        position += files[i].size;
    }
    int result = state_file_replace(orbit.state_fd, CACHE_NAME, "catalogue.pb.new", (char *)data, bytes);
    free(data);
    return result;
}

static void publish(CatalogArchive *archive) {
    pthread_mutex_lock(&orbit.mutex);
    if (!refresh.stop && !orbit.stop) {
        archive = catalog_archive_replace_locked(archive);
        refresh.cached = true;
        refresh.updated = time(NULL);
    }
    pthread_mutex_unlock(&orbit.mutex);
    catalog_archive_free(archive);
}

void catalog_load_cache(void) {
    int fd = openat(orbit.state_fd, CACHE_NAME, O_RDONLY | O_NOFOLLOW | O_NONBLOCK);
    if (fd < 0 && errno == ENOENT) return;
    struct stat st;
    unsigned char *data = NULL;
    size_t n = 0;
    CatalogArchive *archive = NULL;
    if (fd >= 0 && !fstat(fd, &st) && S_ISREG(st.st_mode) &&
        st.st_size >= (off_t)CACHE_HEADER && st.st_size <= (off_t)CACHE_LIMIT) {
        data = malloc((size_t)st.st_size);
        if (data) while (n < (size_t)st.st_size) {
            ssize_t got = read(fd, data + n, (size_t)st.st_size - n);
            if (got < 0 && errno == EINTR) continue;
            if (got <= 0) break;
            n += (size_t)got;
        }
    }
    if (fd >= 0) close(fd);
    if (data && n == (size_t)st.st_size && !memcmp(data, CACHE_MAGIC, 8)) {
        CatalogArchiveFile files[CATALOG_ARCHIVE_FILE_COUNT] = {0};
        size_t position = CACHE_HEADER;
        for (size_t i = 0; i < CATALOG_ARCHIVE_FILE_COUNT && position <= n; i++) {
            size_t length = 0;
            for (unsigned j = 0; j < 4; j++) length |= (size_t)data[8 + i * 4 + j] << (8 * j);
            if (!length || length > n - position) { position = n + 1; break; }
            files[i] = (CatalogArchiveFile){data + position, length};
            position += length;
        }
        CatalogArchiveManifest manifest;
        if (position == n && files[CATALOG_ARCHIVE_FILE_COUNT - 1].size &&
            catalog_archive_manifest(files[0], &manifest)) archive = catalog_archive_decode(files, &manifest);
    }
    free(data);
    if (archive) publish(archive);
    else copy_text(refresh.error, sizeof refresh.error, "The saved catalogue could not be read.");
}

static const char *feed_url(void) {
#ifdef ORBIT_TEST
    const char *url = getenv("ORBIT_TEST_CATALOG_MANIFEST_URL");
    if (!url) url = getenv("ORBIT_TEST_CATALOG_URL");
    return url && !strncmp(url, "http://127.0.0.1:", 17) && !strpbrk(url, "?#") ? url : NULL;
#else
    return CATALOG_URL;
#endif
}

typedef struct {
    unsigned char *data;
    size_t size, capacity, limit;
    time_t retry;
} Buffer;

static size_t collect(char *data, size_t a, size_t b, void *context) {
    Buffer *buf = context;
    if (a && b > SIZE_MAX / a) return 0;
    size_t n = a * b;
    if (n > buf->limit - buf->size) return 0;
    if (buf->size + n > buf->capacity) {
        size_t capacity = buf->capacity ? buf->capacity * 2 : 8192;
        if (capacity < buf->size + n) capacity = buf->size + n;
        if (capacity > buf->limit) capacity = buf->limit;
        unsigned char *next = realloc(buf->data, capacity);
        if (!next) return 0;
        buf->data = next;
        buf->capacity = capacity;
    }
    if (n) memcpy(buf->data + buf->size, data, n);
    buf->size += n;
    return n;
}

static size_t headers(char *data, size_t a, size_t b, void *context) {
    Buffer *buf = context;
    if (a && b > SIZE_MAX / a) return 0;
    size_t n = a * b;
    if (n > 12 && !strncasecmp(data, "Retry-After:", 12)) {
        char value[128];
        size_t len = n - 12 < sizeof value - 1 ? n - 12 : sizeof value - 1;
        memcpy(value, data + 12, len);
        value[len] = 0;
        char *end;
        long seconds = strtol(value, &end, 10);
        while (isspace((unsigned char)*end)) end++;
        if (end == value || *end) {
            time_t now = time(NULL), date = curl_getdate(value, NULL);
            seconds = date > now ? date - now : 0;
        }
        if (seconds > 7 * 86400) seconds = 7 * 86400;
        if (seconds > buf->retry) buf->retry = seconds;
    }
    return n;
}

static int progress(void *ctx, curl_off_t a, curl_off_t b, curl_off_t c, curl_off_t d) {
    (void)ctx; (void)a; (void)b; (void)c; (void)d;
    return stopping();
}

static bool download(CURL *curl, const char *url, Buffer *buf, long *status) {
    curl_easy_setopt(curl, CURLOPT_URL, url);
    curl_easy_setopt(curl, CURLOPT_MAXFILESIZE_LARGE, (curl_off_t)buf->limit);
    curl_easy_setopt(curl, CURLOPT_WRITEDATA, buf);
    curl_easy_setopt(curl, CURLOPT_HEADERDATA, buf);
    CURLcode code = curl_easy_perform(curl);
    curl_easy_getinfo(curl, CURLINFO_RESPONSE_CODE, status);
    return code == CURLE_OK && *status == 200 && buf->size;
}

static bool load_remote(char *error, size_t cap, time_t *retry) {
    const char *manifest_url = feed_url();
    char url[2048];
    const char *slash = manifest_url ? strrchr(manifest_url, '/') : NULL;
    size_t prefix = slash ? (size_t)(slash - manifest_url) + 1 : 0;
    CURL *curl = prefix && prefix + 64 < sizeof url ? curl_easy_init() : NULL;
    if (!curl) {
        copy_text(error, cap, "Could not connect to the catalogue.");
        return false;
    }
    curl_easy_setopt(curl, CURLOPT_CAINFO_BLOB, &orbit_ca_blob);
    curl_easy_setopt(curl, CURLOPT_SSL_VERIFYPEER, 1L);
    curl_easy_setopt(curl, CURLOPT_SSL_VERIFYHOST, 2L);
#ifdef ORBIT_TEST
    curl_easy_setopt(curl, CURLOPT_PROTOCOLS_STR, "http");
#else
    curl_easy_setopt(curl, CURLOPT_PROTOCOLS_STR, "https");
#endif
    curl_easy_setopt(curl, CURLOPT_FOLLOWLOCATION, 0L);
    curl_easy_setopt(curl, CURLOPT_PROXY, "");
    curl_easy_setopt(curl, CURLOPT_CONNECTTIMEOUT, 8L);
    curl_easy_setopt(curl, CURLOPT_TIMEOUT, 30L);
    curl_easy_setopt(curl, CURLOPT_NOSIGNAL, 1L);
    curl_easy_setopt(curl, CURLOPT_USERAGENT, "Orbit-Store/" ORBIT_VERSION);
    curl_easy_setopt(curl, CURLOPT_WRITEFUNCTION, collect);
    curl_easy_setopt(curl, CURLOPT_HEADERFUNCTION, headers);
    curl_easy_setopt(curl, CURLOPT_XFERINFOFUNCTION, progress);
    curl_easy_setopt(curl, CURLOPT_NOPROGRESS, 0L);

    Buffer buffers[CATALOG_ARCHIVE_FILE_COUNT] = {{.limit = CATALOG_ARCHIVE_MANIFEST_MAX}};
    CatalogArchiveFile files[CATALOG_ARCHIVE_FILE_COUNT];
    CatalogArchiveManifest manifest;
    CatalogArchive *decoded = NULL;
    bool ok = false;
    long status = 0;
    if (!download(curl, manifest_url, &buffers[0], &status)) goto fetch_failed;
    files[0] = (CatalogArchiveFile){buffers[0].data, buffers[0].size};
    if (!catalog_archive_manifest(files[0], &manifest)) goto invalid;
    pthread_mutex_lock(&orbit.mutex);
    unsigned current = orbit.catalog_revision;
    ok = catalog_archive_matches_locked(&manifest);
    pthread_mutex_unlock(&orbit.mutex);
    if (ok) goto done;
    if (manifest.revision <= current) {
        copy_text(error, cap, manifest.revision < current ? "The server returned an older catalogue revision." :
                  "The server changed the catalogue without advancing its revision.");
        goto done;
    }

    for (size_t i = 1; i < CATALOG_ARCHIVE_FILE_COUNT; i++) {
        snprintf(url, sizeof url, "%.*s%s", (int)prefix, manifest_url, catalog_archive_filenames[i]);
        buffers[i].limit = manifest.files[i - 1].size;
        status = 0;
        if (!download(curl, url, &buffers[i], &status)) goto fetch_failed;
        files[i] = (CatalogArchiveFile){buffers[i].data, buffers[i].size};
    }
    decoded = catalog_archive_decode(files, &manifest);
    if (!decoded) goto invalid;
    pthread_mutex_lock(&orbit.mutex);
    int state_error = (orbit.stop || refresh.stop) ? -1 : orbit.job_count ? state_save_locked() : 0;
    pthread_mutex_unlock(&orbit.mutex);
    if (state_error || save_cache(files)) {
        copy_text(error, cap, "Could not save the new catalogue.");
        goto done;
    }
    publish(decoded);
    decoded = NULL;
    ok = true;
    goto done;

fetch_failed:
    snprintf(error, cap, "Could not download the catalogue (HTTP %ld).", status);
    goto done;
invalid:
    copy_text(error, cap, "The catalogue files are invalid or belong to different revisions.");
done:
    for (size_t i = 0; i < CATALOG_ARCHIVE_FILE_COUNT; i++) {
        if (buffers[i].retry > *retry) *retry = buffers[i].retry;
        free(buffers[i].data);
    }
    catalog_archive_free(decoded);
    curl_easy_cleanup(curl);
    return ok;
}

static void check(void) {
    char error[256] = {0};
    time_t retry = 0;
    bool ok = load_remote(error, sizeof error, &retry);
    pthread_mutex_lock(&orbit.mutex);
    refresh.checked = time(NULL);
    if (ok) refresh.failures = 0;
    else if (refresh.failures < 9) refresh.failures++;
    time_t delay = ok ? CHECK_INTERVAL : RETRY_MIN << (refresh.failures - 1);
    if (retry > delay) delay = retry;
    refresh.next_check = refresh.checked + delay;
    refresh.check_after = refresh.checked + (retry > REFRESH_COOLDOWN ? retry : REFRESH_COOLDOWN);
#ifdef ORBIT_TEST
    if (getenv("ORBIT_TEST_CATALOG_NO_COOLDOWN")) refresh.check_after = 0;
#endif
    copy_text(refresh.error, sizeof refresh.error, error);
    refresh.busy = false;
    pthread_mutex_unlock(&orbit.mutex);
}

static void *worker(void *unused) {
    (void)unused;
    pthread_mutex_lock(&orbit.mutex);
    while (!refresh.stop) {
        time_t now = time(NULL);
        if (refresh.pending || now >= refresh.next_check) {
            refresh.pending = false;
            refresh.busy = true;
            pthread_mutex_unlock(&orbit.mutex);
            check();
            pthread_mutex_lock(&orbit.mutex);
        } else {
            struct timespec deadline = {.tv_sec = refresh.next_check};
            pthread_cond_timedwait(&refresh.changed, &orbit.mutex, &deadline);
        }
    }
    pthread_mutex_unlock(&orbit.mutex);
    return NULL;
}

int catalog_start(void) {
    if (!feed_url()) return 0;
    pthread_attr_t attr;
    if (pthread_attr_init(&attr)) return -1;
    int rc = pthread_attr_setstacksize(&attr, ORBIT_THREAD_STACK);
    pthread_mutex_lock(&orbit.mutex);
    if (!rc) rc = pthread_create(&refresh.thread, &attr, worker, NULL);
    refresh.started = rc == 0;
    pthread_mutex_unlock(&orbit.mutex);
    pthread_attr_destroy(&attr);
    return rc ? -1 : 0;
}

void catalog_stop(void) {
    pthread_mutex_lock(&orbit.mutex);
    bool started = refresh.started;
    refresh.stop = true;
    pthread_cond_signal(&refresh.changed);
    pthread_mutex_unlock(&orbit.mutex);
    if (started) pthread_join(refresh.thread, NULL);
    pthread_mutex_lock(&orbit.mutex);
    CatalogArchive *old = catalog_archive_replace_locked(NULL);
    pthread_mutex_unlock(&orbit.mutex);
    catalog_archive_free(old);
}

cJSON *catalog_status(void) {
    cJSON *o = cJSON_CreateObject();
    pthread_mutex_lock(&orbit.mutex);
    cJSON_AddBoolToObject(o, "available", refresh.started);
    cJSON_AddBoolToObject(o, "busy", refresh.busy || refresh.pending);
    cJSON_AddBoolToObject(o, "cached", refresh.cached);
    cJSON_AddNumberToObject(o, "revision", orbit.catalog_revision);
    cJSON_AddNumberToObject(o, "feedVersion", orbit.catalog_revision ? 1 : 0);
    cJSON_AddNumberToObject(o, "gameCount", (double)catalog_archive_count_locked(false));
    cJSON_AddNumberToObject(o, "addonCount", (double)catalog_archive_count_locked(true));
    cJSON_AddNumberToObject(o, "checkedAt", (double)refresh.checked);
    cJSON_AddNumberToObject(o, "updatedAt", (double)refresh.updated);
    cJSON_AddNumberToObject(o, "checkAfter", (double)refresh.check_after);
    cJSON_AddNumberToObject(o, "nextCheck", (double)refresh.next_check);
    cJSON_AddStringToObject(o, "error", refresh.error);
    pthread_mutex_unlock(&orbit.mutex);
    return o;
}

int catalog_refresh(char *error, size_t cap) {
    int code = 202;
    pthread_mutex_lock(&orbit.mutex);
    if (!refresh.started || refresh.stop || orbit.stop) {
        code = 409; copy_text(error, cap, "Catalogue refresh is unavailable.");
    } else if (refresh.busy || refresh.pending) {
        code = 409; copy_text(error, cap, "The catalogue is already refreshing.");
    } else if (time(NULL) < refresh.check_after) {
        code = 429; copy_text(error, cap, "Please wait before refreshing the catalogue again.");
    } else {
        refresh.pending = true;
        refresh.error[0] = 0;
        pthread_cond_signal(&refresh.changed);
    }
    pthread_mutex_unlock(&orbit.mutex);
    return code;
}
