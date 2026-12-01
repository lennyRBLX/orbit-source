#include "orbit.h"

void orbit_catalog_install_initial(cJSON *catalog, cJSON *addons, const Release *diagnostic) {
    orbit.catalog = catalog;
    orbit.addons = addons;
    orbit.releases[0] = *diagnostic;
    orbit.release_count = 1;
}

const char *orbit_catalog_user_agent(void) { return "Orbit-Store/" ORBIT_VERSION; }

bool orbit_catalog_startup_complete(void) { return orbit.startup_complete; }
unsigned orbit_catalog_revision_locked(void) { return orbit.catalog_revision; }

const char *orbit_catalog_desktop_url(void) {
#ifdef ORBIT_DESKTOP
    return orbit.desktop_catalogue;
#else
    return NULL;
#endif
}
