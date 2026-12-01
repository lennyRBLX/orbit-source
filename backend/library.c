#include "orbit.h"
#include "catalog_archive.h"
#include "packages.h"
#include "remote_sources.h"
#include "library_verify.h"
#include "library_versions.h"
#include "library_replacement.h"
#include "space.h"
#include "files.h"
#include "viking_session.h"
#include <ctype.h>
#include <curl/curl.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdatomic.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

/* ShadowMount's documented loopback API only. Mutations are explicit, capability
 * checked and revalidated in the worker. Browser paths/URLs are never forwarded. */
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t changed = PTHREAD_COND_INITIALIZER;
int64_t orbit_library_worker_auto_gap(int64_t normal) {
#ifdef ORBIT_TEST
    const char *test = getenv("ORBIT_TEST_LIBRARY_AUTO_GAP");
    if (test) return atoi(test);
#endif
    return normal;
}

extern bool orbit_library_icon_url(const char *, char *, size_t);

void orbit_library_lock(void) { pthread_mutex_lock(&lock); }
void orbit_library_unlock(void) { pthread_mutex_unlock(&lock); }
void orbit_library_wake_locked(void) { pthread_cond_signal(&changed); }

bool library_icon_url(const char *id, char *out, size_t cap) {
    return orbit_library_icon_url(id, out, cap);
}

struct LibraryShadowMountPlatform {
    int orbit_port;
    bool desktop;
};

struct LibraryShadowMountPlatform orbit_library_shadowmount_platform(void) {
    return (struct LibraryShadowMountPlatform){ .orbit_port = orbit.port, .desktop = orbit.desktop };
}

void orbit_library_set_hold_gate_locked(bool active) {
    orbit.library_storage_busy = active;
    if (!active) memset(&orbit.holds[HOLD_LIBRARY], 0, sizeof orbit.holds[HOLD_LIBRARY]);
    pthread_cond_signal(&orbit.changed);
}

bool orbit_library_hold_conflict_locked(void) { return orbit.receiver_active || orbit.files_storage_busy; }
void orbit_library_claim_hold_locked(void) { orbit.library_storage_busy = true; }

/* Local installed-package discovery uses the native stat layout on PS5. */
const char *orbit_library_app_prefix(void) {
#ifdef ORBIT_TEST
    return getenv("ORBIT_TEST_APP_ROOT");
#else
    return orbit.desktop ? NULL : "";
#endif
}

bool orbit_library_app_size(const char *path, int64_t *size) {
    struct stat st;
    if (stat(path, &st) || !S_ISREG(st.st_mode)) return false;
    *size = st.st_size;
    return true;
}

void orbit_library_hold_storage_left(uint64_t bytes) { storage_hold_left(HOLD_LIBRARY, bytes); }

int orbit_library_verified_move(int port, const cJSON *body, const char *source, const char *target,
                                char *error, size_t cap);
int orbit_library_delete_game(int port, const cJSON *caps, const cJSON *game, bool *icon_left,
                              char *error, size_t cap);
bool orbit_library_manual_source(int port, const char *route, const char *path, char *error, size_t cap);
int orbit_library_cancel_move_locked(int64_t job_id);

/* The Rust replacement plan is the queue's native persisted receipt. */
_Static_assert(sizeof(struct LibraryReplacement) == 2321, "replacement plan size");
_Static_assert(offsetof(struct LibraryReplacement, native) == 2320, "replacement plan native offset");

/* Native filesystem pins and provider requests for the Rust replacement command. */
const char *orbit_library_replacement_state_path(void) { return orbit.state_dir; }

bool orbit_library_replacement_identity(const char *path, char out[160]) {
    struct stat st;
    if (lstat(path, &st) || !(S_ISDIR(st.st_mode) || S_ISREG(st.st_mode))) return false;
    snprintf(out, 160, "%llu:%llu:%lld:%lld:%ld", (unsigned long long)st.st_dev,
             (unsigned long long)st.st_ino, (long long)st.st_size, (long long)st.st_ctim.tv_sec,
             st.st_ctim.tv_nsec);
    return true;
}

struct stat *orbit_library_replacement_pin(const char *path) {
    struct stat *pin = malloc(sizeof *pin);
    if (pin && library_source_identity(path, pin)) { free(pin); return NULL; }
    return pin;
}

void orbit_library_replacement_pin_ids(const struct stat *pin, uint64_t *device, uint64_t *inode) {
    *device = (uint64_t)pin->st_dev;
    *inode = (uint64_t)pin->st_ino;
}

Storage *orbit_library_replacement_drive(const char *id) {
    Storage *drive = malloc(sizeof *drive);
    if (drive && !space_find_drive(id, drive)) { free(drive); return NULL; }
    return drive;
}

const char *orbit_library_replacement_install_drive(void) { return orbit.desktop ? "desktop" : "internal"; }
bool orbit_library_replacement_same_device(const Storage *a, const Storage *b) { return a->device == b->device; }

bool orbit_library_replacement_viking(Release *release, bool *missing) {
    return viking_resolve_download(release, false, &orbit.stop, missing);
}

int orbit_library_replacement_resolve(Release *release, char *error, size_t cap) {
    Release locator = {0};
    return remote_download_resolve(release, &locator, &orbit.stop, error, cap);
}

int orbit_library_replacement_verify(Release *release, char *error, size_t cap) {
    return remote_download_verify(release, release->url, &orbit.stop, error, cap);
}

void orbit_library_replacement_hold_source_locked(const char *path) {
    copy_text(orbit.holds[HOLD_LIBRARY].source, sizeof orbit.holds[HOLD_LIBRARY].source, path);
}

void orbit_library_hold_paths(const char *writing, const char *removing) {
    storage_hold_paths(HOLD_LIBRARY, writing, removing);
}

bool orbit_library_target_device(const char *path, uint64_t *device) {
    struct stat st;
    if (stat(path, &st)) return false;
    *device = (uint64_t)st.st_dev;
    return true;
}

void orbit_library_set_hold_capacity_locked(uint64_t device, uint64_t bytes) {
    orbit.holds[HOLD_LIBRARY].device = (dev_t)device;
    orbit.holds[HOLD_LIBRARY].bytes = bytes;
}

struct LibraryDrive {
    char id[24], root[512];
    uint64_t device, inode;
};

size_t orbit_library_connected_drives(struct LibraryDrive *out, size_t capacity) {
    Storage local[ORBIT_MAX_STORAGE];
    size_t count = storage_list(local);
    if (count > capacity) count = capacity;
    for (size_t i = 0; i < count; i++) {
        copy_text(out[i].id, sizeof out[i].id, local[i].id);
        copy_text(out[i].root, sizeof out[i].root, local[i].root);
        out[i].device = (uint64_t)local[i].device;
        out[i].inode = (uint64_t)local[i].inode;
    }
    return count;
}

void orbit_library_worker_wait_locked(void) {
    struct timespec deadline = {.tv_sec = time(NULL) + 1, .tv_nsec = 0};
    pthread_cond_timedwait(&changed, &lock, &deadline);
}
