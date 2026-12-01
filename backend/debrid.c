/* TorBox web downloads. Credentials and signed CDN URLs stay in the backend. */
#include "debrid.h"
#include "debrid_account.h"
#include "remote_sources.h"
/* The Rust request policy calls these with orbit.mutex held. */
DebridJobGate orbit_debrid_job_gate_locked(const Job *job) {
    bool enabled = true;
    if (job->mirror_id[0]) {
        if (job->release.pspkg_mirrors[0]) {
            Release mirror;
            enabled = remote_mirror_locked(&job->release, job->mirror_id, &mirror, true)
                && source_enabled_locked(&mirror);
        } else {
            enabled = source_enabled_locked(release_find(job->mirror_id));
        }
    }
    return (DebridJobGate){
        .release = &job->release, .mirror_enabled = enabled,
        .paused = job->pause, .cancelled = job->cancel,
    };
}

DebridPauseJob orbit_debrid_pause_view_locked(const Job *job) {
    return (DebridPauseJob){job->delivery, job->status, job->id[0] != 0, job->retry_worker};
}

void orbit_debrid_pause_write_locked(Job *job, const char *status) {
    job->pause = true;
    if (status) copy_text(job->status, sizeof job->status, status);
}

const char *orbit_debrid_last_delivery_locked(void) { return orbit.last_delivery; }

int64_t orbit_debrid_web_job_file(const Job *job) { return job->debrid_file; }

void orbit_debrid_web_set_job_file_locked(Job *job, int64_t file_id) {
    job->debrid_file = file_id;
}

/* The worker owns the job. The state mutex also protects its persisted fields. */
DebridJobState orbit_debrid_job_state_locked(const Job *job) {
    return (DebridJobState){
        .id = job->debrid_id, .file = job->debrid_file, .submitted_at = job->debrid_submitted_at,
        .watch = job->debrid_watch, .progress = job->debrid_progress, .attempts = job->attempts,
        .retries = job->debrid_retries, .fallback = job->debrid_fallback,
        .submitted = job->debrid_submitted, .direct_missing = job->direct_missing,
    };
}

void orbit_debrid_set_job_state_locked(Job *job, const DebridJobState *state) {
    job->debrid_id = state->id;
    job->debrid_file = state->file;
    job->debrid_submitted_at = state->submitted_at;
    job->debrid_watch = state->watch;
    job->debrid_progress = state->progress;
    job->attempts = state->attempts;
    job->debrid_retries = state->retries;
    job->debrid_fallback = state->fallback;
    job->debrid_submitted = state->submitted;
    job->direct_missing = state->direct_missing;
}

DebridSubmissionClock orbit_debrid_submission_clock_locked(void) {
    return (DebridSubmissionClock){orbit.debrid_next_create, orbit.download_policy.retries};
}

void orbit_debrid_set_next_create_locked(time_t next) { orbit.debrid_next_create = next; }
const char *orbit_debrid_job_account(const Job *job) { return job->debrid_account; }
const char *orbit_debrid_job_release_id(const Job *job) { return job->release.id; }

void orbit_debrid_bind_delivery_locked(Job *job, const char *delivery, const char *account) {
    copy_text(job->delivery, sizeof job->delivery, delivery);
    copy_text(job->debrid_account, sizeof job->debrid_account, account);
}

bool orbit_debrid_state_failed_locked(void) { return orbit.state_failed; }

int orbit_debrid_delete_partial_locked(Job *job) {
    return job_delete_partial_locked(job, job->error, sizeof job->error);
}

DebridErrorBuffer orbit_debrid_job_error_locked(Job *job) {
    return (DebridErrorBuffer){job->error, sizeof job->error};
}

void orbit_debrid_mark_fallback_locked(Job *job, const char *status) {
    job->browser_pending = false;
    job->retry_at = 0;
    job->error[0] = job->delivery_phase[0] = 0;
    copy_text(job->status, sizeof job->status, status);
}
