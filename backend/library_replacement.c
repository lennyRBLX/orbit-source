#include "library_replacement.h"
#include <sys/stat.h>

extern bool orbit_library_source_shared(const cJSON *, const cJSON *, bool, bool, uint64_t, uint64_t);
extern bool orbit_library_pin_parent(const char *, bool, char *, size_t, char *, size_t);

bool library_source_shared(const cJSON *row, const cJSON *games, bool unique_title, const struct stat *selected) {
    return orbit_library_source_shared(row, games, unique_title, selected != NULL,
                                       selected ? (uint64_t)selected->st_dev : 0,
                                       selected ? (uint64_t)selected->st_ino : 0);
}

bool library_pin_parent(struct LibraryReplacement *p) {
    return orbit_library_pin_parent(p->path, p->native, p->parent, sizeof p->parent,
                                    p->parent_identity, sizeof p->parent_identity);
}
