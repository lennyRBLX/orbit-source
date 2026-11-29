#include "remote_sources.h"
#include "pspkg.h"
#include "catalog_view.h"
#include "catalog_archive.h"
#include "archive_account.h"
#include "debrid.h"
#include "provider_network.h"

#include <ctype.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>

#define METADATA_LIMIT 512

/* Recognize legacy route IDs for downloads persisted by older builds. */
static const char *const known_sources[] = {
    CATALOG_ARCHIVE_SOURCE, "dlps", "pippo-exfat", "pfs", "evox-coreos", "zer0",
    PADRINO_SOURCE, PSPKG_PS5_SOURCE, PSPKG_PS4_SOURCE,
};
static unsigned long generation;

enum MetadataState { META_EMPTY, META_QUEUED, META_LOADING, META_DONE };
typedef struct {
    char id[24];
    enum MetadataState state;
    unsigned sequence;
    time_t expires;
    RemoteFileMetadata file;
    int64_t mirror_size; /* Last usable provider size, retained across temporary failures. */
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

static bool pspkg_source(const char *id) {
    return !strcmp(id, PSPKG_PS5_SOURCE) || !strcmp(id, PSPKG_PS4_SOURCE);
}

bool remote_source_enabled_locked(const Release *r) {
    for (size_t i = 0; i < sizeof known_sources / sizeof known_sources[0]; i++)
        if (!strcmp(known_sources[i], r->remote_catalog_id)) return true;
    return false;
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

unsigned long remote_sources_generation_locked(void) { return generation; }

static void invalidate_locked(void) {
    generation++;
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
    if (!order && a->type == MIRROR_URL) order = route_rank(b->release) - route_rank(a->release);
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
    Release selected_storage, file_storage;
    const Release *live = release_find_into_locked(selected->id, &selected_storage);
    const Release *other = release_find_into_locked(file->id, &file_storage);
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

static bool rebuild_mirrors_locked(void) {
    size_t count = orbit.remote_release_count;
    if (!count) return false;
    MirrorGroup *groups = calloc(count, sizeof *groups);
    MirrorEvidence *evidence = malloc(5 * count * sizeof *evidence);
    for (size_t i = 0; groups && i < count; i++) groups[i].release = &orbit.remote_releases[i];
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
                    .index = i};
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

cJSON *remote_sources_diagnostics_locked(void) {
    cJSON *root = cJSON_CreateObject();
    cJSON_AddNumberToObject(root, "count", 1);
    cJSON_AddNumberToObject(root, "entryCount", (double)catalog_archive_count_locked(false));
    cJSON_AddArrayToObject(root, "lastErrorCodes");
    return root;
}

/* Resolve an opaque UI token only within the selected game's archive records.
 * The initial provider page comes from the record, never from the request. */
bool remote_pspkg_discovery_locked(const char *game, const char *listing, Release *out) {
    if (!game || !*game || strlen(game) >= sizeof out->game_id || !listing || !*listing) return false;
    Release selected = {0};
    copy_text(selected.game_id, sizeof selected.game_id, game);
    const cJSON *record = catalog_archive_game_locked(game);
    const cJSON *indices = record ? catalog_pspkg_indices_locked(&selected) : NULL, *index;
    cJSON_ArrayForEach(index, indices) {
        const char *platform = json_text(index, "platform"), *id = json_text(index, "indexId");
        if ((strcmp(platform, "ps4") && strcmp(platform, "ps5")) ||
            !*id || strlen(id) > 12 || strspn(id, "0123456789") != strlen(id)) continue;
        char token[sizeof out->id];
        snprintf(token, sizeof token, "pspkg-%s-%s", platform, id);
        if (strcmp(listing, token)) continue;
        const char *page = json_text(index, "pageUrl");
        char actual_platform[4], actual_id[13];
        if (strncmp(page, "https://pspkg.com/", sizeof "https://pspkg.com/" - 1) ||
            !pspkg_download_page(page, selected.browser_url, sizeof selected.browser_url) ||
            !pspkg_page_identity(selected.browser_url, actual_platform, sizeof actual_platform,
                                 actual_id, sizeof actual_id) ||
            strcmp(platform, actual_platform) || strcmp(id, actual_id)) return false;
        copy_text(selected.id, sizeof selected.id, listing);
        copy_text(selected.source, sizeof selected.source, "remote");
        copy_text(selected.remote_catalog_id, sizeof selected.remote_catalog_id,
                  !strcmp(platform, "ps5") ? PSPKG_PS5_SOURCE : PSPKG_PS4_SOURCE);
        copy_text(selected.title, sizeof selected.title, json_text(record, "title"));
        copy_text(selected.platform, sizeof selected.platform, platform);
        /* The index ID is not a console title ID. Keep it safe for snapshots
         * of choices that don't reveal a title ID before download. */
        snprintf(selected.title_id, sizeof selected.title_id, "P%c%s", platform[2], id);
        copy_text(selected.format, sizeof selected.format, "Unknown");
        selected.remote_page = true;
        *out = selected;
        return true;
    }
    return false;
}

cJSON *remote_title_options_locked(const Release *selected) {
    if (!selected || selected->addon_id[0]) return NULL;
    cJSON *root = cJSON_CreateObject();
    if (!cJSON_AddArrayToObject(root, "releases") || !cJSON_AddArrayToObject(root, "pspkg")) {
        cJSON_Delete(root);
        return NULL;
    }
    cJSON_AddFalseToObject(root, "pspkgIndexed");
    cJSON_AddFalseToObject(root, "pspkgPending");
    return root;
}

void remote_archive_account_changed_locked(void) {
    bool mirror_sizes = false;
    for (size_t i = 0; i < METADATA_LIMIT; i++) {
        MetadataRequest *request = &metadata.requests[i];
        if (request->state == META_EMPTY) continue;
        Release storage;
        const Release *r = release_find_into_locked(request->id, &storage);
        if (!r || !remote_archive_url(provider_link_url(r))) continue;
        mirror_sizes |= request->mirror_size > 0;
        bool restricted = request->file.archive_requires_login;
        char id[sizeof request->id];
        copy_text(id, sizeof id, request->id);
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
    Release storage;
    const Release *live = release_find_into_locked(release->id, &storage);
    if (live) release = mirror_route(live);
    MetadataRequest *request = metadata_request_locked(release->id, time(NULL));
    if (!request || metadata_missing(request, time(NULL))) return;
    const RemoteFileMetadata file = {.status = REMOTE_METADATA_MISSING, .attempted = true};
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
        Release storage;
        const Release *release = release_find_into_locked(id, &storage);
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
            Release storage;
            const Release *release = release_find_into_locked(cache->id, &storage);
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
        Release storage;
        const Release *release = release_find_into_locked(request->id, &storage);
        if (source_enabled_locked(release) && !pspkg_source(release->remote_catalog_id)) {
            Release candidate = *release;
            pthread_mutex_unlock(&orbit.mutex);
            remote_download_metadata(&candidate, &file);
            pthread_mutex_lock(&orbit.mutex);
        }
        if (request->state != META_LOADING || request->sequence != sequence) continue;
        metadata_done_locked(request, &file);
    }
    pthread_mutex_unlock(&orbit.mutex);
    return NULL;
}

int remote_sources_start(void) {
    pthread_attr_t attr;
    if (pthread_attr_init(&attr)) return -1;
    int rc = pthread_attr_setstacksize(&attr, ORBIT_THREAD_STACK);
    pthread_mutex_lock(&orbit.mutex);
    if (!rc) {
        for (size_t i = 0; i < sizeof metadata.threads / sizeof *metadata.threads; i++)
            if (!pthread_create(&metadata.threads[metadata.count], &attr, metadata_worker, NULL))
                metadata.count++;
        if (!metadata.count) rc = -1;
    }
    pthread_mutex_unlock(&orbit.mutex);
    pthread_attr_destroy(&attr);
    return rc ? -1 : 0;
}

void remote_sources_stop(void) {
    pthread_mutex_lock(&orbit.mutex);
    pthread_cond_broadcast(&metadata.changed);
    pthread_mutex_unlock(&orbit.mutex);
    for (size_t i = 0; i < metadata.count; i++) pthread_join(metadata.threads[i], NULL);
    metadata.count = 0;
    memset(metadata.requests, 0, sizeof metadata.requests);
    pthread_mutex_lock(&orbit.mutex);
    free(orbit.remote_releases);
    orbit.remote_releases = NULL;
    orbit.remote_release_count = 0;
    pthread_mutex_unlock(&orbit.mutex);
}
