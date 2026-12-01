#include "catalog_archive.h"
#include "remote_sources.h"

/* Orbit's queue mutex pins the catalog rows and provider facts across the caller's lookup. */
const Release *orbit_library_catalog_at_locked(size_t index) {
    if (index < orbit.release_count) return &orbit.releases[index];
    index -= orbit.release_count;
    return index < orbit.remote_release_count ? &orbit.remote_releases[index] : NULL;
}

const char *orbit_library_catalog_filename_locked(const Release *release, bool request) {
    return remote_library_filename_locked(release, request);
}

bool orbit_library_catalog_link_missing_locked(const Release *release) {
    return remote_link_missing_locked(release);
}

const cJSON *orbit_library_catalog_game_locked(const char *title_id) {
    return catalog_archive_game_for_title_locked(title_id);
}

bool orbit_library_catalog_detail_locked(cJSON *detail, const Release *release) {
    return catalog_archive_detail_locked(detail, release);
}
