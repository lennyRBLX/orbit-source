#include "orbit.h"
#include "launcher.h"
#include <stdlib.h>

/* The catalogue owns this array. The caller holds orbit.mutex. */
const cJSON *orbit_art_addons_locked(void) { return orbit.addons; }

const char *orbit_art_user_agent(void) { return "Orbit-Store/" ORBIT_VERSION; }

const unsigned char *orbit_art_fallback_icon(size_t *size) {
    *size = sizeof launcher_icon;
    return launcher_icon;
}

const char *orbit_art_fixture_origin(void) {
#ifdef ORBIT_TEST
    return getenv("ORBIT_TEST_ART_ORIGIN");
#else
    return NULL;
#endif
}
