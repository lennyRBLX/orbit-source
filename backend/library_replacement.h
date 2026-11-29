#ifndef ORBIT_LIBRARY_REPLACEMENT_H
#define ORBIT_LIBRARY_REPLACEMENT_H
#include "orbit.h"

struct stat;
bool library_source_shared(const cJSON *row, const cJSON *games, bool unique_title, const struct stat *selected);
bool library_pin_parent(struct LibraryReplacement *p);
void library_reconcile_replacement(const cJSON *games);
cJSON *library_replacement_snapshot(void);
int library_cancel_replacement(const char *id, char *error, size_t cap);
#endif
