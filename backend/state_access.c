#include "orbit.h"
#include "state_codec.h"
#include <stdlib.h>

void orbit_state_wake_workers_locked(void) { pthread_cond_broadcast(&orbit.changed); }

void orbit_state_lock(void) { pthread_mutex_lock(&orbit.mutex); }
void orbit_state_unlock(void) { pthread_mutex_unlock(&orbit.mutex); }

size_t orbit_queue_action_count(void) { return orbit.job_count; }
Job *orbit_queue_action_at(size_t i) { return &orbit.jobs[i]; }

/* The caller holds the queue mutex while borrowing or updating these fields. */
struct ReplacementJob {
    const Release *release;
    const char *id, *phase, *status, *error, *path, *parent, *parent_identity, *from, *target, *edition;
    bool native, auto_install, awaits_removal;
};

struct ReplacementJob orbit_replacement_job(const Job *job) {
    const struct LibraryReplacement *plan = &job->replacement;
    return (struct ReplacementJob){&job->release, job->id, plan->phase, job->status, job->error,
        plan->path, plan->parent, plan->parent_identity, plan->from, plan->target, plan->edition,
        plan->native, job->auto_install, job_awaits_replacement(job)};
}

void orbit_replacement_set_job(Job *job, const char *phase, const char *status, const char *error,
                               bool auto_install) {
    copy_text(job->replacement.phase, sizeof job->replacement.phase, phase);
    if (status) copy_text(job->status, sizeof job->status, status);
    if (error) copy_text(job->error, sizeof job->error, error);
    job->auto_install = auto_install;
}

bool orbit_queue_can_save(void) { return !orbit.state_failed; }
bool orbit_queue_stopping(void) { return orbit.stop; }

/* The HTTP endpoint validates and commits this view while holding orbit.mutex. */
struct HttpSettings {
    DownloadPolicy policy;
    unsigned concurrent, connections, events;
    unsigned concurrent_max, connections_max;
    bool console, delete_packages, delete_archives, extract_archives;
};

void orbit_http_settings_read_locked(struct HttpSettings *settings) {
    *settings = (struct HttpSettings){
        .policy = orbit.download_policy, .concurrent = orbit.concurrent_downloads,
        .connections = orbit.download_connections, .events = orbit.notify_events,
        .concurrent_max = ORBIT_MAX_DOWNLOADS, .connections_max = ORBIT_MAX_RANGES,
        .console = orbit.download_notifications, .delete_packages = orbit.delete_packages,
        .delete_archives = orbit.delete_archives, .extract_archives = orbit.extract_archives,
    };
}

void orbit_http_settings_write_locked(const struct HttpSettings *settings) {
    if (memcmp(&orbit.download_policy, &settings->policy, sizeof settings->policy))
        orbit.download_policy = settings->policy;
#define APPLY(field, value) if (orbit.field != settings->value) orbit.field = settings->value
    APPLY(concurrent_downloads, concurrent);
    APPLY(download_connections, connections);
    APPLY(notify_events, events);
    APPLY(download_notifications, console);
    APPLY(delete_packages, delete_packages);
    APPLY(delete_archives, delete_archives);
    APPLY(extract_archives, extract_archives);
#undef APPLY
}


// Only quiescent jobs are copied and restored. The caller holds orbit.mutex.
Job *orbit_job_snapshot_locked(const Job *job) {
    Job *snapshot = malloc(sizeof *snapshot);
    if (snapshot) *snapshot = *job;
    return snapshot;
}

void orbit_job_replace_slot_locked(Job *slot, const Job *snapshot) {
    if (snapshot) *slot = *snapshot;
    else memset(slot, 0, sizeof *slot);
}

size_t orbit_curated_count_locked(void) { return orbit.release_count; }
const Release *orbit_curated_release_locked(size_t index) { return &orbit.releases[index]; }
size_t orbit_community_count_locked(void) { return orbit.remote_release_count; }

void orbit_state_read_job_locked(const Job *job, StateJob *view) {
    view->release = &job->release;
#define STATE_TEXT(field, width)     _Static_assert(sizeof view->field == sizeof job->field, "queue field size");     memcpy(view->field, job->field, sizeof view->field);
#define STATE_SCALAR(type, field) view->field = job->field;
#define STATE_ARRAY(type, field, width) STATE_TEXT(field, width)
#define STATE_PLAN_TEXT(field, width) STATE_TEXT(replacement.field, width)
#define STATE_PLAN_SCALAR(type, field) STATE_SCALAR(type, replacement.field)
#include "state_job_fields.h"
#undef STATE_TEXT
#undef STATE_SCALAR
#undef STATE_ARRAY
#undef STATE_PLAN_TEXT
#undef STATE_PLAN_SCALAR
}

bool orbit_state_restore_slot(const StateJob *view) {
    if (orbit.job_count >= ORBIT_MAX_JOBS) return false;
    Job *job = &orbit.jobs[orbit.job_count];
    memset(job, 0, sizeof *job);
    job->release = *view->release;
#define STATE_TEXT(field, width) memcpy(job->field, view->field, sizeof job->field);
#define STATE_SCALAR(type, field) job->field = view->field;
#define STATE_ARRAY(type, field, width) STATE_TEXT(field, width)
#define STATE_PLAN_TEXT(field, width) STATE_TEXT(replacement.field, width)
#define STATE_PLAN_SCALAR(type, field) STATE_SCALAR(type, replacement.field)
#include "state_job_fields.h"
#undef STATE_TEXT
#undef STATE_SCALAR
#undef STATE_ARRAY
#undef STATE_PLAN_TEXT
#undef STATE_PLAN_SCALAR
    orbit.job_count++;
    return true;
}

void orbit_state_read_document_locked(StateDocument *view) {
    *view = (StateDocument){
        .preferred_storage = orbit.preferred_storage, .notified_update = orbit.notified_update,
        .last_delivery = orbit.last_delivery, .shutdown_job = orbit.shutdown_job,
        .history_files = orbit.history_files, .policy = &orbit.download_policy,
        .token_count = orbit.token_count, .hold_count = sizeof orbit.shutdown_holds / sizeof *orbit.shutdown_holds,
        .notify_events = orbit.notify_events, .concurrent_downloads = orbit.concurrent_downloads,
        .download_connections = orbit.download_connections, .debrid_next_create = orbit.debrid_next_create,
        .delete_archives = orbit.delete_archives, .extract_archives = orbit.extract_archives,
        .download_notifications = orbit.download_notifications, .delete_packages = orbit.delete_packages,
        .shutdown_when_done = orbit.shutdown_when_done,
    };
}

const char *orbit_state_shutdown_hold_locked(size_t i) { return orbit.shutdown_holds[i]; }
const char *orbit_state_token_locked(size_t i, int64_t *used) {
    *used = orbit.token_used[i];
    return orbit.tokens[i];
}
uint32_t orbit_state_firmware_locked(void) { return orbit.firmware; }

size_t orbit_state_job_limit(void) { return ORBIT_MAX_JOBS; }
