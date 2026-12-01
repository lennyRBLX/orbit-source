#include "orbit.h"
#include <sys/stat.h>
#include <sys/statvfs.h>

struct StorageCapacity {
    uint64_t free, total;
    bool readonly;
};

bool orbit_storage_capacity(const char *path, struct StorageCapacity *out) {
    struct statvfs st;
    if (statvfs(path, &st)) return false;
    uint64_t unit = st.f_frsize ? st.f_frsize : st.f_bsize;
    *out = (struct StorageCapacity){(uint64_t)st.f_bavail * unit, (uint64_t)st.f_blocks * unit,
                                    (st.f_flag & ST_RDONLY) != 0};
    return true;
}

bool orbit_storage_mount_device(uint64_t *device) {
    struct stat st;
    if (stat("/mnt", &st)) return false;
    *device = (uint64_t)st.st_dev;
    return true;
}

const char *orbit_storage_desktop_root(void) {
    return orbit.desktop ? orbit.desktop_storage : NULL;
}

struct StorageStats {
    uint64_t free, total, device, inode;
};

struct StorageFacts {
    const char *id, *label, *root;
    struct StorageStats stats;
    bool external;
};

void orbit_storage_record_at(Storage *records, size_t index, const struct StorageFacts *facts) {
    Storage *drive = &records[index];
    *drive = (Storage){.free_bytes = facts->stats.free, .total_bytes = facts->stats.total,
        .device = (dev_t)facts->stats.device, .inode = (ino_t)facts->stats.inode, .external = facts->external};
    copy_text(drive->id, sizeof drive->id, facts->id);
    copy_text(drive->label, sizeof drive->label, facts->label);
    copy_text(drive->root, sizeof drive->root, facts->root);
}

struct StorageIdentity {
    const char *storage, *root;
    uint64_t device, inode;
};

struct StorageIdentity orbit_storage_identity(const Job *job) {
    return (struct StorageIdentity){job->storage_id, job->root, (uint64_t)job->device, (uint64_t)job->inode};
}

struct StorageJob {
    struct StorageIdentity identity;
    const char *mark, *filename, *id, *status;
    int64_t received;
    bool segmented;
};

struct StorageJob orbit_storage_job_locked(const Job *job) {
    return (struct StorageJob){orbit_storage_identity(job), job->drive_mark, job->filename,
        job->id, job->status, job->received, job->segmented};
}

void orbit_storage_set_identity_locked(Job *job, uint64_t device, uint64_t inode) {
    job->device = (dev_t)device;
    job->inode = (ino_t)inode;
}

void orbit_storage_set_mark_locked(Job *job, const char *mark) {
    copy_text(job->drive_mark, sizeof job->drive_mark, mark);
}

char *orbit_storage_preferred_locked(size_t *cap) {
    *cap = sizeof orbit.preferred_storage;
    return orbit.preferred_storage;
}
