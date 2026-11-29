#ifndef ORBIT_LIBRARY_VERSIONS_H
#define ORBIT_LIBRARY_VERSIONS_H
#include "orbit.h"

bool library_numeric_version(const char *version);
bool library_build_version(const cJSON *game, const Release *release, char version[32]);
bool library_catalog_version_locked(const cJSON *game, const Release *release, bool request, char version[32]);
bool library_pspkg_find_locked(const cJSON *game, const char *id, Release *release);
void library_version_cache_clear(void);
void library_version_choices(cJSON *games, bool request_metadata);

#endif
