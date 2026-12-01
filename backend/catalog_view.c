#include "orbit.h"

struct CatalogViewState {
    const cJSON *curated, *addons;
    const Release *releases, *remote;
    size_t release_count, remote_count;
    uint32_t firmware;
};

/* These pointers are borrowed until the caller releases orbit.mutex. */
struct CatalogViewState orbit_catalog_view_state_locked(void) {
    return (struct CatalogViewState){
        orbit.catalog, orbit.addons, orbit.releases, orbit.remote_releases,
        orbit.release_count, orbit.remote_release_count, orbit.firmware,
    };
}

uint32_t orbit_catalog_view_firmware_locked(void) { return orbit.firmware; }
const cJSON *orbit_catalog_view_curated_locked(void) { return orbit.catalog; }
