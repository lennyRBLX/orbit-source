/* Native synchronization and Job layout shared by the Rust package service. */
#include "packages.h"
#include "files.h"
#include <time.h>

static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t changed = PTHREAD_COND_INITIALIZER;

extern cJSON *orbit_packages_for_download(const char *origin);
extern bool orbit_packages_registered_source(const char *origin, const char *source);

cJSON *packages_for_download(const char *origin) { return orbit_packages_for_download(origin); }
bool packages_registered_source(const char *origin, const char *source) {
    return orbit_packages_registered_source(origin, source);
}

void orbit_package_lock(void) { pthread_mutex_lock(&lock); }
void orbit_package_unlock(void) { pthread_mutex_unlock(&lock); }
void orbit_package_wake_locked(void) { pthread_cond_signal(&changed); }
void orbit_package_wait_locked(void) {
    struct timespec deadline = {.tv_sec = time(NULL) + 1};
    pthread_cond_timedwait(&changed, &lock, &deadline);
}

struct PackageJobReceipt {
    const Release *release;
    const char *root, *storage, *id, *status, *output, *install_after;
    uint64_t device, inode;
    bool auto_install, replacement;
};

struct PackageJobReceipt orbit_package_job_receipt(const Job *job) {
    return (struct PackageJobReceipt){
        &job->release, job->root, job->storage_id, job->id, job->status,
        job->output[0] ? job->output : job->filename, job->install_after,
        job->device, job->inode, job->auto_install, job->replacement.phase[0] != 0,
    };
}

void orbit_package_review(const char *root, const char *storage, const char *name, const char *origin) {
    Job pin = {0};
    copy_text(pin.root, sizeof pin.root, root);
    copy_text(pin.storage_id, sizeof pin.storage_id, storage);
    packages_completed(&pin, origin, name, false);
}

struct PackagePin {
    const char *root, *storage, *output;
    uint64_t device, inode;
};

static void pin_job(Job *job, const struct PackagePin *pin) {
    copy_text(job->root, sizeof job->root, pin->root);
    copy_text(job->storage_id, sizeof job->storage_id, pin->storage);
    job->device = (dev_t)pin->device;
    job->inode = (ino_t)pin->inode;
}

int orbit_package_open_receipt_folder(const struct PackagePin *pin, const char *folder) {
    Job job = {0};
    pin_job(&job, pin);
    return storage_open_path(&job, folder);
}

static void completed_job(Job *job, const struct PackagePin *pin) {
    pin_job(job, pin);
    copy_text(job->output, sizeof job->output, pin->output);
    copy_text(job->filename, sizeof job->filename, job->output);
    copy_text(job->status, sizeof job->status, "complete");
}

cJSON *orbit_package_download_plan(const struct PackagePin *pin, char *error, size_t cap) {
    Job job = {0};
    completed_job(&job, pin);
    int code = 0;
    return files_download_plan(&job, &code, error, cap);
}

int orbit_package_delete_download(const struct PackagePin *pin, char *error, size_t cap) {
    Job job = {0};
    completed_job(&job, pin);
    return files_delete_download(&job, error, cap);
}

bool orbit_package_delete_enabled(void) {
    pthread_mutex_lock(&orbit.mutex);
    bool enabled = orbit.delete_packages;
    pthread_mutex_unlock(&orbit.mutex);
    return enabled;
}
