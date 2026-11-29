/* Decode orbit.catalog.v1 using bounded protobuf cursors. Large link strings
 * stay in the validated inflated buffers; selectors materialize one Release
 * each when Details, metadata, or the download queue asks for them. */
#include "catalog_archive.h"
#include "catalog_view.h"
#include "provider_network.h"
#include "pspkg.h"
#include "remote_sources.h"
#include <ctype.h>
#include <math.h>
#include <openssl/sha.h>
#include <stdio.h>
#include <stdlib.h>
#include <strings.h>
#include <zlib.h>

#define MAX_GAMES 16000U
#define MAX_GROUPS 20000U
#define MAX_FRANCHISES 2000U
#define MAX_LINKS 150000U
#define MAX_GAME_LINKS 2048U
#define MAX_INDEXES 32000U
#define MAX_FIELD 32768U
#define MAX_BROWSE_BYTES (32U << 20)
#define MAX_SAFE_INTEGER UINT64_C(9007199254740991)
#define NONE UINT32_MAX

const char *const catalog_archive_filenames[CATALOG_ARCHIVE_FILE_COUNT] = {
    "manifest.json", "games.pb.gz", "release_locations.pb.gz", "addons.pb.gz", "franchises.pb.gz"
};

typedef CatalogArchiveFile Wire;
typedef struct { unsigned number, type; uint64_t number_value; Wire bytes; } Field;

typedef struct {
    cJSON *metadata;
    uint32_t ordinaries[3];
    unsigned platforms;
} Game;

typedef struct {
    uint32_t game, next, first, count;
    unsigned platform, types;
    char *addon_id, *addon_title;
} Group;

typedef struct {
    Wire wire;
    char id[24];
    uint32_t group;
} Option;

typedef struct {
    char id[24];
    uint32_t game, group;
    unsigned platform;
} Anchor;

typedef struct {
    char *data;
    size_t size, capacity;
} BrowseJson;

struct CatalogArchive {
    CatalogArchiveManifest manifest;
    unsigned char *messages[4];
    Game *games, **games_by_id, **games_by_title;
    Group *groups;
    Option *options, **options_by_id;
    Anchor *anchors, **anchors_by_id;
    BrowseJson browse[2];
    size_t game_count, group_count, option_count, anchor_count;
    size_t index_count, link_count[2];
};

static CatalogArchive *active; /* orbit.mutex */

static bool take(Wire *wire, size_t count, Wire *slice) {
    if (count > wire->size) return false;
    *slice = (Wire){wire->data, count};
    wire->data += count;
    wire->size -= count;
    return true;
}

static bool varint(Wire *wire, uint64_t *out) {
    *out = 0;
    for (unsigned shift = 0; shift < 64 && wire->size; shift += 7) {
        unsigned char byte = *wire->data++;
        wire->size--;
        if (shift == 63 && byte > 1) return false;
        *out |= (uint64_t)(byte & 127) << shift;
        if (byte < 128) return true;
    }
    return false;
}

static bool field(Wire *wire, Field *out) {
    uint64_t tag, length;
    *out = (Field){0};
    if (!varint(wire, &tag) || tag >> 3 == 0 || tag >> 3 > 536870911) return false;
    out->number = (unsigned)(tag >> 3);
    out->type = (unsigned)(tag & 7);
    switch (out->type) {
    case 0: return varint(wire, &out->number_value);
    case 1: return take(wire, 8, &out->bytes);
    case 2: return varint(wire, &length) && length <= wire->size &&
            take(wire, (size_t)length, &out->bytes);
    case 5: return take(wire, 4, &out->bytes);
    default: return false;
    }
}

static bool read_string(Field f, char *out, size_t cap) {
    if (f.type != 2 || f.bytes.size >= cap || memchr(f.bytes.data, 0, f.bytes.size)) return false;
    memcpy(out, f.bytes.data, f.bytes.size);
    out[f.bytes.size] = 0;
    return utf8_text(out);
}

static bool text(cJSON *target, const char *key, Field f, bool array) {
    if (f.type != 2 || f.bytes.size > MAX_FIELD || memchr(f.bytes.data, 0, f.bytes.size)) return false;
    char *value = malloc(f.bytes.size + 1);
    if (!value) return false;
    memcpy(value, f.bytes.data, f.bytes.size);
    value[f.bytes.size] = 0;
    cJSON *string = utf8_text(value) ? cJSON_CreateString(value) : NULL;
    free(value);
    if (!string) return false;
    if (array ? cJSON_AddItemToArray(target, string) :
        (!cJSON_GetObjectItemCaseSensitive(target, key) && cJSON_AddItemToObject(target, key, string)))
        return true;
    cJSON_Delete(string);
    return false;
}

static bool number(cJSON *object, const char *key, double value) {
    return !cJSON_GetObjectItemCaseSensitive(object, key) &&
        cJSON_AddNumberToObject(object, key, value);
}

static const char *platform_name(unsigned platform) {
    return platform == 1 ? "ps4" : platform == 2 ? "ps5" : "";
}

static int platform_index(const char *platform) {
    return !strcmp(platform, "ps4") ? 1 : !strcmp(platform, "ps5") ? 2 : !*platform ? 0 : -1;
}

bool catalog_archive_identifier(const char *id) {
    return *id && strlen(id) < ORBIT_GAME_ID_CAP &&
           strlen(id) == strspn(id, "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_-");
}

static bool valid_title_id(const char *id, unsigned platform) {
    return strlen(id) == 9 && (!platform || !strncmp(id, platform == 1 ? "CUSA" : "PPSA", 4)) &&
           (!strncmp(id, "CUSA", 4) || !strncmp(id, "PPSA", 4)) &&
           strspn(id + 4, "0123456789") == 5;
}

static bool valid_hash(const char *hash) {
    return strlen(hash) == 64 && strspn(hash, "0123456789abcdef") == 64;
}

static bool asset_url(cJSON *item) {
    const char *url = cJSON_IsString(item) ? item->valuestring : "";
    if (!*url) return true;
    char encoded[2048];
    size_t used = 0;
    for (const char *p = url; *p; p++) {
        if (*p == ' ') {
            if (used + 3 >= sizeof encoded) return false;
            memcpy(encoded + used, "%20", 3);
            used += 3;
        } else {
            if (used + 1 >= sizeof encoded) return false;
            encoded[used++] = *p;
        }
    }
    encoded[used] = 0;
    if (!remote_https_url(encoded)) return false;
    return used == strlen(url) || cJSON_SetValuestring(item, encoded);
}

static bool copy_member(cJSON *target, const cJSON *source, const char *key) {
    const cJSON *item = cJSON_GetObjectItemCaseSensitive(source, key);
    if (!item) return true;
    cJSON *copy = cJSON_Duplicate(item, true);
    if (copy && cJSON_AddItemToObject(target, key, copy)) return true;
    cJSON_Delete(copy);
    return false;
}

static bool unsigned_json(const cJSON *object, const char *key, uint64_t maximum, uint64_t *value) {
    const cJSON *item = cJSON_GetObjectItemCaseSensitive(object, key);
    if (!cJSON_IsNumber(item) || !isfinite(item->valuedouble) || item->valuedouble < 0 ||
        item->valuedouble > (double)maximum || floor(item->valuedouble) != item->valuedouble) return false;
    *value = (uint64_t)item->valuedouble;
    return true;
}

bool catalog_archive_manifest(CatalogArchiveFile raw, CatalogArchiveManifest *manifest) {
    if (!raw.size || raw.size > CATALOG_ARCHIVE_MANIFEST_MAX || memchr(raw.data, 0, raw.size)) return false;
    char *string = malloc(raw.size + 1);
    if (!string) return false;
    memcpy(string, raw.data, raw.size);
    string[raw.size] = 0;
    const char *end;
    cJSON *json = cJSON_ParseWithLengthOpts(string, raw.size + 1, &end, true);
    bool ok = cJSON_IsObject(json) && end == string + raw.size;
    free(string);

    uint64_t schema, revision, probes, quantity;
    const cJSON *files = cJSON_GetObjectItemCaseSensitive(json, "files");
    const cJSON *counts = cJSON_GetObjectItemCaseSensitive(json, "counts");
    const char *hash = json_text(json, "sourceManifestSha256");
    *manifest = (CatalogArchiveManifest){0};
    ok = ok && cJSON_IsObject(files) && cJSON_IsObject(counts) && valid_hash(hash) &&
        unsigned_json(json, "schemaVersion", 1, &schema) && schema == 1 &&
        unsigned_json(json, "packagedAtUnixSeconds", UINT32_MAX, &revision) && revision > 0 &&
        unsigned_json(json, "probeRecords", MAX_LINKS, &probes);
    if (ok) {
        manifest->revision = (unsigned)revision;
        manifest->probe_count = (unsigned)probes;
        copy_text(manifest->source_hash, sizeof manifest->source_hash, hash);
    }

    static const char *const row_names[] = {"games", "releaseLocationGroups", "addons", "franchises"};
    static const size_t max_rows[] = {MAX_GAMES, MAX_GROUPS, MAX_GROUPS, MAX_FRANCHISES};
    for (size_t i = 0; ok && i < 4; i++) {
        const cJSON *spec = cJSON_GetObjectItemCaseSensitive(files, catalog_archive_filenames[i + 1]);
        const char *digest = json_text(spec, "sha256");
        ok = cJSON_IsObject(spec) && valid_hash(digest) &&
             unsigned_json(spec, "bytes", CATALOG_ARCHIVE_COMPRESSED_MAX, &quantity) && quantity > 0;
        if (!ok) break;
        manifest->files[i].size = (size_t)quantity;
        for (size_t j = 0; j < 32; j++) {
            char pair[] = {digest[j * 2], digest[j * 2 + 1], 0};
            manifest->files[i].hash[j] = (unsigned char)strtoul(pair, NULL, 16);
        }
        ok = unsigned_json(counts, row_names[i], max_rows[i], &quantity);
        if (ok) manifest->rows[i] = (size_t)quantity;
    }
    if (ok) ok = unsigned_json(counts, "releaseLinks", MAX_LINKS, &quantity);
    if (ok) manifest->links[0] = (size_t)quantity;
    if (ok) ok = unsigned_json(counts, "addonLinks", MAX_LINKS, &quantity);
    if (ok) manifest->links[1] = (size_t)quantity;
    if (ok) ok = unsigned_json(counts, "playStationPackageIndexes", MAX_INDEXES, &quantity);
    if (ok) manifest->pspkg_indexes = (size_t)quantity;
    cJSON_Delete(json);
    return ok && manifest->rows[0] && manifest->links[0] + manifest->links[1] <= MAX_LINKS;
}

static unsigned char *inflate_package(Wire compressed, size_t maximum, size_t *length) {
    if (compressed.size < 18 || compressed.data[0] != 31 || compressed.data[1] != 139) return NULL;
    const unsigned char *isize = compressed.data + compressed.size - 4;
    size_t size = (size_t)isize[0] | (size_t)isize[1] << 8 | (size_t)isize[2] << 16 | (size_t)isize[3] << 24;
    if (!size || size > maximum) return NULL;
    unsigned char *data = malloc(size);
    if (!data) return NULL;
    z_stream z = {.next_in = (unsigned char *)compressed.data, .avail_in = (uInt)compressed.size,
                  .next_out = data, .avail_out = (uInt)size};
    bool initialized = inflateInit2(&z, 15 + 16) == Z_OK;
    bool ok = initialized && inflate(&z, Z_FINISH) == Z_STREAM_END && z.total_out == size && !z.avail_in;
    if (initialized) inflateEnd(&z);
    if (!ok) { free(data); return NULL; }
    *length = size;
    return data;
}

static bool package_header(Wire wire, const CatalogArchiveManifest *manifest) {
    unsigned schema = 0, time = 0, probes = 0;
    char sha[65] = {0};
    while (wire.size) {
        Field f;
        if (!field(&wire, &f)) return false;
        switch (f.number) {
        case 1:
        case 3:
        case 4:
            if (f.type != 0 || f.number_value > UINT32_MAX) return false;
            if (f.number == 1) schema = (unsigned)f.number_value;
            if (f.number == 3) time = (unsigned)f.number_value;
            if (f.number == 4) probes = (unsigned)f.number_value;
            break;
        case 2: if (!read_string(f, sha, sizeof sha)) return false; break;
        }
    }
    return schema == 1 && time == manifest->revision && probes == manifest->probe_count &&
           !strcmp(sha, manifest->source_hash);
}

static bool index_metadata(Wire wire, cJSON *array, unsigned *platforms) {
    cJSON *index = cJSON_CreateObject();
    if (!index || !cJSON_AddItemToArray(array, index)) { cJSON_Delete(index); return false; }
    static const char *const keys[] = {NULL, "indexId", "platform", "catalogueTitle", "pageUrl"};
    while (wire.size) {
        Field f;
        if (!field(&wire, &f)) return false;
        if (f.number >= 1 && f.number <= 4 && !text(index, keys[f.number], f, false)) return false;
        if (f.number == 5 && (f.type != 0 || f.number_value > 4 ||
            !number(index, "confidence", (double)f.number_value))) return false;
    }
    const char *id = json_text(index, "indexId"), *p = json_text(index, "platform");
    const char *page = json_text(index, "pageUrl");
    char download[2048], page_platform[8], page_id[32];
    int platform = platform_index(p);
    if (platform < 1 || !pspkg_download_page(page, download, sizeof download) ||
        !pspkg_page_identity(download, page_platform, sizeof page_platform, page_id, sizeof page_id) ||
        strcmp(page_platform, p) || strcmp(page_id, id)) return false;
    *platforms |= 1U << (unsigned)platform;
    return true;
}

static bool game_metadata(CatalogArchive *archive, Wire wire) {
    Game *game = &archive->games[archive->game_count++];
    game->metadata = cJSON_CreateObject();
    cJSON *meta = game->metadata;
    cJSON *indices = cJSON_AddArrayToObject(meta, "packageIndexes");
    cJSON *ids = cJSON_AddArrayToObject(meta, "titleIds");
    cJSON *thumbs = cJSON_AddArrayToObject(meta, "thumbnailUrls");
    if (!indices || !ids || !thumbs) return false;
    for (size_t i = 0; i < 3; i++) game->ordinaries[i] = NONE;
    static const char *const strings[] = {
        NULL, "id", "title", "releaseDate", NULL, NULL, NULL, NULL, NULL, NULL,
        "iconUrl", NULL, "iconFallbackUrl", "metacriticCheckedAt", "completionHoursCheckedAt"
    };
    static const char *const hours[] = {"mainStoryHours", "mainPlusExtrasHours", "completionistHours"};
    while (wire.size) {
        Field f;
        if (!field(&wire, &f)) return false;
        if (f.number < sizeof strings / sizeof *strings && strings[f.number] &&
            !text(meta, strings[f.number], f, false)) return false;
        if (f.number == 4 && (f.type != 0 || f.number_value > 100 ||
            !number(meta, "metacriticScore", (double)f.number_value))) return false;
        if (f.number >= 5 && f.number <= 7) {
            if (f.type != 5) return false;
            uint32_t raw = (uint32_t)f.bytes.data[0] | (uint32_t)f.bytes.data[1] << 8 |
                           (uint32_t)f.bytes.data[2] << 16 | (uint32_t)f.bytes.data[3] << 24;
            float value;
            memcpy(&value, &raw, sizeof value);
            if (!isfinite(value) || value < 0 || value > 10000 || !number(meta, hours[f.number - 5], value))
                return false;
        }
        if (f.number == 8 && (f.type != 2 || archive->index_count++ >= archive->manifest.pspkg_indexes ||
            cJSON_GetArraySize(indices) >= 64 || !index_metadata(f.bytes, indices, &game->platforms))) return false;
        if (f.number == 9 && (cJSON_GetArraySize(ids) >= 64 || !text(ids, NULL, f, true))) return false;
        if (f.number == 11 && (cJSON_GetArraySize(thumbs) >= 64 || !text(thumbs, NULL, f, true))) return false;
    }
    cJSON *item;
    cJSON_ArrayForEach(item, ids) {
        if (!valid_title_id(item->valuestring, 0)) return false;
        game->platforms |= !strncmp(item->valuestring, "CUSA", 4) ? 2U : 4U;
    }
    cJSON_ArrayForEach(item, thumbs) if (!asset_url(item)) return false;
    const char *title = json_text(meta, "title");
    return catalog_archive_identifier(json_text(meta, "id")) && *title && strlen(title) < sizeof ((Release *)0)->title &&
           asset_url(cJSON_GetObjectItemCaseSensitive(meta, "iconUrl")) &&
           asset_url(cJSON_GetObjectItemCaseSensitive(meta, "iconFallbackUrl"));
}

static int by_game_id(const void *a, const void *b) {
    const Game *const *x = a, *const *y = b;
    return strcmp(json_text((*x)->metadata, "id"), json_text((*y)->metadata, "id"));
}

static int by_game_title(const void *a, const void *b) {
    const Game *const *x = a, *const *y = b;
    return strcmp(json_text((*x)->metadata, "title"), json_text((*y)->metadata, "title"));
}

static Game *game_by_id(const CatalogArchive *archive, const char *id) {
    if (!archive) return NULL;
    size_t lo = 0, hi = archive->game_count;
    while (lo < hi) {
        size_t mid = lo + (hi - lo) / 2;
        int sort = strcmp(id, json_text(archive->games_by_id[mid]->metadata, "id"));
        if (!sort) return archive->games_by_id[mid];
        if (sort < 0) hi = mid; else lo = mid + 1;
    }
    return NULL;
}

static const Game *game_by_index(const CatalogArchive *archive, const char *id, unsigned platform) {
    for (size_t i = 0; i < archive->game_count; i++) {
        const cJSON *index;
        cJSON_ArrayForEach(index, cJSON_GetObjectItemCaseSensitive(archive->games[i].metadata, "packageIndexes"))
            if (!strcmp(json_text(index, "indexId"), id) &&
                !strcmp(json_text(index, "platform"), platform_name(platform))) return &archive->games[i];
    }
    return NULL;
}

static const char *platform_title(const Game *game, unsigned platform) {
    const cJSON *id;
    cJSON_ArrayForEach(id, cJSON_GetObjectItemCaseSensitive(game->metadata, "titleIds"))
        if (valid_title_id(id->valuestring, platform)) return id->valuestring;
    return "";
}

static void base_release(Release *release, const Game *game, const Group *group, unsigned platform) {
    *release = (Release){0};
    copy_text(release->source, sizeof release->source, "remote");
    copy_text(release->remote_catalog_id, sizeof release->remote_catalog_id, CATALOG_ARCHIVE_SOURCE);
    const char *title = json_text(game->metadata, "title");
    const char *game_id = json_text(game->metadata, "id");
    if (group && group->addon_id) {
        copy_text(release->base_title, sizeof release->base_title, title);
        copy_text(release->base_game_id, sizeof release->base_game_id, game_id);
        game_id = group->addon_id;
        title = group->addon_title;
        copy_text(release->addon_id, sizeof release->addon_id, game_id);
        static const char *const types[] = {"dlc", "dlc", "backport", "fix", "mod", "cheat"};
        unsigned type = 0;
        while (type < 5 && !(group->types & (1U << type))) type++;
        copy_text(release->addon_type, sizeof release->addon_type, group->types ? types[type] : "dlc");
    }
    copy_text(release->game_id, sizeof release->game_id, game_id);
    copy_text(release->title, sizeof release->title, title);
    copy_text(release->title_id, sizeof release->title_id, platform_title(game, platform));
    copy_text(release->platform, sizeof release->platform, platform_name(platform));
    copy_text(release->format, sizeof release->format, "Unknown");
}

typedef struct {
    char url[2048], filename[160], version[32], extension[16];
    uint64_t size;
    bool estimate;
} Link;

static bool link_metadata(Wire wire, Link *link, cJSON *entry) {
    static const char *const strings[] = {
        NULL, NULL, "fileName", NULL, "gameVersion", "fileExtension", "catalogueSources",
        "metadataStatus", NULL, "metadataEvidence", "alternateFileNames", "alternateGameVersions"
    };
    cJSON *sources = NULL, *names = NULL, *versions = NULL;
    if (entry) {
        sources = cJSON_AddArrayToObject(entry, "catalogueSources");
        names = cJSON_AddArrayToObject(entry, "alternateFileNames");
        versions = cJSON_AddArrayToObject(entry, "alternateGameVersions");
        if (!sources || !names || !versions) return false;
    }
    while (wire.size) {
        Field f;
        if (!field(&wire, &f)) return false;
        switch (f.number) {
        case 1: if (!read_string(f, link->url, sizeof link->url)) return false; break;
        case 2: if (!read_string(f, link->filename, sizeof link->filename)) return false; break;
        case 3:
        case 8:
        case 12:
            if (f.type != 0 || f.number_value > (f.number == 12 ? 1 : MAX_SAFE_INTEGER)) return false;
            if (f.number == 3) link->size = f.number_value;
            if (f.number == 8 && entry && !number(entry, "probedAt", (double)f.number_value)) return false;
            if (f.number == 12) link->estimate = f.number_value != 0;
            break;
        case 4: if (!read_string(f, link->version, sizeof link->version)) return false; break;
        case 5: if (!read_string(f, link->extension, sizeof link->extension)) return false; break;
        }
        if (f.number < sizeof strings / sizeof *strings && strings[f.number]) {
            if (f.type != 2 || f.bytes.size > MAX_FIELD) return false;
            if (entry) {
                cJSON *array = f.number == 6 ? sources : f.number == 10 ? names : f.number == 11 ? versions : NULL;
                if (!text(array ? array : entry, strings[f.number], f, array != NULL)) return false;
            }
        }
    }
    return *link->url && (!entry || !link->size ||
        (number(entry, "cataloguedSizeBytes", (double)link->size) &&
         cJSON_AddBoolToObject(entry, "fileSizeIsEstimate", link->estimate)));
}

static bool mentions_title(const char *text, const char *id) {
    for (const char *at = strstr(text, id); at; at = strstr(at + 1, id))
        if ((at == text || !isalnum((unsigned char)at[-1])) && !isalnum((unsigned char)at[9]))
            return true;
    return false;
}

static const char *option_title(const Game *game, unsigned platform, const Link *link) {
    const cJSON *entry;
    const char *fallback = NULL, *matching = NULL;
    bool several = false;
    cJSON_ArrayForEach(entry, cJSON_GetObjectItemCaseSensitive(game->metadata, "titleIds")) {
        const char *id = entry->valuestring;
        if (!valid_title_id(id, platform)) continue;
        if (fallback && strcmp(fallback, id)) several = true;
        fallback = id;
        if (!mentions_title(link->filename, id) && !mentions_title(link->url, id)) continue;
        if (matching && strcmp(matching, id)) return "";
        matching = id;
    }
    return matching ? matching : !several && fallback ? fallback : "";
}

static bool option_release(const CatalogArchive *archive, const Option *option, Release *release, Link *link) {
    const Group *group = &archive->groups[option->group];
    const Game *game = &archive->games[group->game];
    base_release(release, game, group, group->platform);
    if (!link_metadata(option->wire, link, NULL)) return false;
    copy_text(release->title_id, sizeof release->title_id, option_title(game, group->platform, link));
    copy_text(release->remote_version, sizeof release->remote_version, link->version);
    return catalog_archive_route(release, link->url, link->filename, link->extension, link->size, link->estimate);
}

static bool package_index(Wire key, unsigned *kind, char *id, size_t cap, unsigned *platform) {
    char raw[8] = {0};
    while (key.size) {
        Field f;
        if (!field(&key, &f)) return false;
        if (f.number == 1) {
            if (f.type != 0 || f.number_value < 1 || f.number_value > 2) return false;
            *kind = (unsigned)f.number_value;
        }
        if (f.number == 2 && !read_string(f, id, cap)) return false;
        if (f.number == 3 && !read_string(f, raw, sizeof raw)) return false;
    }
    int parsed = platform_index(raw);
    if (!catalog_archive_identifier(id) || !*kind || parsed < 0) return false;
    *platform = (unsigned)parsed;
    return true;
}

static bool addon_types(Field f, unsigned *types) {
    if (f.type == 0) {
        if (f.number_value > 5) return false;
        *types |= 1U << (unsigned)f.number_value;
        return true;
    }
    if (f.type != 2) return false;
    while (f.bytes.size) {
        uint64_t type;
        if (!varint(&f.bytes, &type) || type > 5) return false;
        *types |= 1U << (unsigned)type;
    }
    return true;
}

static bool location_group(CatalogArchive *archive, Wire wire, bool addon) {
    uint32_t index = (uint32_t)archive->group_count++;
    Group *group = &archive->groups[index];
    group->first = (uint32_t)archive->option_count;
    group->next = NONE;
    char id[ORBIT_GAME_ID_CAP] = {0}, owner[ORBIT_GAME_ID_CAP] = {0}, title[128] = {0};
    unsigned kind = 0;
    Wire fields = wire;
    unsigned link_field = addon ? 5 : 3;
    while (fields.size) {
        Field f;
        if (!field(&fields, &f)) return false;
        if (f.number == 1 && (f.type != 2 || kind || !package_index(f.bytes, &kind, id, sizeof id, &group->platform)))
            return false;
        if (f.number == 2 && !read_string(f, owner, sizeof owner)) return false;
        if (addon && f.number == 3 && !read_string(f, title, sizeof title)) return false;
        if (addon && f.number == 4 && !addon_types(f, &group->types)) return false;
    }
    const Game *game = kind == 2 ? game_by_id(archive, id) : game_by_index(archive, id, group->platform);
    if (!game || (!addon && *owner && strcmp(owner, json_text(game->metadata, "id")))) return false;
    group->game = (uint32_t)(game - archive->games);
    Game *mutable_game = &archive->games[group->game];
    if (group->platform) mutable_game->platforms |= 1U << group->platform;
    if (addon) {
        if (!catalog_archive_identifier(owner) || !*title) return false;
        group->addon_id = strdup(owner);
        group->addon_title = strdup(title);
        if (!group->addon_id || !group->addon_title) return false;
    } else {
        group->next = mutable_game->ordinaries[group->platform];
        mutable_game->ordinaries[group->platform] = index;
    }

    while (wire.size) {
        Field f;
        if (!field(&wire, &f)) return false;
        if (f.number != link_field) continue;
        if (f.type != 2 || archive->link_count[addon]++ >= archive->manifest.links[addon] ||
            archive->option_count - group->first >= MAX_GAME_LINKS) return false;
        Option option = {.wire = f.bytes, .group = index};
        Link link = {0};
        Release release;
        if (!link_metadata(f.bytes, &link, NULL)) return false;
        base_release(&release, game, group, group->platform);
        if (!catalog_archive_route(&release, link.url, link.filename, link.extension, link.size, link.estimate))
            continue;
        copy_text(option.id, sizeof option.id, release.id);
        archive->options[archive->option_count++] = option;
        group->count++;
    }
    return true;
}

static bool franchise_group(CatalogArchive *archive, Wire wire) {
    cJSON *titles = cJSON_CreateArray();
    if (!titles) return false;
    char name[256] = {0};
    bool ok = true;
    while (ok && wire.size) {
        Field f;
        ok = field(&wire, &f);
        if (ok && f.number == 1) ok = read_string(f, name, sizeof name);
        if (ok && f.number == 2) ok = text(titles, NULL, f, true);
    }
    const cJSON *title;
    cJSON_ArrayForEach(title, titles) {
        if (!ok || !*name) { ok = false; break; }
        size_t lo = 0, hi = archive->game_count;
        while (lo < hi) {
            size_t mid = lo + (hi - lo) / 2;
            if (strcmp(json_text(archive->games_by_title[mid]->metadata, "title"), title->valuestring) < 0)
                lo = mid + 1;
            else hi = mid;
        }
        for (size_t i = lo; i < archive->game_count; i++) {
            cJSON *game = archive->games_by_title[i]->metadata;
            if (strcmp(json_text(game, "title"), title->valuestring)) break;
            cJSON *groups = cJSON_GetObjectItemCaseSensitive(game, "collections");
            if (!groups) groups = cJSON_AddArrayToObject(game, "collections");
            bool seen = false;
            const cJSON *entry;
            cJSON_ArrayForEach(entry, groups) if (!strcmp(entry->valuestring, name)) { seen = true; break; }
            if (!seen) {
                cJSON *entry = cJSON_CreateString(name);
                if (!entry || !cJSON_AddItemToArray(groups, entry)) {
                    cJSON_Delete(entry);
                    ok = false;
                    break;
                }
            }
        }
    }
    cJSON_Delete(titles);
    return ok && *name;
}

static bool open_package(CatalogArchive *archive, Wire compressed, unsigned part) {
    static const size_t limits[] = {12U << 20, 24U << 20, 12U << 20, 2U << 20};
    size_t size;
    archive->messages[part] = inflate_package(compressed, limits[part], &size);
    if (!archive->messages[part]) return false;
    Wire wire = {archive->messages[part], size};
    bool header = false;
    size_t rows = 0;
    while (wire.size) {
        Field f;
        if (!field(&wire, &f)) return false;
        if (f.number == 1) {
            if (header || f.type != 2 || !package_header(f.bytes, &archive->manifest)) return false;
            header = true;
        }
        if (f.number != 2) continue;
        if (f.type != 2 || rows++ >= archive->manifest.rows[part]) return false;
        if (part == 0 && !game_metadata(archive, f.bytes)) return false;
        if ((part == 1 || part == 2) && !location_group(archive, f.bytes, part == 2)) return false;
        if (part == 3 && !franchise_group(archive, f.bytes)) return false;
    }
    return header && rows == archive->manifest.rows[part];
}

static int by_option_id(const void *a, const void *b) {
    const Option *const *x = a, *const *y = b;
    int order = strcmp((*x)->id, (*y)->id);
    return order ? order : ((*x) > (*y)) - ((*x) < (*y));
}

static Option *option_by_id(const CatalogArchive *archive, const char *id) {
    size_t lo = 0, hi = archive->option_count;
    while (lo < hi) {
        size_t mid = lo + (hi - lo) / 2;
        if (strcmp(id, archive->options_by_id[mid]->id) > 0) lo = mid + 1;
        else hi = mid;
    }
    return lo < archive->option_count && !strcmp(id, archive->options_by_id[lo]->id) ?
        archive->options_by_id[lo] : NULL;
}

static int by_anchor_id(const void *a, const void *b) {
    const Anchor *const *x = a, *const *y = b;
    return strcmp((*x)->id, (*y)->id);
}

static Anchor *anchor_by_id(const CatalogArchive *archive, const char *id) {
    Anchor key;
    copy_text(key.id, sizeof key.id, id);
    Anchor *needle = &key;
    Anchor **match = bsearch(&needle, archive->anchors_by_id, archive->anchor_count,
                             sizeof *archive->anchors_by_id, by_anchor_id);
    return match ? *match : NULL;
}

static bool add_value(cJSON *array, const char *value) {
    cJSON *item = cJSON_CreateString(value);
    if (item && cJSON_AddItemToArray(array, item)) return true;
    cJSON_Delete(item);
    return false;
}

static bool unique_value(cJSON *array, const char *value) {
    const cJSON *item;
    cJSON_ArrayForEach(item, array) if (!strcmp(item->valuestring, value)) return true;
    return add_value(array, value);
}

static bool group_types(cJSON *entry, const Group *group) {
    static const char *const labels[] = {"unspecified", "dlc", "backport", "fix", "mod", "cheat"};
    cJSON *types = cJSON_AddArrayToObject(entry, "addonTypes");
    if (!types) return false;
    for (size_t i = 0; i < sizeof labels / sizeof *labels; i++)
        if ((group->types & (1U << i)) && !add_value(types, labels[i])) return false;
    return true;
}

static bool insights(cJSON *entry, const cJSON *game, unsigned p, bool full) {
    const cJSON *score = cJSON_GetObjectItemCaseSensitive(game, "metacriticScore");
    const char *const hours[] = {"mainStoryHours", "mainPlusExtrasHours", "completionistHours"};
    const cJSON *timings[3];
    bool any_time = false;
    for (size_t i = 0; i < 3; i++) {
        timings[i] = cJSON_GetObjectItemCaseSensitive(game, hours[i]);
        any_time |= timings[i] != NULL;
    }
    if (!score && !any_time) return true;
    cJSON *out = cJSON_AddObjectToObject(entry, "insights");
    if (!out) return false;
    if (score) {
        cJSON *critic = cJSON_AddObjectToObject(out, "metacritic");
        if (!critic || !number(critic, "score", score->valuedouble) ||
            !cJSON_AddStringToObject(critic, "platform", platform_name(p))) return false;
        if (full && !cJSON_AddStringToObject(critic, "checkedAt", json_text(game, "metacriticCheckedAt"))) return false;
    }
    if (any_time) {
        static const char *const minutes[] = {"mainMinutes", "extrasMinutes", "completionistMinutes"};
        cJSON *playtime = cJSON_AddObjectToObject(out, "howLongToBeat");
        if (!playtime) return false;
        for (size_t i = 0; i < 3; i++)
            if (timings[i] && !number(playtime, minutes[i], round(timings[i]->valuedouble * 60))) return false;
        if (full && !cJSON_AddStringToObject(playtime, "checkedAt", json_text(game, "completionHoursCheckedAt"))) return false;
    }
    return true;
}

static bool game_view(cJSON *entry, const Game *game, const Group *group, unsigned platform, bool full) {
    const cJSON *meta = game->metadata;
    if (!copy_member(entry, meta, "releaseDate") || !copy_member(entry, meta, "collections") ||
        !copy_member(entry, meta, "titleIds") || !insights(entry, meta, platform, full)) return false;
    if (group && group->addon_id && !group_types(entry, group)) return false;
    if (!full) return true;
    const char *id = json_text(meta, "id");
    char route[ORBIT_GAME_ID_CAP + 64];
    snprintf(route, sizeof route, "/api/v1/art/%s/cover", id);
    if ((*json_text(meta, "iconUrl") || *json_text(meta, "iconFallbackUrl")) &&
        !cJSON_AddStringToObject(entry, "cover", route)) return false;
    if (*json_text(meta, "iconFallbackUrl") &&
        !cJSON_AddStringToObject(entry, "coverFallback", json_text(meta, "iconFallbackUrl"))) return false;
    return cJSON_AddStringToObject(entry, "artworkLayout", "ambient") != NULL;
}

static unsigned pspkg_count(const Game *game, unsigned platform) {
    unsigned count = 0;
    const cJSON *index;
    cJSON_ArrayForEach(index, cJSON_GetObjectItemCaseSensitive(game->metadata, "packageIndexes"))
        if (!platform || !strcmp(json_text(index, "platform"), platform_name(platform))) count++;
    return count;
}

typedef struct {
    cJSON *formats, *sources, *hosts, *facets;
    uint64_t min_size;
} BrowseFacets;

static unsigned size_mask(uint64_t size) {
    if (!size) return 0;
    if (size < UINT64_C(10000000000)) return 1;
    if (size < UINT64_C(50000000000)) return 2;
    if (size < UINT64_C(100000000000)) return 4;
    return 8;
}

static const char *tuple_text(const cJSON *item, int index) {
    const cJSON *value = cJSON_GetArrayItem(item, index);
    return cJSON_IsString(value) ? value->valuestring : "";
}

static bool browse_facet(BrowseFacets *out, const Release *release, const char *host, uint64_t size) {
    const char *const values[] = {release->format, release->compression, release->source, host};
    if (!unique_value(out->formats, release->format) ||
        (*release->compression && !unique_value(out->formats, release->compression)) ||
        !unique_value(out->sources, release->source) || (*host && !unique_value(out->hosts, host))) return false;
    if (size && (!out->min_size || size < out->min_size)) out->min_size = size;
    unsigned mask = size_mask(size);
    cJSON *facet;
    cJSON_ArrayForEach(facet, out->facets) {
        if (!strcmp(tuple_text(facet, 0), values[0]) && !strcmp(tuple_text(facet, 1), values[1]) &&
            !strcmp(tuple_text(facet, 2), values[2]) && !strcmp(tuple_text(facet, 3), values[3])) {
            cJSON *bits = cJSON_GetArrayItem(facet, 4);
            cJSON_SetNumberValue(bits, ((unsigned)bits->valueint | mask));
            return true;
        }
    }
    facet = cJSON_CreateArray();
    if (!facet || !cJSON_AddItemToArray(out->facets, facet)) { cJSON_Delete(facet); return false; }
    for (size_t i = 0; i < sizeof values / sizeof *values; i++)
        if (!add_value(facet, values[i])) return false;
    cJSON *bits = cJSON_CreateNumber(mask);
    if (!bits || !cJSON_AddItemToArray(facet, bits)) { cJSON_Delete(bits); return false; }
    return true;
}

static bool visit_group(const CatalogArchive *archive, const Group *group, BrowseFacets *facets,
                        cJSON *choices, size_t *count) {
    for (size_t i = group->first; i < group->first + group->count; i++) {
        const Option *option = &archive->options[i];
        if (option != option_by_id(archive, option->id)) continue;
        Release release;
        Link link = {0};
        if (!option_release(archive, option, &release, &link)) return false;
        if (++*count > MAX_GAME_LINKS) return false;
        char host[254] = {0};
        remote_link_host(&release, host, sizeof host);
        if (choices) {
            if (!remote_link_listed_locked(&release)) continue;
            if (*host && strlen(host) < sizeof release.remote_label)
                copy_text(release.remote_label, sizeof release.remote_label, host);
            cJSON *entry = catalog_remote_choice_locked(&release, NULL, 0);
            const Game *game = &archive->games[group->game];
            Link metadata = {0};
            if (!entry || !link_metadata(option->wire, &metadata, entry) ||
                (link.size && !link.estimate && release.display_size &&
                 !cJSON_AddTrueToObject(entry, "sizeEstimateExact")) ||
                !game_view(entry, game, group, group->platform, false) ||
                !cJSON_AddItemToArray(choices, entry)) {
                cJSON_Delete(entry);
                return false;
            }
        } else if (!browse_facet(facets, &release, host, link.size)) return false;
    }
    return true;
}

static bool visit_options(const CatalogArchive *archive, const Game *game, const Group *addon, unsigned platform,
                          BrowseFacets *facets, cJSON *choices, size_t *count) {
    if (addon) return visit_group(archive, addon, facets, choices, count);
    for (unsigned p = 0; p < 3; p++) {
        if (p && p != platform) continue;
        for (uint32_t next = game->ordinaries[p]; next != NONE; next = archive->groups[next].next)
            if (!visit_group(archive, &archive->groups[next], facets, choices, count)) return false;
    }
    return true;
}

static bool json_append(BrowseJson *out, const char *data, size_t size) {
    if (size > MAX_BROWSE_BYTES - out->size) return false;
    size_t needed = out->size + size + 1;
    if (needed > out->capacity) {
        size_t capacity = out->capacity ? out->capacity * 2 : 4096;
        if (capacity < needed) capacity = needed;
        if (capacity > MAX_BROWSE_BYTES + 1) capacity = MAX_BROWSE_BYTES + 1;
        char *next = realloc(out->data, capacity);
        if (!next) return false;
        out->data = next;
        out->capacity = capacity;
    }
    memcpy(out->data + out->size, data, size);
    out->size += size;
    out->data[out->size] = 0;
    return true;
}

static void anchor_identity(Release *release) {
    char data[ORBIT_GAME_ID_CAP + 24];
    snprintf(data, sizeof data, "%s\n%s\n%s", release->addon_id[0] ? "addon" : "game",
             release->platform, release->game_id);
    unsigned char digest[SHA256_DIGEST_LENGTH];
    SHA256((const unsigned char *)data, strlen(data), digest);
    copy_text(release->id, sizeof release->id, "pc-");
    for (size_t i = 0; i < 10; i++) snprintf(release->id + 3 + 2 * i, 3, "%02x", digest[i]);
}

static bool add_anchor(CatalogArchive *archive, const Game *game, const Group *group, unsigned platform) {
    Release release;
    base_release(&release, game, group, platform);
    anchor_identity(&release);
    Anchor *anchor = &archive->anchors[archive->anchor_count++];
    copy_text(anchor->id, sizeof anchor->id, release.id);
    anchor->game = (uint32_t)(game - archive->games);
    anchor->group = group ? (uint32_t)(group - archive->groups) : NONE;
    anchor->platform = platform;

    cJSON *entry = cJSON_CreateObject();
    if (!entry) return false;
    bool ok = cJSON_AddStringToObject(entry, "id", release.id) &&
        cJSON_AddStringToObject(entry, "gameId", release.game_id) &&
        cJSON_AddStringToObject(entry, "title", release.title) &&
        cJSON_AddStringToObject(entry, "platform", release.platform) &&
        cJSON_AddStringToObject(entry, "titleId", release.title_id) &&
        cJSON_AddStringToObject(entry, "format", "Unknown") &&
        cJSON_AddStringToObject(entry, "sourceId", "remote") &&
        cJSON_AddTrueToObject(entry, "catalogueOnly") &&
        game_view(entry, game, group, platform, false);
    if (ok && group) ok = cJSON_AddStringToObject(entry, "addonId", release.addon_id) &&
        cJSON_AddStringToObject(entry, "baseGameId", release.base_game_id) &&
        cJSON_AddStringToObject(entry, "baseGameTitle", release.base_title) &&
        cJSON_AddStringToObject(entry, "addonType", release.addon_type);

    size_t count = 0;
    BrowseFacets facets = {
        .formats = cJSON_AddArrayToObject(entry, "downloadFormats"),
        .sources = cJSON_AddArrayToObject(entry, "downloadSources"),
        .hosts = cJSON_AddArrayToObject(entry, "downloadHosts"),
        .facets = cJSON_AddArrayToObject(entry, "downloadFacets")
    };
    ok = ok && facets.formats && facets.sources && facets.hosts && facets.facets &&
        visit_options(archive, game, group, platform, &facets, NULL, &count) &&
        number(entry, "downloadCount", (double)count) &&
        (group || number(entry, "pspkgIndexCount", pspkg_count(game, platform))) &&
        (!facets.min_size || number(entry, "sizeEstimateBytes", (double)facets.min_size));
    char *row = ok ? cJSON_PrintUnformatted(entry) : NULL;
    cJSON_Delete(entry);
    if (!row) return false;
    BrowseJson *out = &archive->browse[group != NULL];
    ok = (!out->size || json_append(out, ",", 1)) && json_append(out, row, strlen(row));
    free(row);
    return ok;
}

CatalogArchive *catalog_archive_decode(const CatalogArchiveFile files[CATALOG_ARCHIVE_FILE_COUNT],
                                      const CatalogArchiveManifest *manifest) {
    CatalogArchive *archive = calloc(1, sizeof *archive);
    if (!archive) return NULL;
    archive->manifest = *manifest;
    size_t games = manifest->rows[0], groups = manifest->rows[1] + manifest->rows[2];
    size_t links = manifest->links[0] + manifest->links[1], anchors = 2 * games + manifest->rows[2];
    archive->games = calloc(games, sizeof *archive->games);
    archive->games_by_id = calloc(games, sizeof *archive->games_by_id);
    archive->games_by_title = calloc(games, sizeof *archive->games_by_title);
    archive->groups = calloc(groups ? groups : 1, sizeof *archive->groups);
    archive->options = calloc(links ? links : 1, sizeof *archive->options);
    archive->options_by_id = calloc(links ? links : 1, sizeof *archive->options_by_id);
    archive->anchors = calloc(anchors, sizeof *archive->anchors);
    archive->anchors_by_id = calloc(anchors, sizeof *archive->anchors_by_id);
    if (!archive->games || !archive->games_by_id || !archive->games_by_title ||
        !archive->groups || !archive->options || !archive->options_by_id ||
        !archive->anchors || !archive->anchors_by_id) goto failed;

    for (size_t i = 0; i < 4; i++) {
        unsigned char digest[SHA256_DIGEST_LENGTH];
        Wire file = files[i + 1];
        if (file.size != manifest->files[i].size || !SHA256(file.data, file.size, digest) ||
            memcmp(digest, manifest->files[i].hash, sizeof digest)) goto failed;
    }
    if (!open_package(archive, files[1], 0) || archive->index_count != manifest->pspkg_indexes) goto failed;
    for (size_t i = 0; i < games; i++)
        archive->games_by_title[i] = archive->games_by_id[i] = &archive->games[i];
    qsort(archive->games_by_id, games, sizeof *archive->games_by_id, by_game_id);
    qsort(archive->games_by_title, games, sizeof *archive->games_by_title, by_game_title);
    for (size_t i = 1; i < games; i++)
        if (!by_game_id(&archive->games_by_id[i - 1], &archive->games_by_id[i])) goto failed;

    if (!open_package(archive, files[2], 1) || archive->link_count[0] != manifest->links[0] ||
        !open_package(archive, files[3], 2) || archive->link_count[1] != manifest->links[1] ||
        !open_package(archive, files[4], 3)) goto failed;

    free(archive->messages[0]); archive->messages[0] = NULL;
    free(archive->messages[3]); archive->messages[3] = NULL;
    free(archive->games_by_title); archive->games_by_title = NULL;
    for (size_t i = 0; i < archive->option_count; i++) archive->options_by_id[i] = &archive->options[i];
    qsort(archive->options_by_id, archive->option_count, sizeof *archive->options_by_id, by_option_id);
    for (size_t i = 0; i < games; i++) {
        const Game *game = &archive->games[i];
        unsigned platforms = game->platforms ? game->platforms : 1;
        for (unsigned p = 0; p < 3; p++)
            if ((platforms & (1U << p)) && !add_anchor(archive, game, NULL, p)) goto failed;
    }
    for (size_t i = manifest->rows[1]; i < groups; i++) {
        const Group *group = &archive->groups[i];
        if (!add_anchor(archive, &archive->games[group->game], group, group->platform)) goto failed;
    }
    for (size_t i = 0; i < archive->anchor_count; i++) archive->anchors_by_id[i] = &archive->anchors[i];
    qsort(archive->anchors_by_id, archive->anchor_count, sizeof *archive->anchors_by_id, by_anchor_id);
    for (size_t i = 1; i < archive->anchor_count; i++)
        if (!by_anchor_id(&archive->anchors_by_id[i - 1], &archive->anchors_by_id[i])) goto failed;
    return archive;
failed:
    catalog_archive_free(archive);
    return NULL;
}

void catalog_archive_free(CatalogArchive *archive) {
    if (!archive) return;
    for (size_t i = 0; i < archive->game_count; i++) cJSON_Delete(archive->games[i].metadata);
    for (size_t i = 0; i < archive->group_count; i++) {
        free(archive->groups[i].addon_id);
        free(archive->groups[i].addon_title);
    }
    for (size_t i = 0; i < 4; i++) free(archive->messages[i]);
    free(archive->browse[0].data);
    free(archive->browse[1].data);
    free(archive->games);
    free(archive->games_by_id);
    free(archive->games_by_title);
    free(archive->groups);
    free(archive->options);
    free(archive->options_by_id);
    free(archive->anchors);
    free(archive->anchors_by_id);
    free(archive);
}

CatalogArchive *catalog_archive_replace_locked(CatalogArchive *archive) {
    CatalogArchive *old = active;
    active = archive;
    orbit.catalog_revision = archive ? archive->manifest.revision : 0;
    catalog_replaced_locked();
    return old;
}

bool catalog_archive_matches_locked(const CatalogArchiveManifest *manifest) {
    if (!active) return false;
    const CatalogArchiveManifest *current = &active->manifest;
    if (current->revision != manifest->revision || current->probe_count != manifest->probe_count ||
        current->pspkg_indexes != manifest->pspkg_indexes || strcmp(current->source_hash, manifest->source_hash) ||
        memcmp(current->rows, manifest->rows, sizeof current->rows) ||
        memcmp(current->links, manifest->links, sizeof current->links)) return false;
    for (size_t i = 0; i < 4; i++)
        if (current->files[i].size != manifest->files[i].size ||
            memcmp(current->files[i].hash, manifest->files[i].hash, sizeof current->files[i].hash))
            return false;
    return true;
}

size_t catalog_archive_count_locked(bool addons) {
    return active ? active->manifest.rows[addons ? 2 : 0] : 0;
}

const char *catalog_archive_rows_locked(bool addons, size_t *length) {
    *length = active ? active->browse[addons].size : 0;
    return *length ? active->browse[addons].data : NULL;
}

const cJSON *catalog_archive_game_locked(const char *id) {
    const Game *game = game_by_id(active, id);
    return game ? game->metadata : NULL;
}

const cJSON *catalog_archive_game_for_title_locked(const char *title_id) {
    if (!active || !valid_title_id(title_id, 0)) return NULL;
    const cJSON *match = NULL;
    for (size_t i = 0; i < active->game_count; i++) {
        const cJSON *game = active->games[i].metadata;
        const cJSON *id;
        cJSON_ArrayForEach(id, cJSON_GetObjectItemCaseSensitive(game, "titleIds")) {
            if (strcmp(id->valuestring, title_id)) continue;
            if (match && match != game) return NULL;
            match = game;
            break;
        }
    }
    return match;
}

const cJSON *catalog_pspkg_indices_locked(const Release *selected) {
    const char *id = selected->base_game_id[0] ? selected->base_game_id : selected->game_id;
    return cJSON_GetObjectItemCaseSensitive(catalog_archive_game_locked(id), "packageIndexes");
}

static void read_anchor(Release *release, const Anchor *anchor) {
    const Group *group = anchor->group != NONE ? &active->groups[anchor->group] : NULL;
    base_release(release, &active->games[anchor->game], group, anchor->platform);
    copy_text(release->id, sizeof release->id, anchor->id);
    release->source[0] = 0; /* Browse anchors are never download identities. */
}

bool catalog_archive_find_locked(const char *id, Release *release) {
    if (!active || !id) return false;
    if (!strncmp(id, "pc-", 3) && strlen(id) == 23) {
        const Anchor *anchor = anchor_by_id(active, id);
        if (!anchor) return false;
        read_anchor(release, anchor);
        return true;
    }
    if (strncmp(id, "rs-pb-", 6) || strlen(id) != 22) return false;
    const Option *option = option_by_id(active, id);
    Link link = {0};
    return option && option_release(active, option, release, &link);
}

static const Group *selected_group(const Release *release) {
    if (!release->addon_id[0]) return NULL;
    const Anchor *anchor = anchor_by_id(active, release->id);
    if (anchor && anchor->group != NONE) return &active->groups[anchor->group];
    const Option *option = option_by_id(active, release->id);
    return option ? &active->groups[option->group] : NULL;
}

bool catalog_archive_detail_locked(cJSON *detail, const Release *selected) {
    if (!detail || !selected || !active) return true;
    const char *id = selected->base_game_id[0] ? selected->base_game_id : selected->game_id;
    const Game *game = game_by_id(active, id);
    if (!game) return true;
    int platform = platform_index(selected->platform);
    if (platform < 0) platform = 0;
    const Group *group = selected_group(selected);
    cJSON *choices = cJSON_GetObjectItemCaseSensitive(detail, "releases");
    cJSON *pspkg = cJSON_GetObjectItemCaseSensitive(detail, "pspkg");
    size_t count = (size_t)cJSON_GetArraySize(choices);
    const cJSON *index;
    bool indexed = false;
    if (!group) cJSON_ArrayForEach(index, catalog_pspkg_indices_locked(selected)) {
        if (platform && strcmp(json_text(index, "platform"), selected->platform)) continue;
        cJSON *row = cJSON_CreateObject();
        char listing[64];
        snprintf(listing, sizeof listing, "pspkg-%s-%s", json_text(index, "platform"), json_text(index, "indexId"));
        if (!row || !cJSON_AddStringToObject(row, "id", listing) ||
            !cJSON_AddStringToObject(row, "title", json_text(index, "catalogueTitle")) ||
            !cJSON_AddStringToObject(row, "platform", json_text(index, "platform")) ||
            !cJSON_AddFalseToObject(row, "titleIdMatch") || !cJSON_AddItemToArray(pspkg, row)) {
            cJSON_Delete(row);
            return false;
        }
        indexed = true;
    }
    cJSON_DeleteItemFromObjectCaseSensitive(detail, "pspkgIndexed");
    return cJSON_AddBoolToObject(detail, "pspkgIndexed", indexed) &&
        copy_member(detail, game->metadata, "thumbnailUrls") &&
        visit_options(active, game, group, (unsigned)platform, NULL, choices, &count);
}

cJSON *catalog_archive_page_locked(const char *ids) {
    cJSON *root = cJSON_CreateObject();
    cJSON *games = cJSON_AddArrayToObject(root, "games");
    if (!games) { cJSON_Delete(root); return NULL; }
    for (const char *start = ids; active && start && *start;) {
        const char *end = strchr(start, ',');
        size_t n = end ? (size_t)(end - start) : strlen(start);
        char id[24];
        if (n == sizeof id - 1) {
            memcpy(id, start, n);
            id[n] = 0;
            const Anchor *anchor = anchor_by_id(active, id);
            if (anchor) {
                Release release;
                read_anchor(&release, anchor);
                cJSON *entry = cJSON_CreateObject();
                const Game *game = &active->games[anchor->game];
                const Group *group = anchor->group != NONE ? &active->groups[anchor->group] : NULL;
                if (!entry || !cJSON_AddStringToObject(entry, "id", id) ||
                    !cJSON_AddStringToObject(entry, "gameId", release.game_id) ||
                    !cJSON_AddStringToObject(entry, "title", release.title) ||
                    !cJSON_AddStringToObject(entry, "platform", release.platform) ||
                    !cJSON_AddStringToObject(entry, "titleId", release.title_id) ||
                    !game_view(entry, game, group, anchor->platform, true) ||
                    !cJSON_AddItemToArray(games, entry)) {
                    cJSON_Delete(entry);
                    cJSON_Delete(root);
                    return NULL;
                }
            }
        }
        start = end ? end + 1 : NULL;
    }
    return root;
}
