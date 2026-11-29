#include "remote_sources.h"
#include "pspkg.h"
#include "catalog_view.h"
#include "ca.h"
#include "archive_account.h"
#include "debrid.h"
#include "provider_network.h"
#include "state_file.h"

#include <ctype.h>
#include <errno.h>
#include <fcntl.h>
#include <openssl/sha.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>
#include <sys/stat.h>
#include <unistd.h>

#define SOURCE_FILE "remote-sources-v1.json"
#define SOURCE_SCHEMA 1
#define CACHE_DIRECTORY "remote-cache"
#define STATE_LIMIT (256 * 1024)
#define BODY_LIMIT (8 * 1024 * 1024)
#define REFRESH_INTERVAL (6 * 60 * 60)
#define PSPKG_REFRESH_INTERVAL (24 * 60 * 60)
#define REFRESH_COOLDOWN_MS 60000
#define URL_LIMIT 2048
#define REMOTE_RELEASE_LIMIT 12288
#define METADATA_LIMIT 512


/* These IDs also identify cached options and persisted downloads. */
static const struct {
    const char *id, *url;
} builtin_sources[] = {
    {"dlps", "https://pegasus-dl.dev/catalogs/dlps.json"},
    {"pippo-exfat", "https://pegasus-dl.dev/catalogs/pippo.json"},
    {"pfs", "https://pegasus-dl.dev/catalogs/pfs.json"},
    {"evox-coreos", "https://raw.githubusercontent.com/nexgen999/evoX-CoreOS/refs/heads/main/json/pegasus-dl/catalog.json"},
    {"zer0", "https://pegasus-dl.dev/catalogs/zer0.json"},
    {PADRINO_SOURCE, "https://github.com/B4ckd0orl/Padrino-Store"},
    {PSPKG_PS5_SOURCE, "https://pspkg.com/ps5/"},
    {PSPKG_PS4_SOURCE, "https://pspkg.com/ps4/"},
};
enum { SOURCE_COUNT = sizeof builtin_sources / sizeof *builtin_sources };

typedef struct {
    char id[25], url[URL_LIMIT + 1], etag[256], cache_hash[65];
    const char *error;
    time_t fetched;
    size_t entries, skipped, discovered;
    bool truncated;
} RemoteSource;

static struct {
    RemoteSource sources[SOURCE_COUNT];
    unsigned long generation, data_generation;
    int cache_fd;
    pthread_t thread;
    pthread_cond_t changed;
    bool empty_pending, busy, started;
    time_t next;
    int64_t empty_after;
} remote = {.cache_fd = -1, .changed = PTHREAD_COND_INITIALIZER};

enum MetadataState { META_EMPTY, META_QUEUED, META_LOADING, META_DONE };
typedef struct {
    char id[24];
    enum MetadataState state;
    unsigned sequence;
    time_t expires;
    RemoteFileMetadata file;
    int64_t mirror_size; /* Last usable provider size, retained across temporary failures. */
    cJSON *public_links;
    enum MetadataState torbox_state;
    unsigned torbox_revision;
    time_t torbox_retry_at;
    bool torbox_cached;
    int64_t torbox_size;
} MetadataRequest;

static struct {
    pthread_cond_t changed;
    pthread_t threads[2];
    size_t count;
    unsigned sequence;
    time_t next_missing_expiry;
    MetadataRequest requests[METADATA_LIMIT];
} metadata = {.changed = PTHREAD_COND_INITIALIZER};

static MetadataRequest *metadata_request_locked(const char *id, time_t now);
static const MetadataRequest *torbox_metadata_locked(const Release *r);
static bool provider_unsupported_locked(const Release *r);
static MetadataRequest *cached_metadata_locked(const char *id, time_t now);

typedef struct {
    char title_id[sizeof ((Release *)0)->title_id];
    unsigned long generation, used;
    Release *rows;
    size_t count;
} TitleOptions;

static TitleOptions title_options[4];
static unsigned long title_usage;

Release *remote_title_find_locked(const char *id) {
    for (size_t slot = 0; slot < sizeof title_options / sizeof *title_options; slot++) {
        const TitleOptions *options = &title_options[slot];
        if (options->generation != remote.data_generation) continue;
        for (size_t i = 0; i < options->count; i++)
            if (!strcmp(options->rows[i].id, id)) return &options->rows[i];
    }
    return NULL;
}

static const char *const errors[] = {
    "", "network", "http", "too-large", "invalid-catalogue", "invalid-entries", "storage", "limit",
};

static RemoteSource *find(const char *id) {
    if (!*id) return NULL;
    for (size_t i = 0; i < SOURCE_COUNT; i++)
        if (!strcmp(remote.sources[i].id, id)) return &remote.sources[i];
    return NULL;
}

static bool pspkg_source(const char *id) {
    return !strcmp(id, PSPKG_PS5_SOURCE) || !strcmp(id, PSPKG_PS4_SOURCE);
}

static bool refreshable(const RemoteSource *source) {
#ifdef ORBIT_TEST
    return !strncmp(source->url, "http://127.0.0.1:", 17);
#else
    return strcmp(source->id, PADRINO_SOURCE) != 0;
#endif
}

static bool needs_empty_retry(const RemoteSource *source) {
    return refreshable(source) && !pspkg_source(source->id) && !source->entries;
}

static int64_t refresh_clock(void) {
#ifdef ORBIT_REMOTE_TEST_CLOCK
    extern int64_t orbit_remote_test_clock(void);
    return orbit_remote_test_clock();
#else
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    return (int64_t)now.tv_sec * 1000 + now.tv_nsec / 1000000;
#endif
}

bool remote_source_enabled_locked(const Release *r) {
    return find(r->remote_catalog_id) != NULL;
}

const char *remote_mirror_group_locked(const Release *r) {
    return r->remote_group;
}

static const Release *mirror_route(const Release *r) {
    const Release *canonical = r->remote_alias[0] ? release_find(r->remote_alias) : NULL;
    return canonical ? canonical : r;
}

static int64_t mirror_size_locked(const Release *r) {
    if (r->size) return r->size;
    for (size_t i = 0; i < METADATA_LIMIT; i++)
        if (!strcmp(metadata.requests[i].id, r->id)) return metadata.requests[i].mirror_size;
    return 0;
}

static bool mirror_enabled(const Release *original, const Release *live, const Release *other) {
    if (live) {
        const char *group = remote_mirror_group_locked(live);
        return *group && !strcmp(group, remote_mirror_group_locked(other)) &&
               mirror_route(live) != mirror_route(other) && remote_source_enabled_locked(other);
    }
    if (!original->mirror_key[0] || strcmp(original->mirror_key, other->mirror_key) ||
        !strcmp(original->id, other->id) || !remote_source_enabled_locked(other)) return false;
    int64_t size = mirror_size_locked(original), alternate_size = mirror_size_locked(mirror_route(other));
    return !size || !alternate_size || size == alternate_size;
}

static bool next_mirror_locked(const Release *release, const char *after, Release *mirror, bool include_missing) {
    if (strcmp(release->source, "remote")) return false;
    const Release *live = release_find(release->id);
    if (live ? !*remote_mirror_group_locked(live) : !release->mirror_key[0]) return false;
    const Release *best = NULL;
    for (size_t i = 0; i < orbit.remote_release_count; i++) {
        const Release *next = &orbit.remote_releases[i];
        if (!next->remote_alias[0] && strcmp(next->id, after) > 0 &&
            (!best || strcmp(next->id, best->id) < 0) && mirror_enabled(release, live, next) &&
            (include_missing || !remote_link_missing_locked(next)))
            best = next;
    }
    for (size_t slot = 0; slot < sizeof title_options / sizeof *title_options; slot++) {
        const TitleOptions *options = &title_options[slot];
        if (options->generation != remote.data_generation ||
            strcmp(options->title_id, release->title_id)) continue;
        for (size_t i = 0; i < options->count; i++) {
            const Release *next = &options->rows[i];
            if (release_find(next->id) != next || next->remote_alias[0]) continue;
            if (strcmp(next->id, after) > 0 && (!best || strcmp(next->id, best->id) < 0) &&
                mirror_enabled(release, live, next) &&
                (include_missing || !remote_link_missing_locked(next))) best = next;
        }
    }
    if (best) *mirror = *best;
    return best != NULL;
}

bool remote_next_mirror_locked(const Release *release, const char *after, Release *mirror) {
    return next_mirror_locked(release, after, mirror, false);
}

bool remote_mirror_locked(const Release *release, const char *id, Release *mirror, bool torbox) {
    if (strcmp(release->source, "remote")) return false;
    const Release *candidate = release_find(id);
    if (!candidate || !mirror_enabled(release, release_find(release->id), candidate)) return false;
    if (!torbox && remote_link_missing_locked(mirror_route(candidate))) return false;
    *mirror = *mirror_route(candidate);
    return true;
}

static bool direct_route_locked(const Release *r) {
    return !remote_link_missing_locked(r) && !provider_unsupported_locked(r) &&
        (remote_page_pending(r) || provider_supported(r) || provider_browser_supported(r));
}

static unsigned torbox_route_rank_locked(const Release *r) {
    const MetadataRequest *cached = torbox_metadata_locked(r);
    if (cached) return debrid_size_allowed(cached->torbox_size) ? 2 : 0;
    return !remote_link_missing_locked(r) && !provider_unsupported_locked(r) && debrid_link_covered_locked(r) ? 1 : 0;
}

bool remote_direct_route_locked(const Release *r, Release *route) {
    const Release *primary = mirror_route(r);
    unsigned best = direct_route_locked(primary) ? 1 + torbox_route_rank_locked(primary) : 0;
    if (best) *route = *primary;
    Release mirror;
    char after[sizeof mirror.id] = "";
    while (best < 3 && next_mirror_locked(r, after, &mirror, false)) {
        unsigned rank = direct_route_locked(&mirror) ? 1 + torbox_route_rank_locked(&mirror) : 0;
        if (rank > best) {
            *route = mirror;
            best = rank;
        }
        copy_text(after, sizeof after, mirror.id);
    }
    return best != 0;
}

bool remote_torbox_route_locked(const Release *r, Release *route) {
    unsigned best = torbox_route_rank_locked(r);
    if (best) *route = *r;
    Release mirror;
    char after[sizeof mirror.id] = "";
    while (best < 2 && next_mirror_locked(r, after, &mirror, true)) {
        unsigned rank = torbox_route_rank_locked(&mirror);
        if (rank > best) {
            *route = mirror;
            best = rank;
        }
        copy_text(after, sizeof after, mirror.id);
    }
    return best != 0;
}

unsigned long remote_sources_generation_locked(void) { return remote.generation; }

static void invalidate_locked(void) {
    remote.generation++;
    catalog_view_invalidate_locked();
}

void remote_torbox_changed_locked(void) {
    if (metadata.next_missing_expiry) invalidate_locked();
}

enum MirrorEvidenceType {
    MIRROR_URL, MIRROR_DECLARED, MIRROR_CHECKSUM, MIRROR_EXACT_FILE, MIRROR_NAMED_SIZE, MIRROR_VERSION_SIZE,
};

typedef struct {
    enum MirrorEvidenceType type;
    Release *release;
    const char *key, *format, *compression, *selector;
    bool targeted;
    int64_t size;
    size_t index;
} MirrorEvidence;

typedef struct {
    Release *release;
    size_t parent, alias;
    const char *checksum;
    const RemoteFileMetadata *metadata;
    char version[sizeof ((Release *)0)->remote_version];
    const char *known_version;
    int64_t size;
    bool exact, shared;
} MirrorGroup;

static int compare_evidence_keys(const MirrorEvidence *a, const MirrorEvidence *b) {
    if (a->type != b->type) return (int)a->type - (int)b->type;
    int order = strcmp(a->release->title_id, b->release->title_id);
    if (!order) order = strcmp(a->release->platform, b->release->platform);
    if (!order) order = strcmp(a->key, b->key);
    if (!order && a->type == MIRROR_URL) {
        order = strcmp(a->selector, b->selector);
        if (!order) order = strcmp(a->format, b->format);
        if (!order) order = strcmp(a->compression, b->compression);
    }
    if (!order && (a->type == MIRROR_CHECKSUM || a->type == MIRROR_EXACT_FILE))
        order = strcmp(a->release->remote_edition, b->release->remote_edition);
    if (!order && a->type >= MIRROR_CHECKSUM) {
        order = strcmp(a->format, b->format);
        if (!order) order = strcmp(a->compression, b->compression);
        if (!order && a->type <= MIRROR_EXACT_FILE)
            order = strcmp(a->release->remote_region, b->release->remote_region);
        if (!order && a->size != b->size) order = a->size < b->size ? -1 : 1;
    }
    return order;
}

static int route_rank(const Release *r) {
    int format = !strcmp(r->format, "FPKG") ? 2 : strcmp(r->format, "Unknown") != 0;
    return 16 * !!r->sha256[0] + 4 * format + 2 * !!r->archive_password[0] +
           !strcmp(r->remote_catalog_id, PADRINO_SOURCE);
}

static int compare_evidence(const void *left, const void *right) {
    const MirrorEvidence *a = left, *b = right;
    int order = compare_evidence_keys(a, b);
    if (!order && a->type == MIRROR_URL) {
        order = (int)a->targeted - (int)b->targeted;
        if (!order) order = route_rank(b->release) - route_rank(a->release);
    }
    return order ? order : strcmp(a->release->id, b->release->id);
}

static size_t mirror_root(MirrorGroup *groups, size_t index) {
    while (index != groups[index].parent) {
        groups[index].parent = groups[groups[index].parent].parent;
        index = groups[index].parent;
    }
    return index;
}

static bool exact_file_metadata(const RemoteFileMetadata *file) {
    return file->status == REMOTE_METADATA_FOUND && file->exact && file->size > 0 &&
           file->filename[0] && file->format[0];
}

bool remote_mirror_file(const Release *selected, const Release *file) {
    if ((selected->size && selected->size != file->size) ||
        (selected->compression[0] && strcmp(selected->compression, file->compression))) return false;
    if (selected->format[0] && strcmp(selected->format, "Unknown") && strcmp(selected->format, file->format)) {
        if (strcmp(selected->id, file->id) || selected->filename[0] || !selected->remote_page) return false;
        Release expected = *selected;
        if (remote_provider_file_format(&expected, file->filename, NULL) ||
            strcmp(expected.format, file->format)) return false;
    }
    pthread_mutex_lock(&orbit.mutex);
    const Release *live = release_find(selected->id);
    const Release *other = release_find(file->id);
    bool same_route = live && other && mirror_route(live) == mirror_route(other);
    if (other && strcmp(selected->id, file->id) && !same_route && !mirror_enabled(selected, live, other)) {
        pthread_mutex_unlock(&orbit.mutex);
        return false;
    }
    if (selected->sha256[0] || (selected->mirror_key[0] && !strcmp(selected->mirror_key, file->mirror_key))) {
        pthread_mutex_unlock(&orbit.mutex);
        return true;
    }
    bool matches = !selected->size || !selected->filename[0] || !strcmp(selected->filename, file->filename);
    for (size_t i = 0; matches && i < METADATA_LIMIT; i++) {
        const MetadataRequest *request = &metadata.requests[i];
        const RemoteFileMetadata *known = &request->file;
        if (!strcmp(request->id, selected->id) && exact_file_metadata(known)) {
            const MetadataRequest *alternate = other && !same_route ? cached_metadata_locked(other->id, time(NULL)) : NULL;
            matches = known->size == file->size && (!strcmp(known->filename, file->filename) ||
                (alternate && !strcmp(alternate->file.filename, file->filename)));
            break;
        }
    }
    pthread_mutex_unlock(&orbit.mutex);
    return matches;
}

/* Use the same decimal units and tenths as Details for approximate sizes.
 * Exact file lengths still have to agree byte for byte. */
static int64_t mirror_size_bucket(int64_t size) {
    if (size < 1000000) return size;
    int64_t step = size < 1000000000 ? 100000 : 100000000;
    return (size / step + (size % step >= step / 2)) * step;
}

static void mirror_version(const Release *r, const char *filename, char *version, size_t cap) {
    if (!r->remote_version[0]) {
        pspkg_version("", filename, version, cap);
        return;
    }
    const char *raw = r->remote_version + strspn(r->remote_version, "vV ");
    while (*raw == '0' && isdigit((unsigned char)raw[1])) raw++;
    copy_text(version, cap, raw);
    char *dot = strchr(version, '.');
    if (dot && strlen(dot) == 4 && strspn(dot + 1, "0123456789") == 3 && dot[3] == '0')
        dot[3] = 0;
}

static bool mirror_files_conflict(const MirrorGroup *a, const MirrorGroup *b) {
    return (a->size && b->size && (a->exact && b->exact ? a->size != b->size :
                mirror_size_bucket(a->size) != mirror_size_bucket(b->size))) ||
           (a->checksum && b->checksum && strcmp(a->checksum, b->checksum)) ||
           (*a->known_version && *b->known_version && strcmp(a->known_version, b->known_version));
}

static void join_mirror_evidence(MirrorGroup *groups, const MirrorEvidence *evidence,
                                 size_t first, size_t end) {
    for (size_t i = first + 1; i < end; i++) {
        const MirrorEvidence *member = &evidence[i];
        size_t b = mirror_root(groups, member->index);
        /* A declared group can have several distinct files. Keep equal-size
         * alternates together even when the first route serves a different file. */
        for (size_t j = first; j < i; j++) {
            const MirrorEvidence *anchor = &evidence[j];
            size_t a = mirror_root(groups, anchor->index);
            if (mirror_files_conflict(&groups[a], &groups[b])) continue;
            if (member->type == MIRROR_URL) groups[member->index].alias = anchor->index + 1;
            if (a != b) {
                groups[b].parent = a;
                groups[a].shared = true;
                if (!groups[a].size || (!groups[a].exact && groups[b].exact)) {
                    groups[a].size = groups[b].size;
                    groups[a].exact = groups[b].exact;
                }
                if (!groups[a].checksum) groups[a].checksum = groups[b].checksum;
                if (!*groups[a].known_version) groups[a].known_version = groups[b].known_version;
            }
            break;
        }
    }
}

/* Installed and on-demand routes use the same groups for presentation and retries. */
static bool rebuild_mirrors_locked(void) {
    size_t installed = orbit.remote_release_count, capacity = installed;
    for (size_t slot = 0; slot < sizeof title_options / sizeof *title_options; slot++)
        if (title_options[slot].generation == remote.data_generation)
            capacity += title_options[slot].count;
    if (!capacity) return false;
    MirrorGroup *groups = calloc(capacity, sizeof *groups);
    MirrorEvidence *evidence = malloc((5 * capacity + METADATA_LIMIT) * sizeof *evidence);
    size_t count = installed;
    for (size_t i = 0; groups && i < installed; i++) groups[i].release = &orbit.remote_releases[i];
    for (size_t slot = 0; groups && slot < sizeof title_options / sizeof *title_options; slot++) {
        TitleOptions *options = &title_options[slot];
        if (options->generation != remote.data_generation) continue;
        for (size_t i = 0; i < options->count; i++) {
            Release *r = &options->rows[i];
            if (release_find(r->id) == r) groups[count++].release = r;
        }
    }
    if (groups && evidence) {
        size_t used = 0;
        for (size_t i = 0; i < METADATA_LIMIT; i++) {
            const MetadataRequest *request = &metadata.requests[i];
            if (!request->mirror_size && !request->file.filename[0]) continue;
            size_t index = 0;
            while (index < count && strcmp(groups[index].release->id, request->id)) index++;
            if (index < count) groups[index].metadata = &request->file;
        }
        for (size_t i = 0; i < count; i++) {
            MirrorGroup *group = &groups[i];
            Release *r = group->release;
            const RemoteFileMetadata *file = group->metadata;
            const char *filename = file && file->filename[0] ? file->filename : r->filename[0] ? r->filename :
                r->remote_filename_synthetic ? "" : r->remote_filename;
            group->parent = i;
            group->checksum = r->sha256[0] ? r->sha256 : NULL;
            group->exact = r->size > 0 || (file && file->exact && file->size > 0);
            group->size = r->size > 0 ? r->size : file && file->size > 0 ? file->size : r->display_size;
            mirror_version(r, filename, group->version, sizeof group->version);
            group->known_version = group->version;
            if (pspkg_source(r->remote_catalog_id)) continue;

            const char *format = file && file->format[0] ? file->format : r->format;
            const char *compression = file && file->filename[0] ? file->compression : r->compression;
            const char *url = provider_link_url(r);
            if (*url) {
                const char *selector = !strncmp(url, "https://archive.org/details/", 28) &&
                    !r->remote_filename_synthetic ? r->remote_filename : "";
                evidence[used++] = (MirrorEvidence){.type = MIRROR_URL, .release = r, .key = url,
                    .format = format, .compression = compression, .selector = selector,
                    .targeted = i >= installed, .index = i};
            }
            if (r->mirror_key[0])
                evidence[used++] = (MirrorEvidence){.type = MIRROR_DECLARED, .release = r,
                    .key = r->mirror_key, .index = i};
            if (group->checksum || (group->exact && *filename))
                evidence[used++] = (MirrorEvidence){.type = group->checksum ? MIRROR_CHECKSUM : MIRROR_EXACT_FILE,
                    .release = r, .key = group->checksum ? group->checksum : filename, .format = format,
                    .compression = compression, .size = group->size, .index = i};
            if (group->size <= 0 || !*format || !strcmp(format, "Unknown")) continue;
            if (*filename)
                evidence[used++] = (MirrorEvidence){.type = MIRROR_NAMED_SIZE, .release = r, .key = filename,
                    .format = format, .compression = compression, .size = mirror_size_bucket(group->size), .index = i};
            if (group->version[0])
                evidence[used++] = (MirrorEvidence){.type = MIRROR_VERSION_SIZE, .release = r, .key = group->version,
                    .format = format, .compression = compression, .size = mirror_size_bucket(group->size), .index = i};
        }
        /* A scan capped mid-package can see fewer declared mirrors than
         * Details. Apply the full declaration to the installed copy too. */
        for (size_t slot = 0; slot < sizeof title_options / sizeof *title_options; slot++) {
            const TitleOptions *options = &title_options[slot];
            if (options->generation != remote.data_generation) continue;
            for (size_t i = 0; i < options->count; i++) {
                const Release *r = &options->rows[i];
                if (!r->mirror_key[0]) continue;
                for (size_t j = 0; j < installed; j++) {
                    Release *live = groups[j].release;
                    if (strcmp(r->id, live->id) || !strcmp(r->mirror_key, live->mirror_key)) continue;
                    evidence[used++] = (MirrorEvidence){.type = MIRROR_DECLARED, .release = live,
                        .key = r->mirror_key, .index = j};
                    break;
                }
            }
        }
        qsort(evidence, used, sizeof *evidence, compare_evidence);
        for (size_t first = 0, end; first < used; first = end) {
            end = first + 1;
            while (end < used && !compare_evidence_keys(&evidence[first], &evidence[end])) end++;
            join_mirror_evidence(groups, evidence, first, end);
        }
    }
    bool changed = false;
    for (size_t i = 0; i < count; i++) {
        Release *r = groups ? groups[i].release : &orbit.remote_releases[i];
        const char *group = "";
        const char *alias = "";
        if (groups && evidence) {
            size_t root = mirror_root(groups, i);
            if (groups[root].shared) {
                group = groups[root].release->id;
                if (groups[i].alias) alias = groups[groups[i].alias - 1].release->id;
            }
        }
        changed |= strcmp(r->remote_group, group) || strcmp(r->remote_alias, alias);
        copy_text(r->remote_group, sizeof r->remote_group, group);
        copy_text(r->remote_alias, sizeof r->remote_alias, alias);
    }
    free(evidence);
    free(groups);
    return changed;
}

/* Retry empty catalogues between the regular refreshes. */
void remote_sources_tick(void) {
    pthread_mutex_lock(&orbit.mutex);
    time_t now = time(NULL);
    if (metadata.next_missing_expiry && metadata.next_missing_expiry <= now) {
        metadata.next_missing_expiry = 0;
        for (size_t i = 0; i < METADATA_LIMIT; i++) {
            const MetadataRequest *request = &metadata.requests[i];
            if (request->state == META_DONE && request->file.status == REMOTE_METADATA_MISSING &&
                request->expires > now &&
                (!metadata.next_missing_expiry || request->expires < metadata.next_missing_expiry))
                metadata.next_missing_expiry = request->expires;
        }
        invalidate_locked();
    }
    if (remote.started && !remote.empty_pending && !remote.busy && refresh_clock() >= remote.empty_after) {
        for (size_t i = 0; i < SOURCE_COUNT; i++) {
            if (!needs_empty_retry(&remote.sources[i])) continue;
            remote.empty_pending = true;
            pthread_cond_signal(&remote.changed);
            break;
        }
    }
    pthread_mutex_unlock(&orbit.mutex);
}

static void hash_text(const char *data, size_t length, char out[65]) {
    unsigned char digest[SHA256_DIGEST_LENGTH];
    SHA256((const unsigned char *)data, length, digest);
    for (size_t i = 0; i < sizeof digest; i++) snprintf(out + 2 * i, 3, "%02x", digest[i]);
}

static bool valid_etag(const char *etag) {
    size_t n = strlen(etag);
    size_t start = !strncmp(etag, "W/", 2) ? 2 : 0;
    if (n < start + 2 || n >= sizeof remote.sources[0].etag || etag[start] != '"' || etag[n - 1] != '"') return false;
    for (size_t i = start + 1; i < n - 1; i++)
        if ((unsigned char)etag[i] <= 32 || (unsigned char)etag[i] >= 127 || etag[i] == '"') return false;
    return true;
}

static cJSON *cache_metadata_json(void) {
    cJSON *root = cJSON_CreateObject();
    cJSON *rows = cJSON_AddArrayToObject(root, "sources");
    bool ok = rows && cJSON_AddNumberToObject(root, "schemaVersion", SOURCE_SCHEMA);
    for (size_t i = 0; ok && i < SOURCE_COUNT; i++) {
        const RemoteSource *s = &remote.sources[i];
        if (!strcmp(s->id, PADRINO_SOURCE)) continue;
        cJSON *row = cJSON_CreateObject();
        if (!row || !cJSON_AddItemToArray(rows, row)) {
            cJSON_Delete(row);
            ok = false;
            break;
        }
        ok = cJSON_AddStringToObject(row, "id", s->id) &&
            cJSON_AddStringToObject(row, "url", s->url) &&
            cJSON_AddNumberToObject(row, "lastFetchedAt", (double)s->fetched) &&
            cJSON_AddStringToObject(row, "etag", s->etag) &&
            cJSON_AddStringToObject(row, "lastError", s->error ? s->error : "") &&
            cJSON_AddStringToObject(row, "cacheHash", s->cache_hash);
        if (ok && pspkg_source(s->id))
            ok = cJSON_AddNumberToObject(row, "discovered", s->discovered) &&
                 cJSON_AddBoolToObject(row, "truncated", s->truncated);
    }
    if (ok) return root;
    cJSON_Delete(root);
    return NULL;
}

#ifdef ORBIT_REMOTE_TEST_CLOCK
cJSON *remote_sources_test_status_locked(void) {
    cJSON *root = cache_metadata_json();
    if (!root) return NULL;
    cJSON *rows = cJSON_GetObjectItemCaseSensitive(root, "sources");
    RemoteSource *padrino = find(PADRINO_SOURCE);
    cJSON *bundled = cJSON_CreateObject();
    cJSON_AddStringToObject(bundled, "id", padrino->id);
    cJSON_AddItemToArray(rows, bundled);
    cJSON *row;
    cJSON_ArrayForEach(row, rows) {
        const RemoteSource *source = find(json_text(row, "id"));
        cJSON_AddNumberToObject(row, "entryCount", source->entries);
        cJSON_AddNumberToObject(row, "skippedEntries", source->skipped);
    }
    cJSON_AddBoolToObject(root, "refreshing", remote.started &&
        (remote.busy || remote.empty_pending || time(NULL) >= remote.next));
    return root;
}

void remote_sources_test_refresh_locked(void) {
    remote.next = 0;
    pthread_cond_signal(&remote.changed);
}
#endif

cJSON *remote_sources_diagnostics_locked(void) {
    cJSON *root = cJSON_CreateObject();
    cJSON_AddNumberToObject(root, "count", SOURCE_COUNT);
    cJSON_AddNumberToObject(root, "entryCount", orbit.remote_release_count);
    cJSON *codes = cJSON_AddArrayToObject(root, "lastErrorCodes");
    for (size_t i = 0; i < SOURCE_COUNT; i++)
        if (remote.sources[i].error && *remote.sources[i].error)
            cJSON_AddItemToArray(codes, cJSON_CreateString(remote.sources[i].error));
    if (remote.cache_fd < 0) cJSON_AddItemToArray(codes, cJSON_CreateString("storage"));
    return root;
}

static int save_locked(void) {
    cJSON *root = cache_metadata_json();
    char *body = cJSON_PrintUnformatted(root);
    cJSON_Delete(root);
    if (!body) return -1;
    int result = state_file_replace(orbit.state_fd, SOURCE_FILE, "remote-sources-v1.tmp", body, strlen(body));
    free(body);
    return result;
}

static char *read_file(int dir, const char *name, size_t limit, size_t *length) {
    int fd = openat(dir, name, O_RDONLY | O_NOFOLLOW | O_NONBLOCK);
    if (fd < 0) return NULL;
    struct stat st;
    char *body = NULL;
    if (!fstat(fd, &st) && S_ISREG(st.st_mode) && st.st_size > 0 && (uint64_t)st.st_size <= limit) {
        size_t size = (size_t)st.st_size;
        body = malloc(size + 1);
        if (body) {
            size_t pos = 0;
            while (pos < size) {
                ssize_t n = read(fd, body + pos, size - pos);
                if (n < 0 && errno == EINTR) continue;
                if (n <= 0) break;
                pos += (size_t)n;
            }
            if (pos == size) { body[size] = 0; *length = size; }
            else { free(body); body = NULL; }
        }
    }
    close(fd);
    if (!body) errno = EIO;
    return body;
}

cJSON *remote_source_package_diagnostics_locked(const char *source, const char *package) {
    const RemoteSource *s = find(source ? source : "");
    if (!s || !package || !*package || strlen(package) >= 128) return NULL;
    cJSON *feed = NULL;
    const cJSON *entry = NULL;
    if (!strcmp(s->id, PADRINO_SOURCE)) entry = padrino_game(package);
    else {
        char filename[32];
        snprintf(filename, sizeof filename, "%s.json", s->id);
        size_t length = 0;
        char *body = read_file(remote.cache_fd, filename, BODY_LIMIT, &length);
        if (body) feed = cJSON_ParseWithLength(body, length);
        free(body);
        const cJSON *candidate;
        cJSON_ArrayForEach(candidate, cJSON_GetObjectItemCaseSensitive(feed, "packages")) {
            if (strcmp(json_text(candidate, "id"), package) && strcmp(json_text(candidate, "titleId"), package) &&
                strcasecmp(json_text(candidate, "title"), package)) continue;
            entry = candidate;
            break;
        }
    }
    cJSON *result = remote_catalog_diagnostics_locked(entry, s->id);
    cJSON_AddBoolToObject(result, "indexTruncated", s->truncated);
    cJSON_AddStringToObject(result, "sourceError", s->error ? s->error : "");
    cJSON_Delete(feed);
    return result;
}

static TitleOptions *load_title_options_locked(const char *title_id) {
    TitleOptions *slot = &title_options[0];
    for (size_t i = 0; i < sizeof title_options / sizeof *title_options; i++) {
        TitleOptions *candidate = &title_options[i];
        if (!strcmp(candidate->title_id, title_id)) {
            slot = candidate;
            if (slot->generation == remote.data_generation) {
                slot->used = ++title_usage;
                return slot;
            }
            break;
        }
        if (candidate->used < slot->used) slot = candidate;
    }
    free(slot->rows);
    *slot = (TitleOptions){.generation = remote.data_generation, .used = ++title_usage};
    copy_text(slot->title_id, sizeof slot->title_id, title_id);
    for (size_t i = 0; i < SOURCE_COUNT; i++) {
        const RemoteSource *source = &remote.sources[i];
        if (!strcmp(source->id, PADRINO_SOURCE) || pspkg_source(source->id)) continue;
        char name[32];
        snprintf(name, sizeof name, "%s.json", source->id);
        size_t length = 0;
        char *body = read_file(remote.cache_fd, name, BODY_LIMIT, &length);
        if (!body) continue;
        size_t count = 0;
        Release *rows = NULL;
        if (!remote_catalog_title(body, length, source->id, title_id, &rows, &count) && count) {
            Release *next = realloc(slot->rows, (slot->count + count) * sizeof *next);
            if (next) {
                slot->rows = next;
                memcpy(next + slot->count, rows, count * sizeof *rows);
                slot->count += count;
            }
        }
        free(rows);
        free(body);
    }
    if (rebuild_mirrors_locked()) invalidate_locked();
    return slot;
}

/* Indexes keep representative downloads. The Details cache also holds alternate
 * builds from each provider's saved per-title records. */
const Release *remote_library_options_locked(const char *title_id, size_t *count) {
    TitleOptions *slot = load_title_options_locked(title_id);
    *count = slot->count;
    return slot->rows;
}

unsigned long remote_library_generation_locked(void) { return remote.data_generation; }

static void normalized_title(const char *name, char out[128]) {
    size_t n = 0;
    bool space = false;
    for (const unsigned char *p = (const unsigned char *)name; *p && n < 125; p++) {
        if (*p < 128 && !isalnum(*p)) { space = n > 0; continue; }
        if (space) out[n++] = ' ';
        space = false;
        out[n++] = (char)tolower(*p);
    }
    out[n] = 0;
}

static bool pspkg_matches(const Release *selected, const Release *candidate) {
    if (strcmp(selected->platform, candidate->platform)) return false;
    if (!strcmp(selected->id, candidate->id) || !strcmp(selected->title_id, candidate->title_id)) return true;
    if (strlen(candidate->title_id) == 9) return false;
    char name[128], listing[128];
    normalized_title(selected->title, name);
    normalized_title(candidate->title, listing);
    size_t n = strlen(name);
    if (!n || strncmp(name, listing, n)) return false;
    const char *edition = listing + n;
    if (!*edition || !strcmp(edition, " ps4") || !strcmp(edition, " ps5") ||
        !strcmp(edition, " ultimate edition") || !strcmp(edition, " deluxe edition") ||
        !strcmp(edition, " complete edition") || !strcmp(edition, " game of the year edition")) return true;
    const char *plus = strchr(candidate->title, '+');
    if (!plus) return false;
    char base[sizeof candidate->title];
    snprintf(base, sizeof base, "%.*s", (int)(plus - candidate->title), candidate->title);
    normalized_title(base, listing);
    return !strcmp(name, listing);
}

/* A name may locate a public listing to inspect. Only a link with an exact
 * console title ID can become a Library build. Browser gates remain interactive. */
const cJSON *remote_library_pspkg_links_locked(const Release *listing, const Release *game, bool request) {
    if (!metadata.count || !pspkg_source(listing->remote_catalog_id) ||
        strcmp(listing->platform, game->platform) || !source_enabled_locked(listing)) return NULL;
    time_t now = time(NULL);
    if (request && pspkg_matches(game, listing)) {
        MetadataRequest *entry = metadata_request_locked(listing->id, now);
        return entry && entry->state == META_DONE ? entry->public_links : NULL;
    }
    if (!pspkg_matches(game, listing)) return NULL;
    MetadataRequest *entry = cached_metadata_locked(listing->id, now);
    return entry ? entry->public_links : NULL;
}

bool remote_library_pspkg_build(const Release *listing, const cJSON *link, size_t index, Release *out) {
    const char *id = json_text(link, "titleId"), *url = json_text(link, "url");
    if (!*id && strlen(listing->title_id) == 9) id = listing->title_id;
    if (strlen(id) != 9 || pspkg_title_id(id) != id ||
        (strlen(listing->title_id) == 9 && strcmp(listing->title_id, id)) ||
        strcmp(json_text(link, "contentKind"), "game") || *json_text(link, "filterReason") ||
        !cJSON_IsTrue(cJSON_GetObjectItemCaseSensitive(link, "metadataEligible"))) return false;
    *out = *listing;
    if (!remote_pspkg_provider_page(url, out->remote_provider_page, sizeof out->remote_provider_page)) return false;
    copy_text(out->title_id, sizeof out->title_id, id);
    pspkg_display_version(json_text(link, "edition"), json_text(link, "filename"), out->remote_version, sizeof out->remote_version);
    if (!out->remote_version[0]) {
        const char *version = json_text(link, "version");
        if (strlen(version) >= sizeof out->remote_version) return false;
        copy_text(out->remote_version, sizeof out->remote_version, version);
    }
    if (strlen(json_text(link, "edition")) >= sizeof out->remote_edition ||
        strlen(json_text(link, "label")) >= sizeof out->remote_label) return false;
    copy_text(out->remote_edition, sizeof out->remote_edition, json_text(link, "edition"));
    copy_text(out->remote_filename, sizeof out->remote_filename, json_text(link, "filename"));
    copy_text(out->remote_label, sizeof out->remote_label, json_text(link, "label"));
    copy_text(out->format, sizeof out->format, json_text(link, "format"));
    out->remote_page = true;
    out->url[0] = 0;
    remote_pspkg_identify_choice(out, url, index);
    return true;
}

cJSON *remote_title_options_locked(const Release *selected) {
    if (!selected || selected->addon_id[0]) return NULL;
    /* selected can itself belong to an earlier Details lookup. */
    Release title = *selected;
    cJSON *root = cJSON_CreateObject();
    cJSON *options = cJSON_AddArrayToObject(root, "releases");
    cJSON *pspkg = cJSON_AddArrayToObject(root, "pspkg");
    if (!options || !pspkg) { cJSON_Delete(root); return NULL; }
    TitleOptions *slot = load_title_options_locked(title.title_id);
    for (size_t i = 0; i < slot->count; i++) {
        const Release *row = &slot->rows[i];
        if (release_find(row->id) != row || row->remote_alias[0]) continue;
        const Release *members[128] = {row};
        size_t count = 1;
        const char *group = remote_mirror_group_locked(row);
        bool represented = false;
        for (size_t j = 0; *group && j < orbit.remote_release_count; j++) {
            const Release *member = &orbit.remote_releases[j];
            if (!member->remote_alias[0] && !strcmp(group, remote_mirror_group_locked(member)) &&
                remote_link_listed_locked(member)) {
                represented = true;
                break;
            }
        }
        bool missing = remote_link_missing_locked(row);
        for (size_t j = 0; !represented && *group && j < slot->count && count < 128; j++) {
            const Release *member = &slot->rows[j];
            if (member == row || strcmp(group, remote_mirror_group_locked(member)) ||
                release_find(member->id) != member || member->remote_alias[0]) continue;
            bool member_missing = remote_link_missing_locked(member);
            if (member_missing != missing ? !member_missing : strcmp(member->id, row->id) < 0)
                represented = true;
            else members[count++] = member;
        }
        if (represented) continue;
        bool listed = false;
        for (size_t j = 0; !listed && j < count; j++) listed = remote_link_listed_locked(members[j]);
        if (!listed) continue;
        cJSON *entry = catalog_remote_choice_locked(row, members, count);
        if (entry) cJSON_AddItemToArray(options, entry);
    }
    const RemoteSource *index = find(!strcmp(title.platform, "ps4") ? PSPKG_PS4_SOURCE : PSPKG_PS5_SOURCE);
    cJSON_AddBoolToObject(root, "pspkgIndexed", index && index->entries);
    bool pending = false;
    time_t now = time(NULL);
    for (size_t i = 0; i < orbit.remote_release_count && cJSON_GetArraySize(pspkg) < 32; i++) {
        const Release *r = &orbit.remote_releases[i];
        if (!pspkg_source(r->remote_catalog_id) || !pspkg_matches(&title, r)) continue;
        cJSON *entry = cJSON_CreateObject();
        cJSON_AddStringToObject(entry, "id", r->id);
        cJSON_AddStringToObject(entry, "title", r->title);
        bool match = !strcmp(title.title_id, r->title_id) && strlen(r->title_id) == 9;
        if (!match && metadata.count && strlen(title.title_id) == 9) {
            const MetadataRequest *request = metadata_request_locked(r->id, now);
            if (!request || request->state != META_DONE) pending = true;
            else for (size_t j = 0; j < sizeof request->file.pspkg_title_ids / sizeof *request->file.pspkg_title_ids; j++)
                match |= !strcasecmp(title.title_id, request->file.pspkg_title_ids[j]);
        }
        cJSON_AddBoolToObject(entry, "titleIdMatch", match);
        cJSON_AddItemToArray(pspkg, entry);
    }
    cJSON_AddBoolToObject(root, "pspkgPending", pending);
    return root;
}

static void load_cache_metadata(const cJSON *row, RemoteSource *s) {
    const char *etag = json_text(row, "etag"), *hash = json_text(row, "cacheHash");
    if (valid_etag(etag)) copy_text(s->etag, sizeof s->etag, etag);
    if (strlen(hash) == 64 && strspn(hash, "0123456789abcdef") == 64)
        copy_text(s->cache_hash, sizeof s->cache_hash, hash);
    int64_t fetched = json_int(row, "lastFetchedAt");
    if (fetched > 0 && fetched <= INT32_MAX * 4LL) s->fetched = (time_t)fetched;
    int64_t discovered = json_int(row, "discovered");
    if (discovered > 0 && discovered <= PSPKG_INDEX_LIMIT) s->discovered = (size_t)discovered;
    s->truncated = cJSON_IsTrue(cJSON_GetObjectItemCaseSensitive(row, "truncated"));
    for (size_t i = 0; i < sizeof errors / sizeof *errors; i++)
        if (!strcmp(json_text(row, "lastError"), errors[i])) s->error = errors[i];
}

/* Caller commits the cache only after the replacement backing array is
 * available. A failed allocation or fetch leaves the old options visible. */
static int reserve_locked(const RemoteSource *source, size_t count) {
    size_t total = orbit.remote_release_count - source->entries + count;
    const RemoteSource *padrino = find(PADRINO_SOURCE);
    size_t index_entries = 0;
    for (size_t i = 0; i < SOURCE_COUNT; i++) {
        const RemoteSource *candidate = &remote.sources[i];
        if (pspkg_source(candidate->id))
            index_entries += candidate == source ? count : candidate->entries;
    }
    if (total < index_entries || total - index_entries > REMOTE_RELEASE_LIMIT + (padrino ? padrino->entries : 0)) return -1;
    if (total <= orbit.remote_release_count) return 0;
    Release *next = realloc(orbit.remote_releases, total * sizeof *next);
    if (!next) return -1;
    orbit.remote_releases = next;
    return 0;
}

static void install_locked(RemoteSource *source, const Release *releases, size_t count) {
    size_t write = 0;
    for (size_t i = 0; i < orbit.remote_release_count; i++) {
        if (!strcmp(orbit.remote_releases[i].remote_catalog_id, source->id)) continue;
        orbit.remote_releases[write++] = orbit.remote_releases[i];
    }
    if (count) memcpy(orbit.remote_releases + write, releases, count * sizeof *releases);
    orbit.remote_release_count = write + count;
    source->entries = count;
    remote.data_generation++;
    if (!orbit.remote_release_count) {
        free(orbit.remote_releases);
        orbit.remote_releases = NULL;
    }
    rebuild_mirrors_locked();
    invalidate_locked();
}

static void cache_load(RemoteSource *s) {
    char file[32], hash[65];
    snprintf(file, sizeof file, "%s.json", s->id);
    size_t length = 0, count, skipped;
    char *body = read_file(remote.cache_fd, file, BODY_LIMIT, &length);
    if (body && pspkg_source(s->id) && !strstr(body, "\"pspkgIndexVersion\":2")) {
        s->fetched = 0;
        s->etag[0] = 0;
    }
    if (!body) {
        s->etag[0] = s->cache_hash[0] = 0;
        s->fetched = 0;
        if (errno != ENOENT) s->error = "storage";
        return;
    }
    Release *releases = NULL;
    if (remote_catalog_parse(body, length, s->id, &releases, &count, &skipped) ||
        (!count && skipped) || reserve_locked(s, count)) {
        s->error = "invalid-catalogue";
        s->etag[0] = s->cache_hash[0] = 0;
        s->fetched = 0;
    } else {
        hash_text(body, length, hash);
        if (strcmp(hash, s->cache_hash)) {
            s->etag[0] = 0;
            s->fetched = 0;
        }
        copy_text(s->cache_hash, sizeof s->cache_hash, hash);
        install_locked(s, releases, count);
        s->skipped = skipped;
        if (skipped && (!s->error || !*s->error)) s->error = "invalid-entries";
    }
    free(releases);
    free(body);
}

int remote_sources_load(void) {
    for (size_t i = 0; i < SOURCE_COUNT; i++) {
        RemoteSource *source = &remote.sources[i];
        const char *url = builtin_sources[i].url;
#ifdef ORBIT_TEST
        const char *fixture = !strcmp(builtin_sources[i].id, "dlps") ? getenv("ORBIT_TEST_CATALOGUE_URL") :
            !strcmp(builtin_sources[i].id, "pfs") ? getenv("ORBIT_TEST_SECOND_CATALOGUE_URL") :
            !strcmp(builtin_sources[i].id, PSPKG_PS5_SOURCE) ? getenv("ORBIT_TEST_PSPKG_PS5_URL") :
            !strcmp(builtin_sources[i].id, PSPKG_PS4_SOURCE) ? getenv("ORBIT_TEST_PSPKG_PS4_URL") : NULL;
        if (fixture && !strncmp(fixture, "http://127.0.0.1:", 17) && strlen(fixture) < sizeof source->url)
            url = fixture;
#endif
        copy_text(source->id, sizeof source->id, builtin_sources[i].id);
        copy_text(source->url, sizeof source->url, url);
    }
    if (mkdirat(orbit.state_fd, CACHE_DIRECTORY, 0700) == 0 || errno == EEXIST)
        remote.cache_fd = openat(orbit.state_fd, CACHE_DIRECTORY, O_RDONLY | O_DIRECTORY | O_NOFOLLOW);

    size_t size = 0;
    char *body = read_file(orbit.state_fd, SOURCE_FILE, STATE_LIMIT, &size);
    cJSON *root = body && !memchr(body, 0, size) ? cJSON_ParseWithLengthOpts(body, size + 1, NULL, true) : NULL;
    free(body);
    const cJSON *rows = json_int(root, "schemaVersion") == SOURCE_SCHEMA
        ? cJSON_GetObjectItemCaseSensitive(root, "sources") : NULL;
    RemoteSource *padrino = find(PADRINO_SOURCE);
    if (padrino_catalog_load(&orbit.remote_releases, &orbit.remote_release_count, &padrino->fetched))
        padrino->error = "invalid-catalogue";
    else {
        padrino->entries = orbit.remote_release_count;
        rebuild_mirrors_locked();
        invalidate_locked();
    }

    if (remote.cache_fd >= 0) {
        for (size_t i = 0; i < SOURCE_COUNT; i++) {
            RemoteSource *source = &remote.sources[i];
            if (source == padrino) continue;
            /* Only the compiled list supplies IDs and URLs. The previous file
             * can still provide validators for the same built-in cache. */
            const cJSON *row;
            cJSON_ArrayForEach(row, rows) {
                if (!strcmp(json_text(row, "id"), source->id)) break;
            }
            if (row && strcmp(json_text(row, "url"), source->url)) {
                char filename[32];
                snprintf(filename, sizeof filename, "%s.json", source->id);
                unlinkat(remote.cache_fd, filename, 0);
                continue;
            }
            if (row) load_cache_metadata(row, source);
            cache_load(source);
        }
    }
    cJSON_Delete(root);
    return remote.cache_fd < 0 ? -1 : 0;
}

typedef struct {
    char *data;
    size_t size, capacity;
    char etag[256];
    char effective_url[URL_LIMIT + 1];
    bool oversized;
} Response;

static bool stopping(void) { return orbit_is_stopping() || orbit.stop; }

static size_t collect(char *data, size_t a, size_t b, void *context) {
    Response *r = context;
    if (a && b > SIZE_MAX / a) return 0;
    size_t count = a * b;
    if (count > BODY_LIMIT - r->size) { r->oversized = true; return 0; }
    if (stopping()) return 0;
    size_t needed = r->size + count + 1;
    if (needed > r->capacity) {
        size_t capacity = r->capacity ? r->capacity * 2 : 16384;
        if (capacity < needed) capacity = needed;
        if (capacity > BODY_LIMIT + 1) capacity = BODY_LIMIT + 1;
        char *next = realloc(r->data, capacity);
        if (!next) return 0;
        r->data = next;
        r->capacity = capacity;
    }
    memcpy(r->data + r->size, data, count);
    r->size += count;
    r->data[r->size] = 0;
    return count;
}

static size_t headers(char *data, size_t a, size_t b, void *context) {
    Response *r = context;
    size_t n = a * b;
    if (n >= 5 && !memcmp(data, "HTTP/", 5)) r->etag[0] = 0;
    if (n > 5 && !strncasecmp(data, "ETag:", 5)) {
        size_t start = 5;
        while (start < n && (data[start] == ' ' || data[start] == '\t')) start++;
        while (n > start && strchr(" \t\r\n", data[n - 1])) n--;
        if (n - start < sizeof r->etag) {
            memcpy(r->etag, data + start, n - start);
            r->etag[n - start] = 0;
            if (!valid_etag(r->etag)) r->etag[0] = 0;
        }
    }
    return a * b;
}

static int progress(void *context, curl_off_t a, curl_off_t b, curl_off_t c, curl_off_t d) {
    (void)context; (void)a; (void)b; (void)c; (void)d;
    return stopping();
}

static int before_request(void *context, char *remote_ip, char *local_ip, int remote_port, int local_port) {
    (void)remote_ip; (void)local_ip; (void)remote_port; (void)local_port;
    char *url = NULL;
    curl_easy_getinfo(context, CURLINFO_EFFECTIVE_URL, &url);
    return remote_https_url(url) ? CURL_PREREQFUNC_OK : CURL_PREREQFUNC_ABORT;
}

static const char *fetch(const RemoteSource *s, Response *response, long *status) {
    CURL *curl = curl_easy_init();
    if (!curl) return "network";
    struct curl_blob ca = {(void *)orbit_ca, sizeof orbit_ca - 1, CURL_BLOB_COPY};
    char condition[sizeof s->etag + 20];
    struct curl_slist *request_headers = NULL;
    if (*s->etag) {
        snprintf(condition, sizeof condition, "If-None-Match: %s", s->etag);
        request_headers = curl_slist_append(NULL, condition);
    }
    curl_easy_setopt(curl, CURLOPT_URL, s->url);
    curl_easy_setopt(curl, CURLOPT_CAINFO_BLOB, &ca);
    curl_easy_setopt(curl, CURLOPT_SSL_VERIFYPEER, 1L);
    curl_easy_setopt(curl, CURLOPT_SSL_VERIFYHOST, 2L);
#ifdef ORBIT_TEST
    curl_easy_setopt(curl, CURLOPT_PROTOCOLS_STR, "http,https");
    curl_easy_setopt(curl, CURLOPT_REDIR_PROTOCOLS_STR, "http,https");
#else
    curl_easy_setopt(curl, CURLOPT_PROTOCOLS_STR, "https");
    curl_easy_setopt(curl, CURLOPT_REDIR_PROTOCOLS_STR, "https");
#endif
    curl_easy_setopt(curl, CURLOPT_PROXY, "");
    curl_easy_setopt(curl, CURLOPT_OPENSOCKETFUNCTION, provider_open_socket);
    curl_easy_setopt(curl, CURLOPT_PREREQFUNCTION, before_request);
    curl_easy_setopt(curl, CURLOPT_PREREQDATA, curl);
    curl_easy_setopt(curl, CURLOPT_FOLLOWLOCATION, 1L);
    curl_easy_setopt(curl, CURLOPT_MAXREDIRS, 3L);
    curl_easy_setopt(curl, CURLOPT_CONNECTTIMEOUT, 8L);
    curl_easy_setopt(curl, CURLOPT_TIMEOUT, 30L);
    curl_easy_setopt(curl, CURLOPT_NOSIGNAL, 1L);
    curl_easy_setopt(curl, CURLOPT_USERAGENT, "Orbit-Store/" ORBIT_VERSION);
    curl_easy_setopt(curl, CURLOPT_MAXFILESIZE_LARGE, (curl_off_t)BODY_LIMIT);
    curl_easy_setopt(curl, CURLOPT_HTTPHEADER, request_headers);
    curl_easy_setopt(curl, CURLOPT_WRITEFUNCTION, collect);
    curl_easy_setopt(curl, CURLOPT_WRITEDATA, response);
    curl_easy_setopt(curl, CURLOPT_HEADERFUNCTION, headers);
    curl_easy_setopt(curl, CURLOPT_HEADERDATA, response);
    curl_easy_setopt(curl, CURLOPT_XFERINFOFUNCTION, progress);
    curl_easy_setopt(curl, CURLOPT_NOPROGRESS, 0L);
    CURLcode result = curl_easy_perform(curl);
    curl_easy_getinfo(curl, CURLINFO_RESPONSE_CODE, status);
    char *effective = NULL;
    curl_easy_getinfo(curl, CURLINFO_EFFECTIVE_URL, &effective);
    if (effective) copy_text(response->effective_url, sizeof response->effective_url, effective);
    curl_easy_cleanup(curl);
    curl_slist_free_all(request_headers);
    if (response->oversized || result == CURLE_FILESIZE_EXCEEDED) return "too-large";
    if (result != CURLE_OK) return "network";
    if (*status != 200 && (*status != 304 || !*s->etag || !*s->cache_hash)) return "http";
    return "";
}

static bool pspkg_text(const char *start, size_t length, char *out, size_t cap) {
    size_t used = 0;
    bool tag = false;
    for (size_t i = 0; i < length; i++) {
        if (start[i] == '<') { tag = true; continue; }
        if (tag) { if (start[i] == '>') tag = false; continue; }
        const char *value = NULL;
        char decoded = 0;
        if (start[i] == '&') {
            const struct { const char *name; char value; } entities[] = {
                {"&amp;", '&'}, {"&quot;", '"'}, {"&apos;", '\''}, {"&#39;", '\''},
                {"&lt;", '<'}, {"&gt;", '>'}, {"&nbsp;", ' '}, {"&#160;", ' '}
            };
            for (size_t j = 0; j < sizeof entities / sizeof *entities; j++)
                if (strlen(entities[j].name) <= length - i &&
                    !memcmp(start + i, entities[j].name, strlen(entities[j].name))) {
                    value = entities[j].name;
                    decoded = entities[j].value;
                    break;
                }
        }
        char c = value ? decoded : start[i];
        if (value) i += strlen(value) - 1;
        if (isspace((unsigned char)c)) {
            if (!used || out[used - 1] == ' ') continue;
            c = ' ';
        }
        if (used + 1 >= cap) return false;
        out[used++] = c;
    }
    while (used && out[used - 1] == ' ') used--;
    out[used] = 0;
    return used && utf8_text(out);
}

static bool pspkg_attribute(const char *tag, const char *end, const char *key, char *out, size_t cap) {
    size_t n = strlen(key);
    for (const char *p = tag; p + n < end; p++) {
        if (p != tag && !isspace((unsigned char)p[-1])) continue;
        if (strncasecmp(p, key, n)) continue;
        const char *q = p + n;
        while (q < end && isspace((unsigned char)*q)) q++;
        if (q == end || *q++ != '=') continue;
        while (q < end && isspace((unsigned char)*q)) q++;
        if (q == end || (*q != '"' && *q != '\'')) continue;
        char quote = *q++;
        const char *finish = memchr(q, quote, (size_t)(end - q));
        return finish && pspkg_text(q, (size_t)(finish - q), out, cap);
    }
    return false;
}

static bool pspkg_game_url(const char *href, const char *platform, const char *base, char *out, size_t cap) {
    const char *path = href;
    if (!strncmp(path, "https://pspkg.com", 17)) path += 17;
    else if (!strncmp(path, "https://www.pspkg.com", 21)) path += 21;
    else if (*path != '/') return false;
    char prefix[8];
    snprintf(prefix, sizeof prefix, "/%s/", platform);
    if (strncmp(path, prefix, strlen(prefix))) return false;
    path += strlen(prefix);
    if (!strncmp(path, "download-", 9) || strchr(path, '/') || strchr(path, '?') || strchr(path, '#')) return false;
    const char *suffix = strstr(path, ".html");
    if (!suffix || suffix[5] || suffix == path) return false;
    const char *dash = suffix;
    while (dash > path && isdigit((unsigned char)dash[-1])) dash--;
    if (dash == suffix || dash == path || dash[-1] != '-') return false;
    const char *origin_end = strstr(base, "://");
    origin_end = origin_end ? strchr(origin_end + 3, '/') : NULL;
    if (!origin_end) return false;
    int size = snprintf(out, cap, "%.*s/%s/%s", (int)(origin_end - base), base, platform, path);
    return size > 0 && (size_t)size < cap;
}

static bool pspkg_index_title(const char *start, const char *close, char *out, size_t cap) {
    for (const char *span = start; (span = strstr(span, "<span")) && span < close; span += 5) {
        const char *end = strchr(span, '>');
        const char *text_end = end ? strstr(end, "</span>") : NULL;
        char classes[64];
        if (text_end && text_end < close &&
            pspkg_attribute(span, end, "class", classes, sizeof classes) && !strcmp(classes, "gl-t"))
            return pspkg_text(end + 1, (size_t)(text_end - end - 1), out, cap);
    }
    return pspkg_text(start, (size_t)(close - start), out, cap);
}

/* PSPKG's games-list pages contain the complete platform index in one
 * response. Save translated rows through the existing durable source cache.
 * The stable download page is inspected only when the title is selected. */
static const char *pspkg_scan(const RemoteSource *snapshot, Response *response, long *status,
                              size_t limit, size_t *discovered, bool *truncated) {
    const char *platform = !strcmp(snapshot->id, PSPKG_PS5_SOURCE) ? "ps5" : "ps4";
    RemoteSource request = *snapshot;
    snprintf(request.url, sizeof request.url, "%.*s%s-games-list",
             (int)strnlen(snapshot->url, sizeof request.url - 20), snapshot->url, platform);
    const char *error = fetch(&request, response, status);
    if (*error || *status == 304) return error;
    if (!response->data || strcmp(response->effective_url, request.url)) return "invalid-catalogue";
    cJSON *root = cJSON_CreateObject();
    cJSON *packages = cJSON_AddArrayToObject(root, "packages");
    if (!packages) { cJSON_Delete(root); return "limit"; }
    for (const char *tag = response->data; (tag = strstr(tag, "<a")); tag += 2) {
        if (!isspace((unsigned char)tag[2])) continue;
        const char *end = strchr(tag, '>');
        const char *close = end ? strstr(end, "</a>") : NULL;
        if (!end) break;
        if (!close || close - end > 4096) continue;
        char href[256], game[256], download[256], title[256];
        if (!pspkg_attribute(tag, end, "href", href, sizeof href) ||
            !pspkg_game_url(href, platform, snapshot->url, game, sizeof game) ||
            !pspkg_download_page(game, download, sizeof download) ||
            !pspkg_index_title(end + 1, close, title, sizeof title)) continue;
        char *name = title;
        size_t n = strspn(name, "0123456789");
        size_t len = strlen(name);
        /* Rows include a sequence number and publication date outside the title. */
        if (n && name[n] == ' ' && len > n + 12 && name[len - 11] == ' ' &&
            name[len - 6] == '/' && name[len - 3] == '/') {
            name[len - 11] = 0;
            name += n + 1;
        }
        len = strlen(name);
        if (len >= sizeof ((Release *)0)->title) {
            len = sizeof ((Release *)0)->title - 1;
            while (len && ((unsigned char)name[len] & 0xc0) == 0x80) len--;
            name[len] = 0;
        }
        if (!*name || !utf8_text(name)) continue;
        if (*discovered >= limit) { *truncated = true; break; }
        unsigned char digest[SHA256_DIGEST_LENGTH];
        SHA256((const unsigned char *)game, strlen(game), digest);
        char id[32], description[350];
        snprintf(id, sizeof id, "pspkg-%02x%02x%02x%02x%02x%02x",
                 digest[0], digest[1], digest[2], digest[3], digest[4], digest[5]);
        /* Keep the canonical PSPKG origin in the source metadata in host fixtures too. */
        const char *path = strchr(strstr(game, "://") + 3, '/');
        snprintf(description, sizeof description, "Public PSPKG index.\nSource: https://pspkg.com%s\n", path);
#ifdef ORBIT_TEST
        if (!strncmp(game, "http://127.0.0.1:", 17))
            snprintf(description, sizeof description, "Public PSPKG index.\nSource: %s\n", game);
#endif
        cJSON *entry = cJSON_CreateObject();
        cJSON *links = cJSON_AddArrayToObject(entry, "downloadLinks");
        cJSON *choice = cJSON_CreateObject();
        bool ok = links && choice && cJSON_AddStringToObject(entry, "id", id) &&
            cJSON_AddStringToObject(entry, "title", name) &&
            cJSON_AddStringToObject(entry, "category", !strcmp(platform, "ps5") ? "PS5" : "PS4") &&
            cJSON_AddStringToObject(entry, "description", description) &&
            cJSON_AddStringToObject(choice, "name", "PSPKG") &&
            cJSON_AddStringToObject(choice, "url", download) &&
            cJSON_AddTrueToObject(choice, "page");
        if (ok && cJSON_AddItemToArray(links, choice)) choice = NULL;
        else ok = false;
        if (!ok || !cJSON_AddItemToArray(packages, entry)) {
            cJSON_Delete(choice);
            cJSON_Delete(entry);
            cJSON_Delete(root);
            return "limit";
        }
        (*discovered)++;
    }
    if (!*discovered) { cJSON_Delete(root); return "invalid-catalogue"; }
    cJSON_AddNumberToObject(root, "pspkgIndexVersion", 2);
    cJSON_AddBoolToObject(root, "truncated", *truncated);
    cJSON_AddNumberToObject(root, "discovered", *discovered);
    char *body = cJSON_PrintUnformatted(root);
    cJSON_Delete(root);
    if (!body) return "limit";
    free(response->data);
    response->data = body;
    response->size = strlen(body);
    return "";
}

#ifdef ORBIT_TEST
cJSON *remote_pspkg_preview(const char *source_id, const char *url, size_t game_limit) {
    cJSON *result = cJSON_CreateObject();
    const RemoteSource *source = find(source_id);
    RemoteSource snapshot;
    if (source) snapshot = *source;
    if (source && url && *url) copy_text(snapshot.url, sizeof snapshot.url, url);
    Response response = {0};
    size_t discovered = 0;
    bool truncated = false;
    long status = 0;
    const char *error = !source || !pspkg_source(source_id) || !game_limit || game_limit > PSPKG_INDEX_LIMIT
        ? "invalid-catalogue" : pspkg_scan(&snapshot, &response, &status, game_limit, &discovered, &truncated);
    cJSON_AddStringToObject(result, "error", error);
    cJSON_AddNumberToObject(result, "discovered", discovered);
    cJSON_AddBoolToObject(result, "truncated", truncated);
    cJSON *feed = !*error && response.data ? cJSON_ParseWithLength(response.data, response.size) : NULL;
    if (feed) cJSON_AddItemToObject(result, "feed", feed);
    free(response.data);
    return result;
}
#endif

static void refresh_one(const RemoteSource *snapshot) {
    Response response = {0};
    long status = 200;
    size_t discovered = 0;
    bool truncated = false;
    const char *error = pspkg_source(snapshot->id)
        ? pspkg_scan(snapshot, &response, &status, PSPKG_INDEX_LIMIT, &discovered, &truncated)
        : fetch(snapshot, &response, &status);
    Release *releases = NULL;
    size_t count = 0, skipped = 0;
    if (!*error && status == 200 &&
        (!response.data || remote_catalog_parse(response.data, response.size, snapshot->id, &releases, &count, &skipped)))
        error = "invalid-catalogue";

    pthread_mutex_lock(&orbit.mutex);
    RemoteSource *live = find(snapshot->id);
    if (!stopping()) {
        if (!*error && status == 200) {
            char filename[32];
            snprintf(filename, sizeof filename, "%s.json", live->id);
            if ((!count && skipped) || (pspkg_source(live->id) && !count && live->entries))
                error = "invalid-entries";
            else if (reserve_locked(live, count)) error = "limit";
            else if (state_file_replace(remote.cache_fd, filename, "catalogue.tmp", response.data, response.size))
                error = "storage";
            else {
                install_locked(live, releases, count);
                hash_text(response.data, response.size, live->cache_hash);
                copy_text(live->etag, sizeof live->etag, response.etag);
                live->skipped = skipped;
                live->discovered = discovered;
                live->truncated = truncated;
                live->fetched = time(NULL);
            }
            if (!count && skipped) live->skipped = skipped;
        } else if (!*error && status == 304) {
            if (*response.etag) copy_text(live->etag, sizeof live->etag, response.etag);
            live->fetched = time(NULL);
        }
        live->error = *error ? error : live->skipped ? "invalid-entries" : "";
        if (save_locked()) live->error = "storage";
    }
    pthread_mutex_unlock(&orbit.mutex);
    free(releases);
    free(response.data);
}

void remote_archive_account_changed_locked(void) {
    bool mirror_sizes = false;
    for (size_t i = 0; i < METADATA_LIMIT; i++) {
        MetadataRequest *request = &metadata.requests[i];
        if (request->state == META_EMPTY) continue;
        const Release *r = release_find(request->id);
        if (!r || !remote_archive_url(provider_link_url(r))) continue;
        mirror_sizes |= request->mirror_size > 0;
        bool restricted = request->file.archive_requires_login;
        char id[sizeof request->id];
        copy_text(id, sizeof id, request->id);
        cJSON_Delete(request->public_links);
        *request = (MetadataRequest){0};
        if (restricted) {
            copy_text(request->id, sizeof request->id, id);
            request->state = META_DONE;
            request->file.archive_requires_login = true;
        }
    }
    if (mirror_sizes) rebuild_mirrors_locked();
    invalidate_locked();
}

static MetadataRequest *cached_metadata_locked(const char *id, time_t now) {
    for (size_t i = 0; i < METADATA_LIMIT; i++) {
        MetadataRequest *request = &metadata.requests[i];
        if (request->state == META_DONE && request->expires > now && !strcmp(id, request->id))
            return request;
    }
    return NULL;
}

static const MetadataRequest *torbox_metadata_locked(const Release *r) {
    const MetadataRequest *request = cached_metadata_locked(mirror_route(r)->id, time(NULL));
    if (!request || !request->torbox_cached) return NULL;
    unsigned revision = debrid_cache_revision_locked(r);
    return revision && request->torbox_revision == revision ? request : NULL;
}

int64_t remote_torbox_size_locked(const Release *r) {
    const MetadataRequest *request = torbox_metadata_locked(r);
    return request ? request->torbox_size : 0;
}

static bool provider_unsupported_locked(const Release *r) {
    const MetadataRequest *request = cached_metadata_locked(mirror_route(r)->id, time(NULL));
    return request && request->file.status == REMOTE_METADATA_UNSUPPORTED;
}

static bool metadata_missing(const MetadataRequest *request, time_t now) {
    return request->state == META_DONE && request->expires > now &&
           request->file.status == REMOTE_METADATA_MISSING;
}

static const MetadataRequest *archive_metadata_locked(const Release *r) {
    if (!remote_archive_url(provider_link_url(r))) return NULL;
    const Release *live = r->remote_alias[0] ? release_find(r->id) : NULL;
    if (live) r = mirror_route(live);
    for (size_t i = 0; i < METADATA_LIMIT; i++) {
        const MetadataRequest *request = &metadata.requests[i];
        if (request->file.archive_requires_login && !strcmp(request->id, r->id)) return request;
    }
    return NULL;
}

bool remote_link_archive_requires_login_locked(const Release *r) {
    return archive_metadata_locked(r) != NULL;
}

static bool archive_blocked(const MetadataRequest *request, time_t now) {
    return request && request->file.archive_requires_login &&
        (!archive_account_signed_in() || (request->state == META_DONE && request->expires > now &&
                                          request->file.status == REMOTE_METADATA_ARCHIVE_LOGIN));
}

static bool provider_missing_locked(const Release *release) {
    if (!metadata.next_missing_expiry) return false;
    if (release->remote_alias[0]) {
        const Release *live = release_find(release->id);
        if (live) release = mirror_route(live);
    }
    time_t now = time(NULL);
    for (size_t i = 0; i < METADATA_LIMIT; i++) {
        const MetadataRequest *request = &metadata.requests[i];
        if (metadata_missing(request, now) && !strcmp(request->id, release->id)) return true;
    }
    return false;
}

bool remote_link_missing_locked(const Release *r) {
    return archive_blocked(archive_metadata_locked(r), time(NULL)) || provider_missing_locked(r);
}

bool remote_link_listed_locked(const Release *r) {
    /* Keep a covered missing provider discoverable so Details can check the
       cache, including when the account was connected after the provider check. */
    return !archive_blocked(archive_metadata_locked(r), time(NULL)) &&
        (!provider_missing_locked(r) || (debrid_link_covered_locked(r) &&
                                         debrid_size_allowed(remote_torbox_size_locked(r))));
}

static MetadataRequest *metadata_request_locked(const char *id, time_t now) {
    MetadataRequest *entry = NULL;
    for (size_t i = 0; i < METADATA_LIMIT; i++) {
        MetadataRequest *request = &metadata.requests[i];
        if (!strcmp(id, request->id)) {
            if (request->state != META_DONE || request->expires > now) return request;
            entry = request;
            break;
        }
        if (request->state == META_EMPTY || (request->state == META_DONE &&
            (!entry || (entry->state != META_EMPTY && request->expires < entry->expires)))) entry = request;
    }
    if (!entry) return NULL;
    if (metadata_missing(entry, now)) invalidate_locked();
    bool same = !strcmp(entry->id, id);
    RemoteFileMetadata previous = entry->file;
    int64_t previous_size = entry->mirror_size;
    cJSON_Delete(entry->public_links);
    *entry = (MetadataRequest){.state = META_QUEUED, .sequence = ++metadata.sequence};
    copy_text(entry->id, sizeof entry->id, id);
    if (same) {
        entry->file = previous;
        entry->mirror_size = previous_size;
    } else if ((previous_size || previous.filename[0]) && rebuild_mirrors_locked()) invalidate_locked();
    pthread_cond_signal(&metadata.changed);
    return entry;
}

static void metadata_done_locked(MetadataRequest *request, const RemoteFileMetadata *file) {
    bool size_changed = file->status == REMOTE_METADATA_FOUND && file->size > 0 &&
                        request->mirror_size != file->size;
    bool check_group = !strncmp(request->id, "rs-", 3) &&
        (size_changed || request->file.exact != file->exact || request->file.size != file->size ||
         strcmp(request->file.filename, file->filename) || strcmp(request->file.format, file->format) ||
         strcmp(request->file.compression, file->compression));
    if (size_changed) request->mirror_size = file->size;
    bool access_changed = request->file.archive_requires_login != file->archive_requires_login ||
        (request->file.status == REMOTE_METADATA_ARCHIVE_LOGIN) != (file->status == REMOTE_METADATA_ARCHIVE_LOGIN);
    request->file = *file;
    request->expires = time(NULL) + (file->size || file->filename[0] || file->status == REMOTE_METADATA_MISSING ? 1800 : 300);
    request->state = META_DONE;
    bool changed = check_group && rebuild_mirrors_locked();
    if (file->status == REMOTE_METADATA_MISSING) {
        if (!metadata.next_missing_expiry || request->expires < metadata.next_missing_expiry)
            metadata.next_missing_expiry = request->expires;
        changed = true;
    }
    if (changed || access_changed) invalidate_locked();
}

void remote_mark_missing_locked(const Release *release) {
    if (!release->id[0] || !source_enabled_locked(release)) return;
    const Release *live = release_find(release->id);
    if (live) release = mirror_route(live);
    MetadataRequest *request = metadata_request_locked(release->id, time(NULL));
    if (!request || metadata_missing(request, time(NULL))) return;
    const RemoteFileMetadata file = {.status = REMOTE_METADATA_MISSING, .attempted = true};
    cJSON_Delete(request->public_links);
    request->public_links = NULL;
    metadata_done_locked(request, &file);
}

const char *remote_library_filename_locked(const Release *release, bool request) {
    if (!remote_metadata_option(release)) return "";
    time_t now = time(NULL);
    MetadataRequest *entry = cached_metadata_locked(release->id, now);
    if (!entry && request && metadata.count) entry = metadata_request_locked(release->id, now);
    return entry && entry->state == META_DONE ? entry->file.filename : "";
}

static void metadata_snapshot(cJSON *views, cJSON *record, const Release *r, const MetadataRequest *request,
                              const char *group, bool visible) {
    cJSON *row = cJSON_CreateObject();
    if (!row) return;
    const RemoteFileMetadata *file = &request->file;
    bool done = request->state == META_DONE;
    const char *status = done ? remote_metadata_status(file->status) :
        request->state == META_LOADING ? "fetching" : "queued";
    cJSON_AddStringToObject(row, "id", r->id);
    cJSON_AddStringToObject(row, "source", r->remote_catalog_id);
    cJSON_AddStringToObject(row, "titleId", r->title_id);
    cJSON_AddStringToObject(row, "label", r->remote_label);
    cJSON_AddStringToObject(row, "mirrorGroup", group);
    cJSON_AddBoolToObject(row, "visible", visible);
    cJSON_AddBoolToObject(row, "metadataEligible", true);
    cJSON_AddStringToObject(row, "status", status);
    cJSON_AddBoolToObject(row, "getAttempted", file->attempted || request->state == META_LOADING);
    if (done) {
        cJSON_AddNumberToObject(row, "httpStatus", file->http_status);
        cJSON_AddStringToObject(row, "effectiveHost", file->effective_host);
        cJSON_AddNumberToObject(row, "sizeBytes", (double)file->size);
        cJSON_AddBoolToObject(row, "exact", file->exact);
        cJSON_AddNumberToObject(row, "sizeConfidence", file->confidence);
        cJSON *sizes = cJSON_AddArrayToObject(row, "sizeCandidates");
        for (unsigned i = 0; sizes && i < file->candidate_count; i++)
            cJSON_AddItemToArray(sizes, cJSON_CreateNumber((double)file->candidates[i]));
        if (request->public_links)
            cJSON_AddItemToObject(row, "links", cJSON_Duplicate(request->public_links, true));
    }
    cJSON_AddItemToArray(views, row);
    if (visible) cJSON_AddStringToObject(record, "status", status);
}

cJSON *remote_metadata_json_locked(const char *ids) {
    cJSON *root = cJSON_CreateObject();
    cJSON *files = cJSON_AddArrayToObject(root, "files");
    cJSON *views = cJSON_AddArrayToObject(root, "options");
    if (!files || !views) { cJSON_Delete(root); return NULL; }
    bool pending = false;
    time_t now = time(NULL);
    for (unsigned i = 0; metadata.count && ids && *ids && i < METADATA_REQUEST_LIMIT; i++) {
        char id[24];
        size_t length = strcspn(ids, ",");
        if (!length || length >= sizeof id) break;
        memcpy(id, ids, length);
        id[length] = 0;
        ids += length + (ids[length] == ',');
        const Release *release = release_find(id);
        if (!source_enabled_locked(release)) continue;
        release = mirror_route(release);
        if (!remote_metadata_option(release) && !*remote_mirror_group_locked(release)) continue;
        const Release *candidate = release;
        Release alternate;
        char after[sizeof alternate.id] = "";
        RemoteFileMetadata file = {0};
        Release route = {0};
        cJSON *row = cJSON_CreateObject();
        if (!row) continue;
        cJSON_AddStringToObject(row, "id", id);
        cJSON *hosts = cJSON_AddArrayToObject(row, "torboxHosts");
        unsigned mirrors = 0, selectable = 0, available = 0, best_rank = 0;
        bool unsupported = false, archive_login = false;
        bool group_pending = false, torbox_pending = false, torbox_cached = false, conflicting_size = false;
        do {
            mirrors++;
            MetadataRequest *request = cached_metadata_locked(candidate->id, now);
            if (!request && remote_metadata_option(candidate)) {
                request = metadata_request_locked(candidate->id, now);
                group_pending = true;
            }
            if (request) metadata_snapshot(views, row, candidate, request, remote_mirror_group_locked(release), candidate == release);
            if (archive_blocked(request, now)) { archive_login = true; continue; }
            const RemoteFileMetadata *current = request && request->state == META_DONE ? &request->file : NULL;
            if (current && current->status == REMOTE_METADATA_UNSUPPORTED) unsupported = true;
            bool direct = !current || (current->status != REMOTE_METADATA_MISSING &&
                                       current->status != REMOTE_METADATA_UNSUPPORTED);
            unsigned revision = current && current->status != REMOTE_METADATA_UNSUPPORTED
                ? debrid_cache_revision_locked(candidate) : 0;
            bool cached = false, undersized = false;
            if (revision) {
                if (request->torbox_revision != revision) {
                    request->torbox_revision = revision;
                    request->torbox_retry_at = 0;
                    request->torbox_cached = false;
                    request->torbox_size = 0;
                    request->torbox_state = META_QUEUED;
                    pthread_cond_signal(&metadata.changed);
                }
                torbox_pending |= request->torbox_state != META_DONE;
                undersized = !debrid_size_allowed(request->torbox_size);
                cached = request->torbox_cached && !undersized;
                torbox_cached |= cached;
            }
            if (!direct && !cached) continue;
            selectable++;
            char host[254];
            if (hosts && !undersized && !(request && request->file.archive_requires_login) &&
                remote_link_host(candidate, host, sizeof host)) {
                const cJSON *item;
                bool duplicate = false;
                cJSON_ArrayForEach(item, hosts) duplicate |= !strcmp(item->valuestring, host);
                if (!duplicate) cJSON_AddItemToArray(hosts, cJSON_CreateString(host));
            }
            if (!direct) continue;
            available++;
            unsigned rank = 1 + torbox_route_rank_locked(candidate);
            if (current && file.size && current->size && file.confidence == current->confidence &&
                (file.exact && current->exact ? file.size != current->size :
                    mirror_size_bucket(file.size) != mirror_size_bucket(current->size))) conflicting_size = true;
            if (rank > best_rank) {
                best_rank = rank;
                route = *candidate;
                file = current ? *current : (RemoteFileMetadata){0};
            }
        } while (next_mirror_locked(release, after, &alternate, true) &&
                 (copy_text(after, sizeof after, alternate.id), candidate = &alternate, true));
        pending |= group_pending || torbox_pending;
        cJSON_DeleteItemFromObjectCaseSensitive(row, "status");
        cJSON_AddStringToObject(row, "status", archive_login && !available ? "archive-login-required" : group_pending ? "fetching" :
            !available ? (unsupported ? "unsupported-format" : "missing") : remote_metadata_status(file.status));
        if (mirrors > 1) cJSON_AddNumberToObject(row, "mirrorCount", selectable);
        if (torbox_cached) cJSON_AddTrueToObject(row, "torboxCached");
        if (torbox_cached) {
            Release torbox_route;
            if (remote_torbox_route_locked(release, &torbox_route)) {
                int64_t size = remote_torbox_size_locked(&torbox_route);
                if (size) cJSON_AddNumberToObject(row, "torboxSizeBytes", (double)size);
            }
        }
        if (torbox_pending) cJSON_AddTrueToObject(row, "torboxPending");
        if (conflicting_size) cJSON_AddBoolToObject(row, "mirrorSizeConflict", true);
        if (route.id[0]) {
            cJSON_AddStringToObject(row, "provider", route.remote_label);
            cJSON_AddBoolToObject(row, "browserAvailable", remote_page_pending(&route));
            cJSON_AddBoolToObject(row, "directAvailable", !remote_page_pending(&route));
            if (route.remote_filename[0]) cJSON_AddStringToObject(row, "filenameHint", route.remote_filename);
            if (route.display_size) cJSON_AddNumberToObject(row, "sizeEstimateBytes", (double)route.display_size);
        }
        cJSON_AddNumberToObject(row, "sizeBytes", (double)(conflicting_size ? 0 : file.size));
        cJSON_AddBoolToObject(row, "exact", !conflicting_size && file.exact);
        const char *filename = file.filename[0] ? file.filename : route.filename;
        if (*filename) cJSON_AddStringToObject(row, "filename", filename);
        if (route.id[0]) catalog_add_resolved_version(row, &route, filename);
        if (file.format[0]) cJSON_AddStringToObject(row, "format", file.format);
        else if (route.format[0] && strcmp(route.format, "Unknown")) cJSON_AddStringToObject(row, "format", route.format);
        if (file.compression[0]) cJSON_AddStringToObject(row, "compression", file.compression);
        else if (route.compression[0]) cJSON_AddStringToObject(row, "compression", route.compression);
        if (file.size && !file.filename[0]) cJSON_AddBoolToObject(row, "sizeOnly", true);
        cJSON_AddItemToArray(files, row);
    }
    cJSON_AddBoolToObject(root, "pending", pending);
    cJSON_AddBoolToObject(root, "truncated", ids && *ids);
    return root;
}

static void *metadata_worker(void *unused) {
    (void)unused;
    pthread_mutex_lock(&orbit.mutex);
    while (!orbit.stop) {
        MetadataRequest *request = NULL, *cache = NULL;
        time_t now = time(NULL), wake = 0;
        for (size_t i = 0; i < METADATA_LIMIT; i++) {
            MetadataRequest *entry = &metadata.requests[i];
            if (entry->state == META_QUEUED) {
                request = entry;
                break;
            }
            if (entry->state == META_DONE && entry->torbox_state == META_QUEUED) {
                if (entry->torbox_retry_at > now) {
                    if (!wake || entry->torbox_retry_at < wake) wake = entry->torbox_retry_at;
                } else if (!cache) cache = entry;
            }
        }
        if (!request && cache) {
            cache->torbox_state = META_LOADING;
            unsigned sequence = cache->sequence, revision = cache->torbox_revision;
            const Release *release = release_find(cache->id);
            bool cached = false;
            int64_t size = 0;
            time_t retry_at = 0;
            if (cache->expires > time(NULL) && source_enabled_locked(release)) {
                Release candidate = *release;
                bool check_account_list = !candidate.size && !cache->file.exact;
                if (!candidate.size && cache->file.exact) candidate.size = cache->file.size;
                if (!candidate.filename[0])
                    copy_text(candidate.filename, sizeof candidate.filename, cache->file.filename);
                pthread_mutex_unlock(&orbit.mutex);
                cached = debrid_web_metadata(&candidate, revision, check_account_list, &size, &retry_at);
                pthread_mutex_lock(&orbit.mutex);
            }
            if (cache->sequence == sequence && cache->torbox_revision == revision) {
                cache->torbox_retry_at = retry_at;
                cache->torbox_state = retry_at ? META_QUEUED : META_DONE;
                cache->torbox_cached = cached;
                cache->torbox_size = size;
                if (!debrid_size_allowed(size) && metadata_missing(cache, time(NULL))) invalidate_locked();
            }
            continue;
        }
        if (!request) {
            if (wake) {
                struct timespec until = {.tv_sec = wake};
                pthread_cond_timedwait(&metadata.changed, &orbit.mutex, &until);
            } else pthread_cond_wait(&metadata.changed, &orbit.mutex);
            continue;
        }
        request->state = META_LOADING;
        unsigned sequence = request->sequence;
        RemoteFileMetadata file = {0};
        cJSON *links = NULL;
        const Release *release = release_find(request->id);
        if (source_enabled_locked(release)) {
            Release candidate = *release;
            pthread_mutex_unlock(&orbit.mutex);
            remote_download_metadata(&candidate, &file, &links);
            pthread_mutex_lock(&orbit.mutex);
        }
        if (request->state != META_LOADING || request->sequence != sequence) {
            cJSON_Delete(links);
            continue;
        }
        request->public_links = links;
        metadata_done_locked(request, &file);
    }
    pthread_mutex_unlock(&orbit.mutex);
    return NULL;
}

static void *worker(void *unused) {
    (void)unused;
    pthread_mutex_lock(&orbit.mutex);
    while (!orbit.stop) {
        time_t now = time(NULL);
        bool full = now >= remote.next;
        if (!full && !remote.empty_pending) {
            struct timespec deadline = {.tv_sec = remote.next};
            pthread_cond_timedwait(&remote.changed, &orbit.mutex, &deadline);
            continue;
        }
        remote.empty_pending = false;
        remote.busy = true;
        RemoteSource snapshots[SOURCE_COUNT];
        memcpy(snapshots, remote.sources, sizeof snapshots);
        pthread_mutex_unlock(&orbit.mutex);
        for (size_t i = 0; i < SOURCE_COUNT && !stopping(); i++) {
            const RemoteSource *source = &snapshots[i];
            if (!refreshable(source) || (!full && !needs_empty_retry(source))) continue;
            if (pspkg_source(source->id) && source->fetched &&
                now - source->fetched < PSPKG_REFRESH_INTERVAL) continue;
            refresh_one(source);
        }
        pthread_mutex_lock(&orbit.mutex);
        if (full) remote.next = time(NULL) + REFRESH_INTERVAL;
        remote.empty_after = refresh_clock() + REFRESH_COOLDOWN_MS;
        remote.busy = false;
    }
    pthread_mutex_unlock(&orbit.mutex);
    return NULL;
}

int remote_sources_start(void) {
    if (remote.cache_fd < 0) return -1;
    pthread_attr_t attr;
    if (pthread_attr_init(&attr)) return -1;
    int rc = pthread_attr_setstacksize(&attr, ORBIT_THREAD_STACK);
    pthread_mutex_lock(&orbit.mutex);
    if (!rc) rc = pthread_create(&remote.thread, &attr, worker, NULL);
    remote.started = rc == 0;
    if (remote.started)
        for (size_t i = 0; i < sizeof metadata.threads / sizeof *metadata.threads; i++)
            if (!pthread_create(&metadata.threads[metadata.count], &attr, metadata_worker, NULL))
                metadata.count++;
    pthread_mutex_unlock(&orbit.mutex);
    pthread_attr_destroy(&attr);
    return rc ? -1 : 0;
}

void remote_sources_stop(void) {
    pthread_mutex_lock(&orbit.mutex);
    pthread_cond_signal(&remote.changed);
    pthread_cond_broadcast(&metadata.changed);
    pthread_mutex_unlock(&orbit.mutex);
    if (remote.started) pthread_join(remote.thread, NULL);
    for (size_t i = 0; i < metadata.count; i++) pthread_join(metadata.threads[i], NULL);
    for (size_t i = 0; i < METADATA_LIMIT; i++) cJSON_Delete(metadata.requests[i].public_links);
    memset(metadata.requests, 0, sizeof metadata.requests);
    if (remote.cache_fd >= 0) close(remote.cache_fd);
    pthread_mutex_lock(&orbit.mutex);
    free(orbit.remote_releases);
    for (size_t i = 0; i < sizeof title_options / sizeof *title_options; i++) free(title_options[i].rows);
    memset(title_options, 0, sizeof title_options);
    padrino_catalog_clear();
    orbit.remote_releases = NULL;
    orbit.remote_release_count = 0;
    pthread_mutex_unlock(&orbit.mutex);
}
