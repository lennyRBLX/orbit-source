#include "orbit.h"
#include <stdlib.h>
#include <string.h>
extern bool orbit_queue_waiting(const char *, bool);
extern bool orbit_queue_active(const char *, bool);

bool job_waiting(const Job *j) { return orbit_queue_waiting(j->status, j->retry_worker); }
bool job_active(const Job *j) { return orbit_queue_active(j->status, j->retry_worker); }
void orbit_queue_hold_paths_locked(int which, const char *path, const char *source) {
    StorageHold *hold = &orbit.holds[which];
    copy_text(hold->path, sizeof hold->path, path);
    copy_text(hold->source, sizeof hold->source, source);
}

void orbit_queue_hold_device_locked(int which, uint64_t device) {
    orbit.holds[which].device = (dev_t)device;
}

void orbit_queue_hold_bytes_locked(int which, uint64_t bytes) { orbit.holds[which].bytes = bytes; }

void orbit_queue_hold_clear_locked(int which) { memset(&orbit.holds[which], 0, sizeof orbit.holds[which]); }

extern void orbit_queue_hold_space(int which, uint64_t device, uint64_t bytes);
void storage_hold_space(int which, dev_t device, uint64_t bytes) {
    orbit_queue_hold_space(which, (uint64_t)device, bytes);
}
/* Native queue row and draft storage; Rust owns admission and validation. */
typedef struct {
    const Job *job;
    const char *id, *release, *storage, *status;
    unsigned order;
} QueueCandidate;

QueueCandidate orbit_queue_creation_candidate(size_t index) {
    const Job *j = &orbit.jobs[index];
    return (QueueCandidate){j, j->id, j->release_id, j->storage_id, j->status, j->order};
}

typedef struct {
    size_t limit;
    bool desktop, extraction;
} QueueConfig;

QueueConfig orbit_queue_config_locked(void) {
    return (QueueConfig){
        .limit = ORBIT_MAX_JOBS,
#ifndef ORBIT_TEST
        .desktop = orbit.desktop,
#endif
        .extraction = orbit.extract_archives
    };
}

typedef struct {
    Job draft, previous;
    size_t old_count;
    char previous_storage[sizeof orbit.preferred_storage];
    char previous_delivery[sizeof orbit.last_delivery];
} QueueDraft;

QueueDraft *orbit_queue_allocate_draft(void) { return calloc(1, sizeof(QueueDraft)); }
Job *orbit_queue_draft_job(QueueDraft *draft) { return &draft->draft; }

void orbit_queue_draft_target(Job *job, const char *root, const char *filename,
                              uint64_t device, uint64_t inode) {
    job->device = (dev_t)device;
    job->inode = (ino_t)inode;
    copy_text(job->root, sizeof job->root, root);
    copy_text(job->filename, sizeof job->filename, filename);
}

void orbit_queue_set_mirror(Job *job, const char *id, bool first, bool torbox) {
    copy_text(job->mirror_id, sizeof job->mirror_id, id);
    if (first) copy_text(job->mirror_first, sizeof job->mirror_first, id);
    if (torbox) job->mirror_torbox = true;
}

void orbit_queue_draft_stream(Job *job) { job->stream_install = true; }

void orbit_queue_set_route(Job *job, bool missing, bool browser) {
    if (missing) job->direct_missing = true;
    job->browser_pending = browser;
}

typedef struct {
    const Release *release;
    const struct LibraryReplacement *replacement;
    const char *storage, *etag, *modified, *status;
    unsigned order;
    bool packed;
} QueueDraftInit;

const char *orbit_queue_replacement_path(const struct LibraryReplacement *replacement) {
    return replacement->path;
}

void orbit_queue_init_draft(Job *job, const QueueDraftInit *draft) {
    if (draft->replacement) { job->replacement = *draft->replacement; job->auto_install = true; }
    job->release = *draft->release;
    job->keep_packed = draft->packed;
    copy_text(job->etag, sizeof job->etag, draft->etag ? draft->etag : "");
    copy_text(job->modified, sizeof job->modified, draft->modified ? draft->modified : "");
    job->order = draft->order;
    random_hex(job->id, 8);
    copy_text(job->release_id, sizeof job->release_id, draft->release->id);
    copy_text(job->storage_id, sizeof job->storage_id, draft->storage);
    copy_text(job->status, sizeof job->status, draft->status);
    job->total = draft->release->size;
}

Job *orbit_queue_install_draft(QueueDraft *draft, size_t slot, bool append, const char *delivery) {
    Job *job = &draft->draft;
    draft->old_count = orbit.job_count;
    draft->previous = orbit.jobs[slot];
    copy_text(draft->previous_storage, sizeof draft->previous_storage, orbit.preferred_storage);
    copy_text(draft->previous_delivery, sizeof draft->previous_delivery, orbit.last_delivery);
    orbit.jobs[slot] = *job;
    if (append) orbit.job_count++;
    copy_text(orbit.preferred_storage, sizeof orbit.preferred_storage, job->storage_id);
    if (delivery) copy_text(orbit.last_delivery, sizeof orbit.last_delivery, delivery);
    return &orbit.jobs[slot];
}

void orbit_queue_rollback_draft(const QueueDraft *draft, Job *slot) {
    *slot = draft->previous;
    orbit.job_count = draft->old_count;
    copy_text(orbit.preferred_storage, sizeof orbit.preferred_storage, draft->previous_storage);
    copy_text(orbit.last_delivery, sizeof orbit.last_delivery, draft->previous_delivery);
}

/* These adapters operate on the native queue while the caller holds
 * orbit.mutex. The Rust action owner controls validation and ordering. */
typedef struct {
    const char *status;
    unsigned order;
    bool replacement, awaiting_replacement, history_removing, retry_worker, browser_pending;
} QueueActionJob;

QueueActionJob orbit_queue_action_job(const Job *j) {
    return (QueueActionJob){j->status, j->order, j->replacement.phase[0] != 0,
                            job_awaits_replacement(j), j->history_removing, j->retry_worker,
                            j->browser_pending};
}

bool orbit_queue_cancel_browser(const Job *j) { return browser_job_changed_locked(j->id); }
void orbit_queue_set_order(Job *j, unsigned order) { j->order = order; }

typedef struct {
    const char *status, *error;
    int64_t received;
} QueueFailure;

QueueFailure orbit_queue_failure(const Job *j) { return (QueueFailure){j->status, j->error, j->received}; }

typedef struct {
    const Release *release;
    int64_t inspected;
    bool torbox, browser, archive_ready, packed;
} QueueResume;

QueueResume orbit_queue_resume_view(const Job *job) {
    return (QueueResume){
        &job->release, job->inspected_size, !strcmp(job->delivery, "torbox"),
        job->browser_pending, job->archive_ready, job->keep_packed
    };
}

void orbit_queue_write_status(Job *j, const char *status) {
    copy_text(j->status, sizeof j->status, status);
}

void orbit_queue_write_pause(Job *j, bool pause) { j->pause = pause; }

void orbit_queue_write_cancel(Job *j, bool cancel, bool remove) {
    j->cancel = cancel;
    j->remove = remove;
}

void orbit_queue_write_retry(Job *j, unsigned attempts, int64_t retry_at, int64_t watch, unsigned retries) {
    j->attempts = attempts;
    j->retry_at = (time_t)retry_at;
    j->debrid_watch = (time_t)watch;
    j->debrid_retries = retries;
}

void orbit_queue_write_error(Job *j, const char *error) { copy_text(j->error, sizeof j->error, error); }
