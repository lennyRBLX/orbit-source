#ifndef ORBIT_LIBRARY_VERIFY_H
#define ORBIT_LIBRARY_VERIFY_H
#include "orbit.h"
#include <sys/stat.h>
int library_remove_copy(const char *path, const struct stat *expected, char *error, size_t cap);
int library_source_identity(const char *path, struct stat *identity);
bool library_source_unchanged(const char *path, const struct stat *expected);
#endif
