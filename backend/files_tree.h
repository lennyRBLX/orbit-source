#ifndef ORBIT_FILES_TREE_H
#define ORBIT_FILES_TREE_H
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include "cJSON.h"

typedef struct {
    int64_t bytes;
    unsigned entries;
    uint64_t signature;
} Tally;

enum { COUNTED = 1, CANCELLABLE = 2, HISTORY = 4 };

int orbit_files_tally(int parent, const char *name, uint64_t device, bool strict, Tally *tally,
                      char *error, size_t cap);
int orbit_files_remove_tree(int parent, const char *name, uint64_t device, int mode,
                            char *error, size_t cap);
void orbit_files_sweep(int dir, const char *prefix, uint64_t device);

typedef struct {
    int src, dst;
    bool move_file, same_drive;
    uint64_t src_device, dst_device;
    const char *name, *id, *dst_root, *dst_path;
} OrbitFilesCopy;
int orbit_files_run_copy(const OrbitFilesCopy *plan, char *error, size_t cap);
bool orbit_files_copy_reserve(int fd, int64_t bytes);
void orbit_files_copy_removing_originals(void);
bool orbit_files_copy_destination(const char *name, const char *path);

bool orbit_files_related(const char *left, const char *right);
bool orbit_files_path_ok(const char *id, const char *path);
const char *orbit_files_type(const char *name);
bool orbit_files_game_folder(int dir, const char *name, uint64_t device);
bool orbit_files_storage_claim(void);
void orbit_files_storage_release(void);
bool orbit_files_receiving(void);
int orbit_files_open_place(const char *id, const char *root, uint64_t device, uint64_t inode,
                           const char *path);

#endif
