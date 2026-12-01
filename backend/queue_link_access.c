#include "orbit.h"

struct QueueLinkState {
    const char *url, *etag, *modified, *status, *error;
    int64_t retry_at;
    unsigned attempts;
    bool pause, cancel;
};

struct QueueLink {
    struct QueueLinkState state;
    const Release *release;
    const char *release_id, *filename, *delivery;
    int64_t total, received;
    bool retry_worker, archive_ready, browser_pending, awaits_replacement;
};

struct QueueLink orbit_queue_link(const Job *job) {
    return (struct QueueLink){
        {job->release.url, job->etag, job->modified, job->status, job->error, (int64_t)job->retry_at,
            job->attempts, job->pause, job->cancel},
        &job->release, job->release_id, job->filename, job->delivery, job->total, job->received,
        job->retry_worker, job->archive_ready, job->browser_pending, job_awaits_replacement(job)};
}

void orbit_queue_write_link_locked(Job *job, const struct QueueLinkState *state) {
    copy_text(job->release.url, sizeof job->release.url, state->url);
    copy_text(job->etag, sizeof job->etag, state->etag);
    copy_text(job->modified, sizeof job->modified, state->modified);
    copy_text(job->status, sizeof job->status, state->status);
    copy_text(job->error, sizeof job->error, state->error);
    job->retry_at = (time_t)state->retry_at;
    job->attempts = state->attempts;
    atomic_store(&job->pause, state->pause);
    atomic_store(&job->cancel, state->cancel);
}
