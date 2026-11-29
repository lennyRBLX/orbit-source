#include "library_versions.h"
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

static bool pspkg_choices_locked(const cJSON *game, const Release *title, const Release *listing,
                                 bool request, cJSON *choices, const char *selected, Release *file) {
    const cJSON *links = remote_library_pspkg_links_locked(listing, title, request), *link;
    size_t index = 0;
    cJSON_ArrayForEach(link, links) {
        Release build;
        char version[32];
        if (!remote_library_pspkg_build(listing, link, index++, &build) || !library_build_version(game, &build, version)) continue;
        if (choices) cJSON_AddItemToArray(choices, choice(&build, version));
        if (selected && !strcmp(selected, build.id)) { *file = build; return true; }
    }
    return false;
}

static void lookup_title(const cJSON *game, Release *title) {
    copy_text(title->title_id, sizeof title->title_id, json_text(game, "titleId"));
    copy_text(title->title, sizeof title->title, json_text(game, "title"));
    copy_text(title->platform, sizeof title->platform, json_text(game, "platform"));
}

bool library_pspkg_find_locked(const cJSON *game, const char *id, Release *file) {
    Release title = {0};
    lookup_title(game, &title);
    for (size_t i = 0; i < orbit.remote_release_count; i++)
        if (pspkg_choices_locked(game, &title, &orbit.remote_releases[i], false, NULL, id, file)) return true;
    return false;
}

/* Small display records outlive the provider cache's four Details slots. Only
 * the Library worker accesses these, and confirmation resolves the live ID. */
static cJSON *additional;
static unsigned long generation;

void library_version_cache_clear(void) {
    cJSON_Delete(additional);
    additional = NULL;
}

static void extra_choices_locked(const cJSON *game, bool request, cJSON *choices) {
    const char *key = json_text(game, "sourceKey");
    if (!*key) return;
    if (generation != remote_library_generation_locked()) {
        library_version_cache_clear();
        generation = remote_library_generation_locked();
    }
    if (!additional) additional = cJSON_CreateObject();
    cJSON *entry = cJSON_GetObjectItemCaseSensitive(additional, key);
    if (!entry || strcmp(json_text(entry, "edition"), json_text(game, "edition")) ||
        strcmp(json_text(entry, "title"), json_text(game, "title"))) {
        cJSON_DeleteItemFromObjectCaseSensitive(additional, key);
        entry = cJSON_AddObjectToObject(additional, key);
        cJSON_AddStringToObject(entry, "edition", json_text(game, "edition"));
        cJSON_AddStringToObject(entry, "title", json_text(game, "title"));
        cJSON *builds = cJSON_AddArrayToObject(entry, "builds");
        size_t count = 0;
        const Release *options = remote_library_options_locked(json_text(game, "titleId"), &count);
        for (size_t i = 0; i < count; i++) {
            const Release *r = &options[i];
            char version[32];
            if (!r->remote_alias[0] && source_enabled_locked(r) && release_find(r->id) == r &&
                !remote_link_missing_locked(r) && library_catalog_version_locked(game, r, request, version))
                cJSON_AddItemToArray(builds, choice(r, version));
        }
    }
    const cJSON *item;
    cJSON_ArrayForEach(item, cJSON_GetObjectItemCaseSensitive(entry, "builds"))
        cJSON_AddItemToArray(choices, cJSON_Duplicate(item, true));
}

/* Called on the Library worker. Metadata requests join the provider cache's
 * existing background queue. No downloads or install actions originate here. */
void library_version_choices(cJSON *games, bool request_metadata) {
    cJSON *game;
    if (request_metadata) library_version_cache_clear();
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
            if (!strcmp(r->remote_catalog_id, PSPKG_PS4_SOURCE) || !strcmp(r->remote_catalog_id, PSPKG_PS5_SOURCE)) {
                pspkg_choices_locked(game, &title, r, request_metadata, choices, NULL, NULL);
                continue;
            }
            if (strcmp(r->title_id, title.title_id) || strcmp(r->platform, title.platform) ||
                r->remote_alias[0] || !source_enabled_locked(r) || remote_link_missing_locked(r)) continue;
            char version[32];
            if (!library_catalog_version_locked(game, r, request_metadata, version)) continue;
            cJSON_AddItemToArray(choices, choice(r, version));
        }
        extra_choices_locked(game, request_metadata, choices);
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
