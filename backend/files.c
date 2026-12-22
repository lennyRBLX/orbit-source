/* Files: what is on Orbit's drives, and changes to it (docs/api.md#files).
 * A place is a drive ID and a path from the drive's top. Paths are walked one
 * name at a time without following links and never leave the drive's device.
 * Names starting with a dot (Orbit's own .orbit- files among them) and the
 * console's system folders are hidden and can't be reached. A new folder and
 * a rename happen at once; copying, moving, deleting, unpacking, installing
 * and measuring run one at a time on their own thread. Copies are written in
 * a private staging folder and appear only when complete, and nothing is ever
 * replaced. What a download, a transfer from a computer, the installer,
 * ShadowMount or Orbit itself is using is locked. Saving a file to a phone or
 * computer uses a short-lived link: a browser's download can't send the
 * pairing token. */
#include "files.h"
#include "files_tree.h"
#include "packages.h"
#include <string.h>

#define PATH_LIMIT 768

struct FilesProgress {
    int64_t processed, total, size, sampled;
    double speed, sampled_at;
};

typedef struct {
    char id[24], action[12], state[16], name[256];
    Storage from, to;          /* the drives, as they were when it started */
    char path[PATH_LIMIT];     /* the entry, from its drive's top */
    char to_path[PATH_LIMIT];  /* copy and move: the destination folder */
    char origin[32];           /* install: its receipt */
    struct FilesProgress progress;
    char error[256];
    char preview[65];
    char password[129];
    bool password_given, final_phase; /* final_phase: a move removing its originals */
    atomic_bool pause, cancel;
} Operation;
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t wake = PTHREAD_COND_INITIALIZER;
static Operation op;
static cJSON *verification;
static bool present, stopping;
static atomic_bool stop_flag;

/* Files actions take turns with Library copies and Zero transfers. Downloads
 * keep running: they see this operation's names and space (storage_hold_*),
 * and its checks see theirs. */
static atomic_bool holding_space;
bool orbit_files_storage_claim(void) {
    pthread_mutex_lock(&orbit.mutex);
    bool busy = orbit.files_storage_busy || orbit.library_storage_busy || orbit.receiver_active || orbit.stop;
    if (!busy) orbit.files_storage_busy = true;
    pthread_mutex_unlock(&orbit.mutex);
    return !busy;
}
void orbit_files_storage_release(void) {
    atomic_store(&holding_space, false);
    pthread_mutex_lock(&orbit.mutex);
    orbit.files_storage_busy = false;
    memset(&orbit.holds[HOLD_FILES], 0, sizeof orbit.holds[HOLD_FILES]);
    pthread_cond_broadcast(&orbit.changed);
    pthread_mutex_unlock(&orbit.mutex);
}

const char *orbit_files_guard_state_path_locked(void) { return orbit.state_dir; }

/* ---- the operation ---- */

struct FilesWorkerStatus {
    const char *id, *action, *state, *name, *storage, *path, *to_storage, *to_path, *error;
    const cJSON *verification;
    int64_t processed, total, size;
    double speed;
};
extern cJSON *orbit_files_worker_status(const struct FilesWorkerStatus *snapshot);

bool orbit_files_blocks_shutdown(void) {
    pthread_mutex_lock(&lock);
    bool blocks = present && strcmp(op.state, "complete") && strcmp(op.state, "cancelled");
    pthread_mutex_unlock(&lock);
    return blocks;
}

cJSON *files_status(void) {
    pthread_mutex_lock(&lock);
    const struct FilesWorkerStatus snapshot = {
        op.id, op.action, op.state, op.name, op.from.id, op.path, op.to.id, op.to_path, op.error,
        verification, op.progress.processed, op.progress.total, op.progress.size, op.progress.speed,
    };
    cJSON *out = orbit_files_worker_status(present ? &snapshot : NULL);
    pthread_mutex_unlock(&lock);
    return out;
}
struct FilesRuntime {
    struct FilesProgress *progress;
    char (*state)[16], (*error)[256], (*password)[129];
    bool *password_given;
    bool paused, cancelled, stopping;
};

struct FilesRuntime orbit_files_runtime_locked(void) {
    return (struct FilesRuntime){
        &op.progress, &op.state, &op.error, &op.password, &op.password_given,
        atomic_load(&op.pause), atomic_load(&op.cancel), stopping,
    };
}

void orbit_files_runtime_wait_locked(void) { pthread_cond_wait(&wake, &lock); }
bool orbit_files_runtime_interrupted(void) { return atomic_load(&op.cancel) || atomic_load(&stop_flag); }

/* Called after releasing the Files lock. */
void orbit_files_runtime_hold_left(uint64_t left) {
    if (atomic_load(&holding_space)) storage_hold_left(HOLD_FILES, left);
}

const Storage *orbit_files_reservation_drive(bool unpack) { return unpack ? &op.from : &op.to; }

void orbit_files_reservation_commit_locked(const Storage *drive, uint64_t bytes) {
    orbit.holds[HOLD_FILES].device = drive->device;
    orbit.holds[HOLD_FILES].bytes = bytes;
    atomic_store(&holding_space, bytes > 0);
}

/* ---- each action, on the operation's thread ---- */

void orbit_files_copy_removing_originals(void) {
    pthread_mutex_lock(&lock);
    op.final_phase = true;
    atomic_store(&op.pause, false);
    pthread_mutex_unlock(&lock);
}
bool orbit_files_copy_destination(const char *name, const char *path) {
    pthread_mutex_lock(&orbit.mutex);
    copy_text(orbit.holds[HOLD_FILES].path, sizeof orbit.holds[HOLD_FILES].path, path);
    bool available = !storage_path_downloading_locked(path);
    pthread_mutex_unlock(&orbit.mutex);
    if (available) {
        pthread_mutex_lock(&lock);
        copy_text(op.name, sizeof op.name, name);
        pthread_mutex_unlock(&lock);
    }
    return available;
}
struct FilesRemovalJob {
    const char *root, *filename, *output, *status;
    uint64_t device;
    bool archive_kept;
};

struct FilesRemovalJob orbit_files_removal_job(const Job *job) {
    return (struct FilesRemovalJob){
        job->root, job->filename, job->output, job->status, (uint64_t)job->device, job->archive_kept,
    };
}

struct FilesWorkerDrive {
    const char *id, *root;
    uint64_t device, inode;
};

struct FilesWorkerOperation {
    const char *id, *action, *path, *to_path, *origin, *preview;
    struct FilesWorkerDrive from, to;
    const atomic_bool *cancel, *stop;
};

extern void *orbit_files_worker_take(void);

struct FilesWorkerOperation orbit_files_worker_operation(void) {
    return (struct FilesWorkerOperation){
        op.id, op.action, op.path, op.to_path, op.origin, op.preview,
        {op.from.id, op.from.root, op.from.device, op.from.inode},
        {op.to.id, op.to.root, op.to.device, op.to.inode}, &op.cancel, &stop_flag,
    };
}

void orbit_files_worker_name(char *output, size_t cap) {
    pthread_mutex_lock(&lock);
    copy_text(output, cap, op.name);
    pthread_mutex_unlock(&lock);
}

int orbit_files_worker_install(const char *folder, const char *leaf, char *error, size_t cap) {
    Job pin = {0};
    copy_text(pin.storage_id, sizeof pin.storage_id, op.from.id);
    copy_text(pin.root, sizeof pin.root, op.from.root);
    pin.device = op.from.device;
    pin.inode = op.from.inode;
    return packages_install_path(&pin, folder, leaf, op.origin, error, cap);
}

void orbit_files_worker_report(cJSON *report) {
    pthread_mutex_lock(&lock);
    cJSON_Delete(verification);
    verification = report;
    pthread_mutex_unlock(&lock);
}

/* ---- requests ---- */

bool orbit_files_receiving(void) {
    pthread_mutex_lock(&orbit.mutex);
    bool active = orbit.receiver_active;
    pthread_mutex_unlock(&orbit.mutex);
    return active;
}
/* Rust holds this mutex while applying admission and control decisions. */
void orbit_files_admission_lock(void) { pthread_mutex_lock(&lock); }
void orbit_files_admission_unlock(void) { pthread_mutex_unlock(&lock); }

struct FilesAdmissionState {
    const char *id, *action, *state, *storage, *path;
    const cJSON *verification;
    size_t stack_size;
    bool present, stopping, final_phase;
    const char *from_root, *to_storage, *to_root, *to_path, *name;
};

struct FilesAdmissionState orbit_files_admission_state(void) {
    return (struct FilesAdmissionState){
        op.id, op.action, op.state, op.from.id, op.path, verification,
        ORBIT_THREAD_STACK, present, stopping, op.final_phase,
        op.from.root, op.to.id, op.to.root, op.to_path, op.name,
    };
}

void orbit_files_admission_hold(const char *destination, const char *source) {
    storage_hold_paths(HOLD_FILES, destination, source);
}

struct FilesPreparation {
    const char *id, *action, *state, *name, *path, *to_path, *origin, *preview;
    struct FilesWorkerDrive from, to;
};

static void pinned_drive(Storage *out, const struct FilesWorkerDrive *drive) {
    copy_text(out->id, sizeof out->id, drive->id);
    copy_text(out->root, sizeof out->root, drive->root);
    out->device = (dev_t)drive->device;
    out->inode = (ino_t)drive->inode;
}

void orbit_files_admission_prepare(const struct FilesPreparation *preparation) {
    cJSON_Delete(verification);
    verification = NULL;
    memset(&op, 0, sizeof op);
    copy_text(op.id, sizeof op.id, preparation->id);
    copy_text(op.action, sizeof op.action, preparation->action);
    copy_text(op.state, sizeof op.state, preparation->state);
    copy_text(op.name, sizeof op.name, preparation->name);
    copy_text(op.path, sizeof op.path, preparation->path);
    copy_text(op.to_path, sizeof op.to_path, preparation->to_path);
    copy_text(op.origin, sizeof op.origin, preparation->origin);
    copy_text(op.preview, sizeof op.preview, preparation->preview);
    pinned_drive(&op.from, &preparation->from);
    pinned_drive(&op.to, &preparation->to);
    op.progress.size = -1;
    atomic_store(&op.pause, false);
    atomic_store(&op.cancel, false);
    present = true;
}

void orbit_files_admission_failed(const char *error) {
    copy_text(op.state, sizeof op.state, "failed");
    copy_text(op.error, sizeof op.error, error);
}

void orbit_files_admission_cancel(void) {
    atomic_store(&op.cancel, true);
    atomic_store(&op.pause, false);
    pthread_cond_broadcast(&wake);
}

void orbit_files_admission_password(const char *password) {
    copy_text(op.password, sizeof op.password, password);
    op.password_given = true;
    pthread_cond_broadcast(&wake);
}

void orbit_files_admission_pause(bool pause) {
    atomic_store(&op.pause, pause);
    pthread_cond_broadcast(&wake);
}

void *orbit_files_worker_begin_stop(void) {
    pthread_mutex_lock(&lock);
    stopping = true;
    atomic_store(&stop_flag, true);
    pthread_cond_broadcast(&wake);
    void *worker = orbit_files_worker_take();
    pthread_mutex_unlock(&lock);
    return worker;
}
