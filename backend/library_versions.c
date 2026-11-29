#include "library_versions.h"
#include "catalog_archive.h"
#include "remote_sources.h"
#include <ctype.h>
#include <string.h>
#include <strings.h>

bool library_numeric_version(const char *version) {
    if (!version || !*version || strlen(version) >= 32) return false;
    for (;;) {
        size_t digits = strspn(version, "0123456789");
        if (!digits) return false;
        version += digits;
        if (!*version) return true;
        if (*version++ != '.') return false;
    }
}

static bool agrees(const char *text, const char *id) {
    const char *found;
    while ((found = pspkg_title_id(text))) {
        if (strncasecmp(found, id, 9)) return false;
        text = found + 9;
    }
    return true;
}

static bool contains_term(const char *text, const char *term) {
    size_t n = strlen(term);
    for (const char *p = text; *p; p++)
        if ((p == text || !isalnum((unsigned char)p[-1])) && !strncasecmp(p, term, n) &&
            !isalnum((unsigned char)p[n])) return true;
    return false;
}

static bool edition_matches(const cJSON *game, const Release *r, const char *file) {
    const char *edition = json_text(game, "edition"), *title = json_text(game, "title");
    if (strcasecmp(edition, r->remote_edition) || (!*edition && strcasecmp(title, r->title))) return false;
    const char *editions[] = {"deluxe", "ultimate", "standard", "premium", "definitive", "complete edition",
                              "goty", "game of the year", "collector", "anniversary", "gold edition"};
    for (size_t i = 0; i < sizeof editions / sizeof *editions; i++)
        if ((contains_term(r->remote_label, editions[i]) || contains_term(file, editions[i]) ||
             contains_term(r->title, editions[i])) &&
            !contains_term(edition, editions[i]) && !contains_term(title, editions[i])) return false;
    return true;
}

/* A filename can include firmware requirements, years or more than one build.
 * Only an explicitly marked version is evidence here. */
static bool marked_version(const char *text, char out[32]) {
    for (const char *p = text; *p; p++) {
        if (tolower((unsigned char)*p) != 'v' || (p > text && isalnum((unsigned char)p[-1])) ||
            !isdigit((unsigned char)p[1])) continue;
        const char *begin = p + 1, *end = begin;
        do {
            end += strspn(end, "0123456789");
            if (*end != '.' || !isdigit((unsigned char)end[1]) || !strcasecmp(end, ".7z")) break;
            end++;
        } while (*end);
        size_t n = (size_t)(end - begin);
        if (n >= 32 || isalnum((unsigned char)*end)) return false;
        char value[32];
        memcpy(value, begin, n); value[n] = 0;
        if (*out && pspkg_compare_versions(value, out)) return false;
        copy_text(out, 32, value);
    }
    return true;
}

bool library_build_version(const cJSON *game, const Release *r, char version[32]) {
    const char *id = json_text(game, "titleId");
    version[0] = 0;
    if (!library_numeric_version(json_text(game, "version")) || !*id ||
        strcmp(id, r->title_id) || strcmp(json_text(game, "platform"), r->platform) ||
        !strcmp(r->platform, "unknown") || r->addon_id[0] || r->base_game_id[0] ||
        !strcmp(r->format, "Unknown") || !r->format[0]) return false;
    const char *file = r->remote_filename_synthetic ? "" : r->remote_filename[0] ? r->remote_filename : r->filename;
    if (!edition_matches(game, r, file) || !agrees(file, id) || !agrees(r->remote_label, id) || !agrees(r->remote_edition, id)) return false;
    /* A versioned update PKG alone cannot replace a deleted base. Require a
     * positive base/game label for a package, including packages in archives. */
    const char *kind = remote_pspkg_content_kind(r->remote_label, file, "", r->remote_edition);
    if (!strcmp(kind, "addon") || ((!strcmp(r->format, "PKG") || !strcmp(r->format, "FPKG")) &&
                                   strcmp(kind, "game"))) return false;
    if (r->remote_version[0]) {
        const char *raw = r->remote_version;
        if (*raw == 'v' || *raw == 'V') raw++;
        if (!library_numeric_version(raw)) return false;
        copy_text(version, 32, raw);
    }
    return marked_version(file, version) && marked_version(r->remote_label, version) &&
           marked_version(r->remote_edition, version) && version[0];
}

bool library_catalog_version_locked(const cJSON *game, const Release *r, bool request, char version[32]) {
    const char *file = remote_library_filename_locked(r, request);
    if (!*file) return library_build_version(game, r, version);
    Release resolved = *r;
    resolved.remote_filename_synthetic = false;
    copy_text(resolved.remote_filename, sizeof resolved.remote_filename, file);
    return library_build_version(game, &resolved, version);
}

static cJSON *choice(const Release *r, const char *version) {
    cJSON *item = cJSON_CreateObject();
    cJSON_AddStringToObject(item, "releaseId", r->id);
    cJSON_AddStringToObject(item, "version", version);
    cJSON_AddStringToObject(item, "format", r->format);
    cJSON_AddStringToObject(item, "provider", *r->remote_catalog_id ? r->remote_catalog_id : r->source);
    return item;
}

static void lookup_title(const cJSON *game, Release *title) {
    copy_text(title->title_id, sizeof title->title_id, json_text(game, "titleId"));
    copy_text(title->title, sizeof title->title, json_text(game, "title"));
    copy_text(title->platform, sizeof title->platform, json_text(game, "platform"));
}

static void archive_choices_locked(const cJSON *game, Release *title, bool request, cJSON *choices) {
    const cJSON *record = catalog_archive_game_for_title_locked(title->title_id);
    if (!record) return;
    copy_text(title->game_id, sizeof title->game_id, json_text(record, "id"));
    cJSON *detail = cJSON_CreateObject();
    if (!detail) return;
    cJSON *rows = cJSON_AddArrayToObject(detail, "releases");
    cJSON *indices = cJSON_AddArrayToObject(detail, "pspkg");
    if (rows && indices && catalog_archive_detail_locked(detail, title)) {
        const cJSON *row;
        cJSON_ArrayForEach(row, rows) {
            Release selected;
            const Release *release = release_find_into_locked(json_text(row, "id"), &selected);
            char version[32];
            if (release && source_enabled_locked(release) && !remote_link_missing_locked(release) &&
                library_catalog_version_locked(game, release, request, version))
                cJSON_AddItemToArray(choices, choice(release, version));
        }
    }
    cJSON_Delete(detail);
}

/* Called on the Library worker. Metadata requests join the provider cache's
 * existing background queue. No downloads or install actions originate here. */
void library_version_choices(cJSON *games, bool request_metadata) {
    cJSON *game;
    cJSON_ArrayForEach(game, games) {
        if (!library_numeric_version(json_text(game, "version"))) continue;
        const char *installed = json_text(game, "version");
        char best[32] = "";
        cJSON *choices = cJSON_AddArrayToObject(game, "versions");
        Release title = {0};
        lookup_title(game, &title);
        pthread_mutex_lock(&orbit.mutex);
        for (size_t i = 0; i < orbit.release_count + orbit.remote_release_count; i++) {
            const Release *r = i < orbit.release_count ? orbit.releases + i :
                               orbit.remote_releases + (i - orbit.release_count);
            if (strcmp(r->title_id, title.title_id) || strcmp(r->platform, title.platform) ||
                r->remote_alias[0] || !source_enabled_locked(r) || remote_link_missing_locked(r)) continue;
            char version[32];
            if (!library_catalog_version_locked(game, r, request_metadata, version)) continue;
            cJSON_AddItemToArray(choices, choice(r, version));
        }
        archive_choices_locked(game, &title, request_metadata, choices);
        pthread_mutex_unlock(&orbit.mutex);
        cJSON *option;
        cJSON_ArrayForEach(option, choices) {
            const char *version = json_text(option, "version");
            if (pspkg_compare_versions(version, installed) > 0 && pspkg_compare_versions(version, best) > 0)
                copy_text(best, sizeof best, version);
        }
        if (*best) cJSON_AddStringToObject(game, "availableVersion", best);
    }
}
