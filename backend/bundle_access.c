#include "bundle.h"
#include <stdlib.h>

/* The caller holds orbit.mutex throughout access to these native records. */
struct BundleJobView {
    const char *id, *release_id, *storage_id, *status;
    bool history_removing;
};

struct BundleJobView orbit_bundle_job_view(const Job *job) {
    return (struct BundleJobView){
        job->id, job->release_id, job->storage_id, job->status, job->history_removing,
    };
}

void orbit_bundle_set_install(Job *job, const char *after) {
    job->auto_install = true;
    copy_text(job->install_after, sizeof job->install_after, after);
}

/* Storage's dev_t and ino_t layouts are SDK-specific. Keep this snapshot native. */
Storage *orbit_bundle_drive_locked(const char *id) {
    Storage drives[ORBIT_MAX_STORAGE];
    size_t count = storage_list(drives);
    for (size_t i = 0; i < count; i++) {
        if (!strcmp(drives[i].id, id)) {
            Storage *selected = malloc(sizeof *selected);
            if (selected)
                *selected = drives[i];
            return selected;
        }
    }
    return NULL;
}
