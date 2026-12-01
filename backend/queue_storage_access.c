#include "orbit.h"

struct QueueDrive {
    const char *id, *root;
    uint64_t device, inode, free_bytes;
};

struct QueueJobPaths {
    struct QueueDrive drive;
    const char *id, *status, *filename, *output;
    bool replacement, removing, compressed;
};

struct QueueProgress {
    int64_t received, total, inspected, unpacked, staged;
    bool segmented, unpacking;
};

struct QueueHold {
    const char *path, *source;
    uint64_t device, bytes;
};

struct QueueDrive orbit_queue_drive(const Storage *drive) {
    return (struct QueueDrive){drive->id, drive->root, (uint64_t)drive->device,
        (uint64_t)drive->inode, drive->free_bytes};
}

struct QueueJobPaths orbit_queue_job_paths(const Job *job) {
    return (struct QueueJobPaths){
        {job->storage_id, job->root, (uint64_t)job->device, (uint64_t)job->inode, 0},
        job->id, job->status, job->filename, job->output, job->replacement.phase[0] != 0,
        job->history_removing, job->release.compression[0] != 0};
}

struct QueueProgress orbit_queue_progress(const Job *job) {
    bool unpacking = job->release.compression[0] && !job->keep_packed;
    return (struct QueueProgress){job->received, job->total, job->inspected_size,
        job->release.extracted_size, job->extracted, job->segmented, unpacking};
}

struct QueueHold orbit_queue_hold_at(size_t index) {
    if (index >= HOLD_COUNT) return (struct QueueHold){0};
    const StorageHold *hold = &orbit.holds[index];
    return (struct QueueHold){hold->path, hold->source, (uint64_t)hold->device, hold->bytes};
}

void orbit_queue_reset_partial_locked(Job *job) {
    job->archive_ready = false;
    job->archive_locked = false;
    job->inspected_size = 0;
    job->inspected_format[0] = 0;
    job->extracted = 0;
    job->received = 0;
    job->segmented = false;
    job->range_count = 0;
    memset(job->range_received, 0, sizeof job->range_received);
    job->etag[0] = 0;
    job->modified[0] = 0;
    job->error[0] = 0;
}

struct QueueAssignment {
    const Release *release;
    int64_t total;
    bool packed, interrupted;
};

struct QueueAssignment orbit_queue_assignment(const Job *job) {
    return (struct QueueAssignment){&job->release, job->total, job->keep_packed,
        job->cancel || job->pause || orbit.stop};
}

bool orbit_queue_selected_drive(const Job *job, uint64_t *free_bytes) {
    Storage drives[ORBIT_MAX_STORAGE];
    size_t count = storage_list(drives);
    for (size_t i = 0; i < count; i++) {
        const Storage *drive = &drives[i];
        if (strcmp(drive->id, job->storage_id) || strcmp(drive->root, job->root) ||
                drive->device != job->device || drive->inode != job->inode) continue;
        *free_bytes = drive->free_bytes;
        return true;
    }
    return false;
}

void orbit_queue_apply_assignment_locked(Job *job, const Release *release, const char *filename,
                                         int64_t total, bool packed) {
    job->release = *release;
    job->total = total;
    job->keep_packed = packed;
    copy_text(job->filename, sizeof job->filename, filename);
}

char *orbit_queue_password_slot_locked(Job *job, size_t *cap, bool *ready) {
    *cap = sizeof job->archive_password;
    *ready = job->archive_ready && job->release.compression[0] != 0;
    return job->archive_password;
}
