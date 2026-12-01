#include "orbit.h"
#include <string.h>

/* The callback borrows the native Storage only until it returns. */
void orbit_link_visit_drive_locked(const char *id, void *context,
                                   void (*visit)(void *, const Storage *, uint64_t, uint64_t)) {
    Storage drives[ORBIT_MAX_STORAGE];
    size_t count = storage_list(drives);
    for (size_t i = 0; i < count; i++) {
        const Storage *drive = &drives[i];
        if (strcmp(drive->id, id)) continue;
        visit(context, drive, (uint64_t)drive->device, (uint64_t)drive->inode);
        return;
    }
}
