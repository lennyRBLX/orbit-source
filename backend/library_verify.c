#include "library_verify.h"
#include <fcntl.h>

struct VerifyDrive {
    char id[24], root[512];
    uint64_t device, inode;
};

struct VerifyIdentity {
    uint64_t device, inode;
    int64_t size, modified_seconds, modified_nanoseconds, change_seconds, change_nanoseconds;
    uint32_t mode, links;
};

/* Adapt the existing storage pin and legacy stat ABI for the Rust verifier. */
size_t orbit_library_verify_drives(struct VerifyDrive *out, size_t capacity) {
    Storage drives[ORBIT_MAX_STORAGE];
    size_t count = storage_list(drives);
    if (count > capacity) count = capacity;
    for (size_t i = 0; i < count; i++) {
        out[i] = (struct VerifyDrive){.device = drives[i].device, .inode = drives[i].inode};
        copy_text(out[i].id, sizeof out[i].id, drives[i].id);
        copy_text(out[i].root, sizeof out[i].root, drives[i].root);
    }
    return count;
}

int orbit_library_verify_open(const struct VerifyDrive *drive, const char *parent) {
    Job pin = {0};
    copy_text(pin.storage_id, sizeof pin.storage_id, drive->id);
    copy_text(pin.root, sizeof pin.root, drive->root);
    pin.device = (dev_t)drive->device;
    pin.inode = (ino_t)drive->inode;
    return storage_open_path(&pin, parent);
}

void orbit_library_verify_identity(const struct stat *st, struct VerifyIdentity *result) {
    *result = (struct VerifyIdentity){
        st->st_dev, st->st_ino, st->st_size,
        st->st_mtim.tv_sec, st->st_mtim.tv_nsec, st->st_ctim.tv_sec, st->st_ctim.tv_nsec, st->st_mode, st->st_nlink,
    };
}

int orbit_library_verify_stat(int fd, const char *name, struct stat *native,
                              struct VerifyIdentity *result) {
    struct stat local;
    struct stat *st = native ? native : &local;
    int rc = name ? fstatat(fd, name, st, AT_SYMLINK_NOFOLLOW) : fstat(fd, st);
    if (!rc) orbit_library_verify_identity(st, result);
    return rc;
}

bool orbit_library_verify_cancelled(const atomic_bool *cancel) { return atomic_load(cancel); }
