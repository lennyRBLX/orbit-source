#ifndef ORBIT_FILES_H
#define ORBIT_FILES_H
#include "orbit.h"
/* Files: browse and change what is on Orbit's drives (docs/api.md#files). */
void files_stop(void);
struct stat;
bool files_game_source_allowed(const char *path);
int files_remove_game_at(int parent, const char *name, const struct stat *expected, char *error, size_t cap);
cJSON *files_download_plan(const Job *job, int *code, char *error, size_t cap);
int files_delete_download(const Job *job, char *error, size_t cap);
/* Free up space: the size of a completed download's archive kept after unpacking (-1:
 * none, changed or in use), and deleting just that archive. */
int64_t files_kept_archive_size(const Job *job);
int files_delete_kept_archive(const Job *job, int64_t *freed, char *error, size_t cap);
/* GET /api/v1/files/status: {"operation": the running or last one, or null}. */
cJSON *files_status(void);
#endif
