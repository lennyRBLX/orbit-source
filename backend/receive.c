#include "power.h"
/* Paired LAN file receiver. Disk I/O and hashing never run on the HTTP thread. */
#include "receive.h"
#include "receive_state.h"
#include "packages.h"
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

struct Receiver {
    char id[33], owner[65], state[24], error[192], hash[65];
    char folder[512]; /* Below homebrew: empty, or a path inside an open bundle. */
    Job pin;
    int64_t offset, size;
    OrbitReceiveFileIdentity file;
    bool partials_retained, recovery_proof;
};
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t wake = PTHREAD_COND_INITIALIZER;
static Receiver current;
/* A folder sent as several files. They publish inside a private staging folder,
 * which becomes the visible folder only once every file has arrived. */
typedef struct {
    char id[33], owner[65], state[16], name[256], last[33];
    Job pin;
    int64_t files, bytes, total;
    uint64_t folder_device, folder_inode;
} Bundle;
static Bundle bundle;
static bool active(const Receiver *r) {
    return r->id[0] && strcmp(r->state, "complete") && strcmp(r->state, "cancelled");
}
static bool bundle_open(void) {
    return bundle.id[0] && !strcmp(bundle.state, "open");
}
static void fail(Receiver *r, const char *message) {
    copy_text(r->state, sizeof r->state, "error");
    copy_text(r->error, sizeof r->error, message);
}
/* Views borrow the native transfer state while the receiver lock is held.
 * During file I/O the worker passes its private copy instead. */
static OrbitReceivePin pin_view(const Job *job) {
    return (OrbitReceivePin){job->storage_id, job->root, &job->release, job->device, job->inode};
}

void orbit_receive_file_view(const Receiver *file, OrbitReceiveFile *view) {
    if (!file) file = &current;
    *view = (OrbitReceiveFile){
        .pin = pin_view(&file->pin), .id = file->id, .owner = file->owner,
        .state = file->state, .error = file->error, .hash = file->hash, .folder = file->folder,
        .filename = file->pin.filename, .offset = file->offset, .size = file->size,
        .identity = file->file, .active = active(file), .partials_retained = file->partials_retained,
        .recovery_proof = file->recovery_proof,
    };
}

void orbit_receive_bundle_view_locked(OrbitReceiveBundle *view) {
    *view = (OrbitReceiveBundle){
        .pin = pin_view(&bundle.pin), .id = bundle.id, .owner = bundle.owner, .state = bundle.state,
        .name = bundle.name, .last = bundle.last, .files = bundle.files, .bytes = bundle.bytes,
        .total = bundle.total, .identity = {bundle.folder_device, bundle.folder_inode}, .open = bundle_open(),
    };
}

static void apply_pin(Job *job, const OrbitReceivePin *pin) {
    job->release = *pin->content;
    job->device = (dev_t)pin->device;
    job->inode = (ino_t)pin->inode;
    copy_text(job->storage_id, sizeof job->storage_id, pin->storage);
    copy_text(job->root, sizeof job->root, pin->root);
}

void orbit_receive_install_file(const OrbitReceiveFile *view) {
    Receiver file = {0};
    apply_pin(&file.pin, &view->pin);
    copy_text(file.id, sizeof file.id, view->id);
    copy_text(file.owner, sizeof file.owner, view->owner);
    copy_text(file.state, sizeof file.state, view->state);
    copy_text(file.folder, sizeof file.folder, view->folder);
    copy_text(file.hash, sizeof file.hash, view->hash);
    copy_text(file.pin.filename, sizeof file.pin.filename, view->filename);
    file.offset = view->offset;
    file.size = view->size;
    file.file = view->identity;
    file.partials_retained = view->partials_retained;
    file.recovery_proof = view->recovery_proof;
    current = file;
}

void orbit_receive_install_bundle(const OrbitReceiveBundle *view) {
    Bundle folder = {0};
    apply_pin(&folder.pin, &view->pin);
    copy_text(folder.id, sizeof folder.id, view->id);
    copy_text(folder.owner, sizeof folder.owner, view->owner);
    copy_text(folder.state, sizeof folder.state, view->state);
    copy_text(folder.name, sizeof folder.name, view->name);
    copy_text(folder.last, sizeof folder.last, view->last);
    folder.files = view->files;
    folder.bytes = view->bytes;
    folder.total = view->total;
    folder.folder_device = view->identity.device;
    folder.folder_inode = view->identity.inode;
    bundle = folder;
}

void orbit_receive_change_owners_locked(const char *owner, bool file, bool folder) {
    if (file) {
        copy_text(current.owner, sizeof current.owner, owner);
        current.recovery_proof = current.offset > 0;
    }
    if (folder) copy_text(bundle.owner, sizeof bundle.owner, owner);
}

void orbit_receive_record_bundle_file_locked(const char *id, int64_t size) {
    bundle.files++;
    bundle.bytes += size;
    copy_text(bundle.last, sizeof bundle.last, id);
}

void orbit_receive_apply_work(Receiver *work, const OrbitReceiveFile *file) {
    work->offset = file->offset;
    work->file = file->identity;
    work->pin.device = (dev_t)file->pin.device;
    work->pin.inode = (ino_t)file->pin.inode;
    work->partials_retained = file->partials_retained;
    work->recovery_proof = file->recovery_proof;
    copy_text(work->state, sizeof work->state, file->state);
    copy_text(work->error, sizeof work->error, file->error);
}

void orbit_receive_lock(void) { pthread_mutex_lock(&lock); }
void orbit_receive_unlock(void) { pthread_mutex_unlock(&lock); }
void orbit_receive_wake_locked(void) { pthread_cond_signal(&wake); }

bool orbit_receive_wait_locked(uint32_t milliseconds) {
    struct timespec until;
    clock_gettime(CLOCK_REALTIME, &until);
    until.tv_sec += milliseconds / 1000;
    until.tv_nsec += (milliseconds % 1000) * 1000000L;
    if (until.tv_nsec >= 1000000000L) { until.tv_sec++; until.tv_nsec -= 1000000000L; }
    return pthread_cond_timedwait(&wake, &lock, &until) == ETIMEDOUT;
}

Receiver *orbit_receive_clone_locked(void) {
    Receiver *work = malloc(sizeof *work);
    if (work) *work = current;
    return work;
}

OrbitReceiveWorkInfo orbit_receive_work_info(const Receiver *work) {
    if (!work) work = &current;
    OrbitReceiveWorkInfo view = {
        .offset = work->offset, .size = work->size, .failed = !strcmp(work->state, "error"),
        .terminal = !active(work), .recovery_proof = work->recovery_proof,
    };
    memcpy(view.id, work->id, sizeof view.id);
    return view;
}

bool orbit_receive_matches_locked(const char *id, const char *owner) {
    return !strcmp(current.id, id) && !strcmp(current.owner, owner) && active(&current);
}

void orbit_receive_chunk_started_locked(void) {
    copy_text(current.state, sizeof current.state, "writing");
    orbit_receive_touch();
    orbit_receive_wake_locked();
}

bool orbit_receive_work_save(const Receiver *work) { return orbit_receive_save_file(work) == 0; }

void orbit_receive_work_fallback(Receiver *work, int64_t offset, bool proof) {
    work->offset = offset;
    work->recovery_proof = proof;
}

void orbit_receive_work_clear_proof(Receiver *work) { work->recovery_proof = false; }
void orbit_receive_work_fail(Receiver *work, const char *message) { fail(work ? work : &current, message); }

void orbit_receive_publish_work_locked(const Receiver *work) { current = *work; }

void orbit_receive_file_finished_locked(void) {
    power_download_completed();
    packages_completed(&current.pin, current.id, current.pin.filename, true);
}

/* Rust owns admission while the queue mutex protects storage reservations. */
bool orbit_receive_storage_occupied_locked(void) {
    return orbit.files_storage_busy || orbit.library_storage_busy || orbit.stop;
}

void orbit_receive_set_reservation_locked(bool active, uint64_t device, uint64_t bytes,
                                         const char *path, bool wake) {
    orbit.receiver_active = active;
    StorageHold *hold = &orbit.holds[HOLD_RECEIVE];
    memset(hold, 0, sizeof *hold);
    hold->device = (dev_t)device;
    hold->bytes = bytes;
    copy_text(hold->path, sizeof hold->path, path);
    if (wake)
        pthread_cond_broadcast(&orbit.changed);
}

void orbit_receive_update_file_locked(const char *state, const char *hash) {
    copy_text(current.state, sizeof current.state, state);
    if (hash) copy_text(current.hash, sizeof current.hash, hash);
}

void orbit_receive_bundle_finished_locked(void) {
    power_download_completed();
    packages_completed(&bundle.pin, bundle.id, bundle.name, true);
}
