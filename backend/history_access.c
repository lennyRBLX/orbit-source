#include "orbit.h"

/* These accessors are called while the Rust history worker holds orbit.mutex. */
size_t orbit_history_capacity(void) { return ORBIT_MAX_JOBS; }
size_t orbit_history_id_capacity(void) { return sizeof ((Job *)0)->id; }

const char *orbit_history_preference_locked(void) { return orbit.history_files; }

void orbit_history_set_preference_locked(const char *preference) {
    copy_text(orbit.history_files, sizeof orbit.history_files, preference);
}

struct HistoryJob {
    const char *title;
    const char *status;
    bool replacement;
    bool removing;
};

struct HistoryJob orbit_history_job(const Job *job) {
    return (struct HistoryJob){job->release.title, job->status,
        job->replacement.phase[0] != 0, job->history_removing};
}

void orbit_history_mark_job_locked(Job *job, bool removing, const char *error) {
    job->history_removing = removing;
    if (error) copy_text(job->removal_error, sizeof job->removal_error, error);
}
