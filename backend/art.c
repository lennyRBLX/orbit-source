/* Artwork and game versions for the browser and native TV app. Workers
 * transfer a bounded result to one polling request, then release the slot. */
#include "trust_store.h"
#include "launcher.h"
#include "orbit.h"
#include "catalog_view.h"
#include "catalog_archive.h"
#include "provider_network.h"
#include "remote_sources.h"
#include <curl/curl.h>
#include <openssl/sha.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>
#include <time.h>

#define ART_ENTRIES 256
#define ART_WORKERS 2
#define ART_URLS 3
#define ART_QUEUE 64
#define ART_MAX_BYTES (12 * 1024 * 1024)
#define ART_BUDGET (32 * 1024 * 1024)
#define ART_KEY (SHA256_DIGEST_LENGTH * 2 + 1)
#define ART_LIVE_HANDOFF_SECONDS 10

typedef enum { ART_EMPTY, ART_PENDING, ART_READY, ART_FAILED } ArtState;
typedef enum { ART_BROWSER, ART_NATIVE, ART_NATIVE_FALLBACK, ART_VERSION } ArtRequest;
typedef struct {
    char key[ART_KEY];
    char *urls; /* Packed NUL-terminated strings, owned by the queue until dispatch. */
    size_t count;
    ArtRequest request;
    ArtState state;
    unsigned char *data;
    size_t size;
    char mime[16];
    time_t polled, finished;
} ArtEntry;
static struct {
    pthread_mutex_t mutex;
    pthread_cond_t changed;
    pthread_t threads[ART_WORKERS];
    size_t started;
    bool stop;
    ArtEntry entries[ART_ENTRIES];
    char queue[ART_QUEUE][ART_KEY];
    size_t queued;
    size_t bytes, sending;
} art = {.mutex = PTHREAD_MUTEX_INITIALIZER, .changed = PTHREAD_COND_INITIALIZER};

typedef struct {
    unsigned char *data;
    size_t size;
} Buffer;

typedef struct {
    size_t size;
    unsigned char bytes[];
} ArtBody;

static ArtBody *body_header(unsigned char *data) {
    return (ArtBody *)(void *)(data - offsetof(ArtBody, bytes));
}

static unsigned char *body_resize(unsigned char *data, size_t size) {
    ArtBody *body = realloc(data ? body_header(data) : NULL, sizeof *body + size);
    if (!body) return NULL;
    body->size = size;
    return body->bytes;
}

static void body_free(unsigned char *data) {
    if (data) free(body_header(data));
}

void art_response_free(void *data) {
    if (!data) return;
    ArtBody *body = body_header(data);
    pthread_mutex_lock(&art.mutex);
    art.sending -= body->size;
    pthread_mutex_unlock(&art.mutex);
    free(body);
}

/* Every artwork URL in the catalogue and add-ons, sorted, so the browser
 * proxy's check is a binary search instead of a scan of every entry for each
 * cover (issue 185). The strings belong to the curated and bundled catalogues:
 * read only with orbit.mutex held, rebuilt after the catalogue is replaced. */
static struct {
    const char **urls;
    size_t count;
    unsigned long generation;
    bool built;
} listed;

static int compare_url(const void *a, const void *b) {
    return strcmp(*(const char *const *)a, *(const char *const *)b);
}

static bool listed_ready_locked(void) {
    const unsigned long generation = catalog_generation_locked();
    if (listed.built && listed.generation == generation) return true;
    static const char *fields[] = {"cover", "coverFallback", "hero", "heroFallback", "thumbnail"};
    const size_t field_count = sizeof fields / sizeof fields[0];
    const cJSON *catalogues[] = {orbit.catalog, orbit.addons};
    size_t capacity = 0;
    for (size_t i = 0; i < sizeof catalogues / sizeof *catalogues; i++)
        capacity += field_count * (size_t)cJSON_GetArraySize(catalogues[i]);
    const char **urls = malloc((capacity ? capacity : 1) * sizeof *urls);
    if (!urls) return false;
    size_t count = 0;
    for (size_t group = 0; group < sizeof catalogues / sizeof *catalogues; group++) {
        const cJSON *entry;
        cJSON_ArrayForEach(entry, catalogues[group])
            for (size_t i = 0; i < field_count && count < capacity; i++) {
                const char *url = json_text(entry, fields[i]);
                if (*url) urls[count++] = url;
            }
    }
    qsort(urls, count, sizeof *urls, compare_url);
    free(listed.urls);
    listed.urls = urls;
    listed.count = count;
    listed.generation = generation;
    listed.built = true;
    return true;
}

static bool art_identifier(const char *id) {
    size_t n = id ? strlen(id) : 0;
    if (!n || n >= sizeof ((Release *)0)->game_id)
        return false;
    for (const char *p = id; *p; p++)
        if (!((*p >= 'a' && *p <= 'z') || (*p >= 'A' && *p <= 'Z') || (*p >= '0' && *p <= '9') ||
              *p == '-' || *p == '_' || *p == '.'))
            return false;
    return strcmp(id, ".") && strcmp(id, "..");
}

/* The image format from its first bytes; the server's Content-Type is not trusted. */
static const char *sniff(const unsigned char *d, size_t n, bool browser) {
    if (n >= 12 && !memcmp(d, "RIFF", 4) && !memcmp(d + 8, "WEBP", 4))
        return "image/webp";
    if (n >= 8 && !memcmp(d, "\x89PNG\r\n\x1a\n", 8))
        return "image/png";
    if (n >= 3 && d[0] == 0xFF && d[1] == 0xD8 && d[2] == 0xFF)
        return "image/jpeg";
    if (browser && n >= 6 && (!memcmp(d, "GIF87a", 6) || !memcmp(d, "GIF89a", 6))) return "image/gif";
    if (browser && n >= 16 && !memcmp(d + 4, "ftyp", 4)) {
        size_t box = ((size_t)d[0] << 24) | ((size_t)d[1] << 16) | ((size_t)d[2] << 8) | d[3];
        if (box >= 16 && box <= n) {
            if (!memcmp(d + 8, "avif", 4) || !memcmp(d + 8, "avis", 4)) return "image/avif";
            for (size_t i = 16; i + 4 <= box && i < 128; i += 4)
                if (!memcmp(d + i, "avif", 4) || !memcmp(d + i, "avis", 4)) return "image/avif";
        }
    }
    return NULL;
}

/* Only the service can create a lookup key. It is shared by both image roles
 * when they resolve to the same patch icon. */
static bool missing_artwork(const Release *r, const cJSON *entry,
                            const char *kind, char *out, size_t cap) {
    const char *term = remote_patch_artwork_term(r);
    if (!*term || !strcmp(kind, "hero")) return false;
    if (!strcmp(kind, "thumbnail")) {
        const char *prefix = !strcmp(r->platform, "ps5") ?
            "https://cdn.prosperopatches.com/titles/" : "https://cdn.orbispatches.com/titles/";
        const char *fields[] = {"hero", "cover"};
        for (size_t i = 0; i < 2; i++) {
            const char *url = json_text(entry, fields[i]);
            if (!strncmp(url, prefix, strlen(prefix)) && strlen(url) < cap) {
                copy_text(out, cap, url);
                return true;
            }
        }
    }
    int n = snprintf(out, cap, "patch:%s:%s", r->platform, term);
    return n > 0 && (size_t)n < cap;
}

static bool add_url(char out[2][2048], size_t *count, const char *url) {
    if (*count == 2 || strncmp(url, "https://", 8) || strlen(url) >= sizeof out[0] ||
        (*count && !strcmp(out[0], url)) || !remote_https_url(url)) return false;
    copy_text(out[*count], sizeof out[0], url);
    (*count)++;
    return true;
}

/* Up to two catalogue candidates in preference order, or -1 for an unknown game. */
static int urls_for(const char *game_id, const char *kind, char out[2][2048], char title_id[16]) {
    size_t count = 0;
    pthread_mutex_lock(&orbit.mutex);
    const cJSON *game = catalog_archive_game_locked(game_id);
    if (game) {
        const cJSON *ids = cJSON_GetObjectItemCaseSensitive(game, "titleIds");
        const cJSON *id = cJSON_GetArrayItem(ids, 0);
        if (cJSON_IsString(id)) copy_text(title_id, 16, id->valuestring);
        if (!strcmp(kind, "cover")) {
            add_url(out, &count, json_text(game, "iconUrl"));
            add_url(out, &count, json_text(game, "iconFallbackUrl"));
        } else {
            const cJSON *thumbnail;
            cJSON_ArrayForEach(thumbnail, cJSON_GetObjectItemCaseSensitive(game, "thumbnailUrls")) {
                if (cJSON_IsString(thumbnail)) add_url(out, &count, thumbnail->valuestring);
                if (count == 2) break;
            }
        }
        pthread_mutex_unlock(&orbit.mutex);
        return (int)count;
    }
    const cJSON *entry = NULL;
    const Release *release = NULL;
    for (unsigned group = 0; group < 2 && !entry; group++) {
        const cJSON *row;
        cJSON_ArrayForEach(row, (group ? orbit.addons : orbit.catalog)) {
            if (!strcmp(json_text(row, "gameId"), game_id) &&
                source_enabled_locked(release_find(json_text(row, "id")))) {
                entry = row;
                release = release_find(json_text(row, "id"));
                break;
            }
        }
    }
    if (!entry && !strncmp(game_id, "rs-", 3)) {
        for (size_t i = 0; i < orbit.remote_release_count; i++) {
            const Release *r = &orbit.remote_releases[i];
            if (!strcmp(game_id, r->game_id) && source_enabled_locked(r) && remote_link_listed_locked(r)) {
                release = r;
                break;
            }
        }
    }
    if (!entry && !release) {
        pthread_mutex_unlock(&orbit.mutex);
        return -1;
    }
    copy_text(title_id, 16, release ? release->title_id : json_text(entry, "titleId"));
    const char *keys[4];
    size_t nkeys = 0;
    if (!strcmp(kind, "cover")) {
        keys[nkeys++] = "cover";
        keys[nkeys++] = "coverFallback";
    } else {
        bool wide = !entry || !strcmp(json_text(entry, "artworkLayout"), "wide");
        bool thumbnail = !strcmp(kind, "thumbnail");
        if (thumbnail) keys[nkeys++] = "thumbnail";
        if (wide) keys[nkeys++] = "hero";
        keys[nkeys++] = "heroFallback";
        if (thumbnail) keys[nkeys++] = "cover";
    }
    for (size_t i = 0; i < nkeys && count < 2; i++) {
        const char *url = json_text(entry, keys[i]);
        if (!*url && !i && missing_artwork(release, entry, kind, out[count], sizeof out[0])) count++;
        else add_url(out, &count, url);
    }
    pthread_mutex_unlock(&orbit.mutex);
    return (int)count;
}

static size_t collect(char *data, size_t a, size_t b, void *context) {
    Buffer *buf = context;
    if (a && b > SIZE_MAX / a)
        return 0;
    size_t n = a * b;
    if (n > ART_MAX_BYTES - buf->size)
        return 0;
    unsigned char *next = body_resize(buf->data, buf->size + n);
    if (!next)
        return 0;
    buf->data = next;
    memcpy(next + buf->size, data, n);
    buf->size += n;
    return n;
}

static time_t art_time(void) {
    struct timespec now;
    return clock_gettime(CLOCK_MONOTONIC, &now) ? time(NULL) : now.tv_sec;
}

static ArtEntry *find(const char *key);

static int stopping(void *ctx, curl_off_t a, curl_off_t b, curl_off_t c, curl_off_t d) {
    (void)a;
    (void)b;
    (void)c;
    (void)d;
    pthread_mutex_lock(&art.mutex);
    ArtEntry *entry = find(ctx);
    bool stop = art.stop || !entry || art_time() - entry->polled >= ART_LIVE_HANDOFF_SECONDS;
    pthread_mutex_unlock(&art.mutex);
    return stop;
}

/* This CDN supports width variants. Other hosts (including PlayStation's
 * preset-based gmedia service) keep their original URLs. Ask for fewer source
 * pixels before the native PNG/JPEG decoder allocates its full-size buffer. */
static void sized_url(const char *source, const char *kind, char *out, size_t cap) {
    static const char prefix[] = "https://image.api.playstation.com/";
    copy_text(out, cap, source);
    if (strncasecmp(source, prefix, sizeof prefix - 1)) return;
    const char *fragment = strchr(source, '#');
    const char *end = fragment ? fragment : source + strlen(source);
    const char *query = strchr(source, '?');
    if (query && query >= end) query = NULL;
    unsigned width = !strcmp(kind, "hero") ? 1920 : !strcmp(kind, "thumbnail") ? 640 : 600;
    char resized[2300];
    size_t used = (size_t)((query ? query : end) - source);
    if (used >= sizeof resized) return;
    memcpy(resized, source, used);
    bool has_query = false;
    for (const char *part = query ? query + 1 : end; part < end;) {
        const char *next = memchr(part, '&', (size_t)(end - part));
        if (!next) next = end;
        const char *equal = memchr(part, '=', (size_t)(next - part));
        int key_length = 0;
        char *key = curl_easy_unescape(NULL, part, (int)((equal ? equal : next) - part), &key_length);
        bool is_width = key && key_length == 1 && key[0] == 'w';
        curl_free(key);
        if (is_width && equal) {
            int length = 0;
            char *value = curl_easy_unescape(NULL, equal + 1, (int)(next - equal - 1), &length);
            unsigned candidate = 0;
            bool valid = value && length > 0;
            for (int i = 0; valid && i < length; i++) {
                if (value[i] < '0' || value[i] > '9' || candidate > 1000000u) valid = false;
                else candidate = candidate * 10u + (unsigned)(value[i] - '0');
            }
            if (valid && candidate && candidate < width) width = candidate;
            curl_free(value);
        } else if (!is_width && next > part) {
            size_t length = (size_t)(next - part);
            if (used + length + 1 >= sizeof resized) return;
            resized[used++] = has_query ? '&' : '?';
            memcpy(resized + used, part, length); used += length;
            has_query = true;
        }
        part = next < end ? next + 1 : end;
    }
    int added = snprintf(resized + used, sizeof resized - used, "%cw=%u%s",
                         has_query ? '&' : '?', width, fragment ? fragment : "");
    if (added < 0 || (size_t)added >= sizeof resized - used || used + (size_t)added >= cap) return;
    copy_text(out, cap, resized);
}

/* Fetches one URL. In test builds ORBIT_TEST_ART_ORIGIN replaces the scheme
 * and host with a loopback fixture, keeping the path. */
static bool fetch(const char *source, Buffer *buf, const char **mime, bool browser, char *key) {
    char url[2300];
    const char *protocols = "https";
    bool patch = !strncmp(source, "patch:", 6);
    bool local_icon = !strncmp(source, "http://127.0.0.1:", sizeof "http://127.0.0.1:" - 1);
    if (local_icon) protocols = "http";
    if (patch) {
        if (!remote_patch_icon(source + 10, !strncmp(source + 6, "ps5:", 4), url, sizeof url)) return false;
    } else copy_text(url, sizeof url, source);
#ifdef ORBIT_TEST
    const char *origin = getenv("ORBIT_TEST_ART_ORIGIN");
    if (!local_icon && origin && *origin) {
        char sized[2300];
        copy_text(sized, sizeof sized, url);
        const char *path = strchr(sized + 8, '/');
        snprintf(url, sizeof url, "%s%s", origin, path ? path : "/");
        protocols = "http";
    }
#endif
    CURL *curl = curl_easy_init();
    if (!curl)
        return false;
    curl_easy_setopt(curl, CURLOPT_URL, url);
    curl_easy_setopt(curl, CURLOPT_CAINFO_BLOB, &orbit_ca_blob);
    curl_easy_setopt(curl, CURLOPT_SSL_VERIFYPEER, 1L);
    curl_easy_setopt(curl, CURLOPT_SSL_VERIFYHOST, 2L);
    curl_easy_setopt(curl, CURLOPT_PROTOCOLS_STR, protocols);
    curl_easy_setopt(curl, CURLOPT_REDIR_PROTOCOLS_STR, protocols);
    curl_easy_setopt(curl, CURLOPT_PROXY, "");
    curl_easy_setopt(curl, CURLOPT_DISALLOW_USERNAME_IN_URL, 1L);
    if (!local_icon) curl_easy_setopt(curl, CURLOPT_OPENSOCKETFUNCTION, provider_open_socket);
    curl_easy_setopt(curl, CURLOPT_FOLLOWLOCATION, patch || local_icon ? 0L : 1L);
    curl_easy_setopt(curl, CURLOPT_MAXREDIRS, 3L);
    curl_easy_setopt(curl, CURLOPT_MAXFILESIZE_LARGE, (curl_off_t)ART_MAX_BYTES);
    curl_easy_setopt(curl, CURLOPT_CONNECTTIMEOUT, local_icon ? 1L : 8L);
    curl_easy_setopt(curl, CURLOPT_TIMEOUT, local_icon ? 3L : 25L);
    curl_easy_setopt(curl, CURLOPT_NOSIGNAL, 1L);
    curl_easy_setopt(curl, CURLOPT_USERAGENT, "Orbit-Store/" ORBIT_VERSION);
    curl_easy_setopt(curl, CURLOPT_WRITEFUNCTION, collect);
    curl_easy_setopt(curl, CURLOPT_WRITEDATA, buf);
    curl_easy_setopt(curl, CURLOPT_XFERINFOFUNCTION, stopping);
    curl_easy_setopt(curl, CURLOPT_XFERINFODATA, key);
    curl_easy_setopt(curl, CURLOPT_NOPROGRESS, 0L);
    CURLcode code = curl_easy_perform(curl);
    long status = 0;
    curl_easy_getinfo(curl, CURLINFO_RESPONSE_CODE, &status);
    curl_easy_cleanup(curl);
    *mime = code == CURLE_OK && status == 200 ? sniff(buf->data, buf->size, browser) : NULL;
    return *mime != NULL;
}

static ArtEntry *find(const char *key) {
    for (size_t i = 0; i < ART_ENTRIES; i++)
        if (art.entries[i].state != ART_EMPTY && !strcmp(art.entries[i].key, key))
            return &art.entries[i];
    return NULL;
}

static void clear_locked(ArtEntry *entry) {
    if (entry->state == ART_READY) art.bytes -= entry->size;
    free(entry->urls);
    body_free(entry->data);
    memset(entry, 0, sizeof *entry);
}

static void expire_handoffs_locked(time_t now) {
    for (size_t i = 0; i < ART_ENTRIES; i++) {
        ArtEntry *entry = &art.entries[i];
        if ((entry->state == ART_READY || entry->state == ART_FAILED) &&
            now - entry->finished >= ART_LIVE_HANDOFF_SECONDS) clear_locked(entry);
    }
}

/* Pending queue entries with no polling client never reach the network. */
static void prune_queue_locked(time_t now) {
    size_t kept = 0;
    for (size_t i = 0; i < art.queued; i++) {
        ArtEntry *entry = find(art.queue[i]);
        if (!entry) continue;
        if (now - entry->polled >= ART_LIVE_HANDOFF_SECONDS) clear_locked(entry);
        else {
            if (kept != i) memcpy(art.queue[kept], art.queue[i], ART_KEY);
            kept++;
        }
    }
    art.queued = kept;
}

/* Discard the oldest unclaimed responses if they exceed the write budget. */
static void trim_locked(void) {
    while (art.bytes + art.sending > ART_BUDGET) {
        ArtEntry *oldest = NULL;
        for (size_t i = 0; i < ART_ENTRIES; i++) {
            ArtEntry *e = &art.entries[i];
            if (e->state == ART_READY && (!oldest || e->finished < oldest->finished))
                oldest = e;
        }
        if (!oldest)
            return;
        clear_locked(oldest);
    }
}

static void *worker(void *unused) {
    (void)unused;
    pthread_mutex_lock(&art.mutex);
    while (!art.stop) {
        time_t now = art_time();
        expire_handoffs_locked(now);
        prune_queue_locked(now);
        if (!art.queued) {
            struct timespec deadline = {.tv_sec = time(NULL) + ART_LIVE_HANDOFF_SECONDS};
            pthread_cond_timedwait(&art.changed, &art.mutex, &deadline);
            continue;
        }
        char key[ART_KEY];
        copy_text(key, sizeof key, art.queue[0]);
        memmove(art.queue[0], art.queue[1], (art.queued - 1) * ART_KEY);
        art.queued--;
        ArtEntry *pending = find(key);
        char *urls = pending ? pending->urls : NULL;
        size_t count = pending ? pending->count : 0;
        ArtRequest request = pending ? pending->request : ART_NATIVE;
        if (pending) pending->urls = NULL;
        pthread_mutex_unlock(&art.mutex);

        Buffer buf = {0};
        const char *mime = NULL;
        if (count && request == ART_VERSION) {
            char version[32];
            if (remote_patch_latest_version(urls, !strncmp(urls, "PPSA", 4), version)) {
                buf.size = strlen(version) + 1;
                buf.data = body_resize(NULL, buf.size);
                if (buf.data) {
                    memcpy(buf.data, version, buf.size);
                    mime = "text/plain";
                }
            }
        } else {
            bool browser = request == ART_BROWSER;
            const char *url = urls;
            for (size_t i = 0; i < count && !mime; i++) {
                body_free(buf.data);
                buf = (Buffer){0};
                if (stopping(key, 0, 0, 0, 0)) break;
                fetch(url, &buf, &mime, browser, key);
                url += strlen(url) + 1;
            }
            if (!mime && request == ART_NATIVE_FALLBACK && !stopping(key, 0, 0, 0, 0)) {
                body_free(buf.data);
                buf.size = sizeof launcher_icon;
                buf.data = body_resize(NULL, buf.size);
                if (buf.data) {
                    memcpy(buf.data, launcher_icon, buf.size);
                    mime = "image/png";
                }
            }
        }

        free(urls);
        pthread_mutex_lock(&art.mutex);
        ArtEntry *e = find(key);
        if (!e || e->state != ART_PENDING || art.stop ||
            art_time() - e->polled >= ART_LIVE_HANDOFF_SECONDS) {
            body_free(buf.data);
            if (e && e->state == ART_PENDING) clear_locked(e);
            continue;
        }
        e->finished = art_time();
        if (mime) {
            e->state = ART_READY;
            e->data = buf.data;
            e->size = buf.size;
            copy_text(e->mime, sizeof e->mime, mime);
            art.bytes += buf.size;
            trim_locked();
        } else {
            body_free(buf.data);
            e->state = ART_FAILED;
        }
    }
    pthread_mutex_unlock(&art.mutex);
    return NULL;
}

static int request_art(char urls[ART_URLS][2300], size_t count, ArtRequest request, const char *scope,
                       const char *request_id, unsigned char **data, size_t *size, char *mime, size_t mime_cap) {
    *data = NULL;
    *size = 0;
    if (request_id && (strlen(request_id) > 48 ||
        request_id[strspn(request_id, "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_")])) return 404;
    char identity[ART_URLS * sizeof urls[0] + 192], key[ART_KEY];
    int length = snprintf(identity, sizeof identity, "%d\n%s\n%s\n%s\n%s\n%s", request, scope,
                          request_id ? request_id : "", urls[0], urls[1], urls[2]);
    unsigned char hash[SHA256_DIGEST_LENGTH];
    if (length < 0 || (size_t)length >= sizeof identity ||
        !SHA256((const unsigned char *)identity, (size_t)length, hash)) return 503;
    for (size_t i = 0; i < sizeof hash; i++) snprintf(key + 2 * i, 3, "%02x", hash[i]);
    time_t now = art_time();
    int code = 202;
    pthread_mutex_lock(&art.mutex);
    if (art.stop) { pthread_mutex_unlock(&art.mutex); return 503; }
    expire_handoffs_locked(now);
    if (art.queued == ART_QUEUE) prune_queue_locked(now);
    ArtEntry *e = find(key);
    if (e && e->state == ART_READY) {
        *data = e->data;
        *size = e->size;
        copy_text(mime, mime_cap, e->mime);
        e->data = NULL;
        art.sending += *size;
        clear_locked(e);
        code = 200;
    } else if (e && e->state == ART_PENDING) {
        e->polled = now;
        code = 202;
    } else if (e && e->state == ART_FAILED) {
        clear_locked(e);
        code = 502;
    } else if (!art.started || art.queued == ART_QUEUE) {
        code = 503;
    } else {
        /* A free slot, else the least recently used finished one. */
        for (size_t i = 0; i < ART_ENTRIES && !e; i++)
            if (art.entries[i].state == ART_EMPTY)
                e = &art.entries[i];
        for (size_t i = 0; i < ART_ENTRIES && (!e || e->state != ART_EMPTY); i++) {
            ArtEntry *c = &art.entries[i];
            if (c->state != ART_PENDING && (!e || c->finished < e->finished))
                e = c;
        }
        size_t bytes = 0;
        for (size_t i = 0; i < count; i++) bytes += strlen(urls[i]) + 1;
        char *packed = e && bytes ? malloc(bytes) : NULL;
        if (!e || (bytes && !packed)) {
            code = 503;
        } else {
            clear_locked(e);
            copy_text(e->key, sizeof e->key, key);
            e->urls = packed;
            for (size_t i = 0; i < count; i++) {
                size_t length = strlen(urls[i]) + 1;
                memcpy(packed, urls[i], length);
                packed += length;
            }
            e->count = count;
            e->request = request;
            e->state = ART_PENDING;
            e->polled = now;
            copy_text(art.queue[art.queued++], ART_KEY, key);
            pthread_cond_signal(&art.changed);
        }
    }
    pthread_mutex_unlock(&art.mutex);
    return code;
}

static bool valid_kind(const char *kind) {
    return kind && (!strcmp(kind, "cover") || !strcmp(kind, "hero") || !strcmp(kind, "thumbnail"));
}
int art_get(const char *game_id, const char *kind, bool catalogue_only, const char *request_id,
            unsigned char **data, size_t *size, char *mime, size_t mime_cap) {
    *data = NULL; *size = 0;
    if (!art_identifier(game_id) || !kind) return 404;
    char urls[ART_URLS][2300] = {{0}}, title_id[16] = "";
    if (!strcmp(kind, "icon")) {
        if (!library_icon_url(game_id, urls[0], sizeof urls[0])) return 404;
        return request_art(urls, 1, ART_NATIVE, game_id, request_id, data, size, mime, mime_cap);
    }
    if (!valid_kind(kind)) return 404;
    char source[2][2048];
    int count = urls_for(game_id, kind, source, title_id);
    if (count < 0) return 404;
    for (int i = 0; i < count; i++) sized_url(source[i], kind, urls[i], sizeof urls[i]);
    bool fallback = !catalogue_only && strcmp(kind, "hero");
    if (fallback && library_icon_url(title_id, urls[count], sizeof urls[count])) count++;
    if (!count && !fallback) return 404;
    return request_art(urls, (size_t)count, fallback ? ART_NATIVE_FALLBACK : ART_NATIVE,
                       game_id, request_id, data, size, mime, mime_cap);
}
/* Browser variants may prefer the publisher banner. Accept only exact artwork
 * URLs already supplied by our catalogue; this is never an arbitrary proxy. */
int art_get_urls(const char *source, const char *fallback, const char *kind, const char *request_id,
                 unsigned char **data, size_t *size, char *mime, size_t mime_cap) {
    *data = NULL; *size = 0;
    if (!source || !valid_kind(kind)) return 404;
    const char *input[2] = {source, fallback};
    size_t count = fallback && *fallback && strcmp(source, fallback) ? 2 : 1;
    bool known[2] = {false, false};
    pthread_mutex_lock(&orbit.mutex);
    const bool ready = listed_ready_locked();
    for (size_t i = 0; ready && i < count; i++)
        known[i] = bsearch(&input[i], listed.urls, listed.count, sizeof *listed.urls, compare_url) != NULL;
    pthread_mutex_unlock(&orbit.mutex);
    if (!ready) return 503;
    char urls[ART_URLS][2300] = {{0}};
    for (size_t i = 0; i < count; i++) {
        if (!known[i] || strncmp(input[i], "https://", 8) || strlen(input[i]) >= 2048 || !remote_https_url(input[i])) return 404;
        sized_url(input[i], kind, urls[i], sizeof urls[i]);
    }
    return request_art(urls, count, ART_BROWSER, kind, request_id, data, size, mime, mime_cap);
}

static bool version_title(const char *id, const char *prefix) {
    return strlen(id) == 9 && !strncmp(id, prefix, 4) && strspn(id + 4, "0123456789") == 5;
}

int game_version_get(const char *game_id, const char *platform, const char *release_id,
                     const char *request_id, char title_id[16], char version[32]) {
    if (!art_identifier(game_id) || !platform || (strcmp(platform, "ps4") && strcmp(platform, "ps5"))) return 404;
    const char *prefix = !strcmp(platform, "ps5") ? "PPSA" : "CUSA";
    title_id[0] = version[0] = 0;
    pthread_mutex_lock(&orbit.mutex);
    Release selected;
    const Release *release = release_id && *release_id ? release_find_into_locked(release_id, &selected) : NULL;
    bool same_game = release && !strcmp(game_id, release->game_id) && !strcmp(release->platform, platform);
    const cJSON *game = catalog_archive_game_locked(game_id);
    if (game) {
        const cJSON *id;
        cJSON_ArrayForEach(id, cJSON_GetObjectItemCaseSensitive(game, "titleIds")) {
            if (!cJSON_IsString(id) || !version_title(id->valuestring, prefix)) continue;
            if (!*title_id) copy_text(title_id, 16, id->valuestring);
            if (same_game && !strcmp(release->title_id, id->valuestring)) {
                copy_text(title_id, 16, id->valuestring);
                break;
            }
        }
    } else if (same_game && source_enabled_locked(release) && version_title(release->title_id, prefix)) {
        copy_text(title_id, 16, release->title_id);
    }
    pthread_mutex_unlock(&orbit.mutex);
    if (!*title_id) return 404;

    char urls[ART_URLS][2300] = {{0}}, mime[16];
    copy_text(urls[0], sizeof urls[0], title_id);
    unsigned char *data = NULL;
    size_t size = 0;
    int status = request_art(urls, 1, ART_VERSION, game_id, request_id, &data, &size, mime, sizeof mime);
    if (status == 200) copy_text(version, 32, (const char *)data);
    art_response_free(data);
    return status;
}

int art_start(void) {
    pthread_attr_t attr;
    if (pthread_attr_init(&attr))
        return -1;
    int rc = pthread_attr_setstacksize(&attr, ORBIT_THREAD_STACK);
    pthread_mutex_lock(&art.mutex);
    art.stop = false;
    for (size_t i = 0; !rc && i < ART_WORKERS; i++) {
        rc = pthread_create(&art.threads[i], &attr, worker, NULL);
        if (!rc)
            art.started++;
    }
    pthread_mutex_unlock(&art.mutex);
    pthread_attr_destroy(&attr);
    return rc ? -1 : 0;
}

void art_stop(void) {
    pthread_mutex_lock(&art.mutex);
    size_t started = art.started;
    art.stop = true;
    art.started = 0;
    pthread_cond_broadcast(&art.changed);
    pthread_mutex_unlock(&art.mutex);
    for (size_t i = 0; i < started; i++)
        pthread_join(art.threads[i], NULL);
    pthread_mutex_lock(&art.mutex);
    for (size_t i = 0; i < ART_ENTRIES; i++) clear_locked(&art.entries[i]);
    art.queued = 0;
    pthread_mutex_unlock(&art.mutex);
    pthread_mutex_lock(&orbit.mutex);
    free(listed.urls);
    listed.urls = NULL;
    listed.count = 0;
    listed.built = false;
    pthread_mutex_unlock(&orbit.mutex);
}
