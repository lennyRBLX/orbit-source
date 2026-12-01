#ifndef ORBIT_SPACE_H
#define ORBIT_SPACE_H
#include "orbit.h"
/* Free up space (docs/api.md#free-up-space): what Orbit can delete on one drive to make
 * room, and deleting the items the user chose, one at a time, on a worker thread. */
bool space_find_drive(const char *id, Storage *out);
#define SPACE_MAX_ITEMS 128
/* A delete request's body: every item's ID (under 112 bytes each), quoted, and the drive. */
#define SPACE_BODY (SPACE_MAX_ITEMS * 128 + 512)
bool space_busy(void);
void space_stop(void);
#endif
