#include "orbit.h"
#include <string.h>

struct UpdateRuntime {
    const char *instance_id;
    bool autoboot, desktop;
};

struct UpdateJob {
    char status[24];
    bool pause, resume, has_id, retry_worker;
};

_Static_assert(sizeof ((Job *)0)->status == sizeof ((struct UpdateJob *)0)->status,
               "updates Job status size");

struct UpdateRuntime orbit_updates_runtime(void) {
    return (struct UpdateRuntime){orbit.instance_id, orbit.autoboot, orbit.desktop};
}

/* The caller holds orbit.mutex while taking or applying these snapshots. */
struct UpdateJob orbit_updates_job_locked(const Job *job) {
    struct UpdateJob view = {
        .pause = job->pause, .resume = job->resume_after_restart,
        .has_id = job->id[0] != 0, .retry_worker = job->retry_worker,
    };
    memcpy(view.status, job->status, sizeof view.status);
    return view;
}

void orbit_updates_write_job_locked(Job *job, const struct UpdateJob *view) {
    memcpy(job->status, view->status, sizeof job->status);
    job->pause = view->pause;
    job->resume_after_restart = view->resume;
}

void orbit_updates_stop_queue_locked(void) {
    orbit.stop = true;
    pthread_cond_signal(&orbit.changed);
}
