#include "space.h"

bool space_find_drive(const char *id, Storage *out) {
    Storage drives[ORBIT_MAX_STORAGE];
    size_t count = storage_list(drives);
    for (size_t i = 0; i < count; i++) {
        if (!strcmp(drives[i].id, id)) {
            *out = drives[i];
            return true;
        }
    }
    return false;
}

struct SpaceDrive {
    char id[24], label[64], root[512];
    uint64_t free, total, device, inode;
};

bool orbit_space_drive(const char *id, struct SpaceDrive *out) {
    Storage drive;
    if (!space_find_drive(id, &drive)) return false;
    copy_text(out->id, sizeof out->id, drive.id);
    copy_text(out->label, sizeof out->label, drive.label);
    copy_text(out->root, sizeof out->root, drive.root);
    out->free = drive.free_bytes;
    out->total = drive.total_bytes;
    out->device = (uint64_t)drive.device;
    out->inode = (uint64_t)drive.inode;
    return true;
}

uint64_t orbit_space_pending_locked(const struct SpaceDrive *snapshot) {
    Storage drive = {.device = (dev_t)snapshot->device, .inode = (ino_t)snapshot->inode};
    copy_text(drive.id, sizeof drive.id, snapshot->id);
    copy_text(drive.root, sizeof drive.root, snapshot->root);
    return storage_pending_locked(&drive, NULL);
}

struct SpaceJob {
    const char *id, *storage, *status, *title, *filename;
    uint64_t device;
    bool removing, archive_kept;
};

struct SpaceJob orbit_space_job(const Job *job) {
    return (struct SpaceJob){job->id, job->storage_id, job->status, job->release.title,
        job->filename, (uint64_t)job->device, job->history_removing, job->archive_kept};
}

void orbit_space_archive_deleted_locked(Job *job) {
    job->archive_kept = false;
}

size_t orbit_space_max_items(void) { return SPACE_MAX_ITEMS; }
