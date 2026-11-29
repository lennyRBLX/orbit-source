#include "catalog_archive.h"
#include "orbit.h"
#include <string.h>
cJSON *favorites_json_locked(void) {
    cJSON *a = cJSON_CreateArray();
    for (size_t i = 0; i < orbit.favorite_count; i++)
        cJSON_AddItemToArray(a, cJSON_CreateString(orbit.favorites[i]));
    return a;
}
int favorite_set_locked(const cJSON *input, char *error, size_t cap) {
    const char *id = json_text(input, "gameId");
    const cJSON *value = cJSON_GetObjectItemCaseSensitive(input, "favorite");
    if (!*id || strlen(id) >= ORBIT_GAME_ID_CAP || !cJSON_IsBool(value)) {
        copy_text(error, cap, "Expected a game and favourite choice.");
        return 400;
    }
    if (orbit.stop) {
        copy_text(error, cap, "Orbit is stopping.");
        return 503;
    }
    size_t index = orbit.favorite_count;
    for (size_t i = 0; i < orbit.favorite_count; i++)
        if (!strcmp(id, orbit.favorites[i]))
            index = i;
    bool add = cJSON_IsTrue(value), exists = index < orbit.favorite_count;
    if (add == exists)
        return 200;
    if (add) {
        bool known = catalog_archive_game_locked(id) != NULL;
        for (size_t i = 0; i < orbit.release_count; i++)
            if (!strcmp(id, orbit.releases[i].game_id))
                known = true;
        for (size_t i = 0; !known && i < orbit.remote_release_count; i++)
            if (!strcmp(id, orbit.remote_releases[i].game_id) && source_enabled_locked(&orbit.remote_releases[i]))
                known = true;
        if (!known) {
            copy_text(error, cap, "Game is not in this catalogue.");
            return 404;
        }
        if (orbit.favorite_count == ORBIT_MAX_RELEASES) {
            copy_text(error, cap, "Favourites are full.");
            return 409;
        }
        copy_text(orbit.favorites[orbit.favorite_count++], ORBIT_GAME_ID_CAP, id);
    } else {
        /* Swap with the last ID; display order belongs to Browse's chosen sort. */
        orbit.favorite_count--;
        if (index != orbit.favorite_count)
            copy_text(orbit.favorites[index], ORBIT_GAME_ID_CAP, orbit.favorites[orbit.favorite_count]);
    }
    if (state_save_locked()) {
        if (add)
            orbit.favorite_count--;
        else {
            if (index != orbit.favorite_count)
                copy_text(orbit.favorites[orbit.favorite_count], ORBIT_GAME_ID_CAP, orbit.favorites[index]);
            orbit.favorite_count++;
            copy_text(orbit.favorites[index], ORBIT_GAME_ID_CAP, id);
        }
        copy_text(error, cap, "Could not save favourites.");
        return 503;
    }
    return 200;
}
