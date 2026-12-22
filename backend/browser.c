#include "orbit.h"
#include "pspkg.h"
#include "network.h"
#include <string.h>
#include <time.h>

/* One user-requested session, held only in memory. The queue receives a validated
 * selected file route, never arbitrary browser bytes or account credentials. */
static struct {
    pthread_cond_t changed;
    bool ready, stop, pending, busy, return_to_browser, native_dialog, dialog_opened, account;
    bool check_account, resolving, pspkg_fetch, pspkg_download;
    atomic_bool cancel;
    char id[33], state[16], message[256], job_id[33], title[128], client_id[65];
    char queued_job_id[sizeof ((Job *)0)->id];
    char mirror_page[sizeof ((Release *)0)->browser_url];
    char native_failure[256];
    char pspkg_release_id[sizeof ((Release *)0)->id];
    char pspkg_game[sizeof ((Release *)0)->game_id], pspkg_status[32];
    bool pspkg_torbox;
    PspkgLink pspkg_links[PSPKG_CHOICE_LIMIT], pspkg_selected;
    size_t pspkg_selected_index;
    size_t pspkg_count;
    time_t pspkg_expires;
    Release release;
    Storage storage;
    Job refresh_job;
    int64_t started_ms, capture_ms, link_ms, validation_ms, queued_ms, finished_ms;
    uint64_t scanned_bytes;
    unsigned candidates, browser_processes;
    unsigned validations, validation_failures;
    bool last_validation_failed;
    const char *native_failure_kind;
    const char *diagnostic_provider, *diagnostic_operation;
    int32_t native_error;
} session = {.changed = PTHREAD_COND_INITIALIZER};

static int64_t milliseconds(void) {
    struct timespec now;
    return clock_gettime(CLOCK_MONOTONIC, &now) ? 0 :
        (int64_t)now.tv_sec * 1000 + now.tv_nsec / 1000000;
}
static bool available(void) {
#ifdef ORBIT_TEST
    return true;
#else
    return !orbit.desktop;
#endif
}
static void state_locked(const char *state, const char *message) {
    copy_text(session.state, sizeof session.state, state);
    copy_text(session.message, sizeof session.message, message);
}
int orbit_browser_capture_validate(Release *r, char *etag, char *modified, char *error, size_t cap) {
    const int64_t start = milliseconds();
    int result = transfer_validate_capture(r, &session.cancel, etag, modified, error, cap);
    pthread_mutex_lock(&orbit.mutex);
    session.validation_ms += milliseconds() - start;
    session.validations++;
    session.validation_failures += result != 0;
    session.last_validation_failed = result != 0;
    pthread_mutex_unlock(&orbit.mutex);
    return result;
}
typedef struct {
    atomic_bool *cancel;
    bool native_dialog;
} BrowserCaptureControl;

BrowserCaptureControl orbit_browser_capture_control(void) {
    return (BrowserCaptureControl){&session.cancel, session.native_dialog};
}


bool orbit_browser_capture_opened(void) {
    pthread_mutex_lock(&orbit.mutex);
    bool opened = session.dialog_opened;
    pthread_mutex_unlock(&orbit.mutex);
    return opened;
}

void orbit_browser_capture_started(void) {
    pthread_mutex_lock(&orbit.mutex);
    session.capture_ms = milliseconds() - session.started_ms;
    pthread_mutex_unlock(&orbit.mutex);
}

void orbit_browser_capture_scanned(uint64_t bytes, unsigned count, bool found) {
    pthread_mutex_lock(&orbit.mutex);
    if (count) {
        session.scanned_bytes = bytes;
        session.browser_processes = count;
    }
    if (found) {
        session.link_ms = milliseconds() - session.started_ms;
        session.candidates++;
    }
    pthread_mutex_unlock(&orbit.mutex);
}

const char *orbit_browser_queue_mirror_locked(const Job *job) { return job->mirror_id; }

void orbit_browser_session_resolving_locked(bool resolving) { session.resolving = resolving; }
void orbit_browser_session_return_locked(bool to_browser) { session.return_to_browser = to_browser; }
void orbit_browser_session_page_locked(const char *page) {
    copy_text(session.mirror_page, sizeof session.mirror_page, page);
}
bool orbit_browser_session_cancelled_locked(void) { return session.stop || atomic_load(&session.cancel); }

void orbit_browser_pspkg_scan_stats(uint64_t bytes, unsigned processes, unsigned candidates) {
    pthread_mutex_lock(&orbit.mutex);
    session.scanned_bytes = bytes;
    session.browser_processes = processes;
    session.candidates = candidates;
    pthread_mutex_unlock(&orbit.mutex);
}

bool orbit_browser_pspkg_torbox_requested_locked(void) { return session.pspkg_torbox; }
bool orbit_browser_pspkg_torbox_job(const Job *job) { return !strcmp(job->delivery, "torbox"); }

void orbit_browser_pspkg_status_locked(const char *status) {
    copy_text(session.pspkg_status, sizeof session.pspkg_status, status);
}

void orbit_browser_pspkg_store_locked(const PspkgLink *links, size_t count, time_t expires, const char *id) {
    memcpy(session.pspkg_links, links, count * sizeof session.pspkg_links[0]);
    session.pspkg_count = count;
    session.pspkg_expires = expires;
    if (id) copy_text(session.pspkg_release_id, sizeof session.pspkg_release_id, id);
}

PspkgLink *orbit_browser_pspkg_cached_locked(size_t *count) {
    *count = session.pspkg_count;
    return session.pspkg_links;
}

struct BrowserPspkgChoice {
    const PspkgLink *link;
    const Storage *storage;
    size_t index;
    bool intermediate;
};

struct BrowserPspkgChoice orbit_browser_pspkg_choice_locked(void) {
    return (struct BrowserPspkgChoice){&session.pspkg_selected, &session.storage,
        session.pspkg_selected_index, session.pspkg_selected.intermediate};
}

struct BrowserWork {
    const Release *release;
    const Job *refresh;
    const char *queued, *game, *failure, *phase;
    atomic_bool *cancel;
    bool stopped, orbit_stopped, cancelled, native, opened, account, check;
    bool resolving, pspkg_fetch, pspkg_download, to_browser, desktop;
};

struct BrowserWork orbit_browser_worker_view_locked(void) {
    return (struct BrowserWork){
        &session.release, &session.refresh_job,
        session.queued_job_id, session.pspkg_game, session.native_failure, session.state,
        &session.cancel, session.stop, orbit.stop, atomic_load(&session.cancel),
        session.native_dialog, session.dialog_opened, session.account, session.check_account,
        session.resolving, session.pspkg_fetch, session.pspkg_download, session.return_to_browser, orbit.desktop,
    };
}

struct BrowserJobSelection {
    const char *status, *etag, *modified;
    int64_t received;
    uint64_t device, inode;
    unsigned attempts;
    bool browser_pending, paused, cancelled;
};

struct BrowserJobSelection orbit_browser_worker_job_locked(const Job *job) {
    return (struct BrowserJobSelection){
        job->status, job->etag, job->modified, job->received, job->device, job->inode, job->attempts,
        job->browser_pending, atomic_load(&job->pause), atomic_load(&job->cancel),
    };
}

const char *orbit_browser_worker_job_id(const Job *job) { return job->id; }

bool orbit_browser_worker_wait_locked(void) {
    while (!session.pending && !session.stop)
        pthread_cond_wait(&session.changed, &orbit.mutex);
    if (session.stop) return false;
    session.pending = false;
    return true;
}

void orbit_browser_worker_stop_locked(void) {
    session.stop = true;
    atomic_store(&session.cancel, true);
    pthread_cond_signal(&session.changed);
}

void orbit_browser_worker_account_error_locked(const char *message) {
    copy_text(session.native_failure, sizeof session.native_failure, message);
}

int orbit_browser_worker_port(void) { return ORBIT_HTTP_PORT; }

/* Lock-held access to native queue and session storage. */
const Storage *orbit_browser_queue_storage_locked(void) { return &session.storage; }

void orbit_browser_queue_record_locked(const Job *job) {
    copy_text(session.job_id, sizeof session.job_id, job->id);
    session.queued_ms = milliseconds() - session.started_ms;
}

void orbit_browser_queue_clear_phase_locked(Job *job) { job->delivery_phase[0] = 0; }

void orbit_browser_queue_verified_locked(Job *job, bool accepted, const char *etag, const char *modified) {
    job->browser_pending = !accepted;
    job->mirror_verified = accepted && job->mirror_id[0];
    copy_text(job->etag, sizeof job->etag, etag);
    copy_text(job->modified, sizeof job->modified, modified);
}

int browser_start(void) {
    pthread_mutex_lock(&orbit.mutex);
    /* Readiness only. No thread or native service until an explicit request. */
    session.ready = true;
    pthread_mutex_unlock(&orbit.mutex);
    return 0;
}
extern int orbit_browser_worker_spawn(size_t stack);
static int start_worker_locked(void) { return orbit_browser_worker_spawn(ORBIT_THREAD_STACK); }
/* Rust chooses the session transition. These adapters apply it to lock-held storage. */
typedef struct {
    const Release *release;
    const Storage *storage;
    const Job *refresh;
    const char *client, *title, *provider, *operation;
    bool native, return_to_browser, resolving, account, check_account, pspkg_fetch, pspkg_download;
} BrowserSessionStart;

void orbit_browser_session_initialize_locked(const BrowserSessionStart *start) {
    session.account = start->account;
    session.check_account = start->check_account;
    session.pspkg_fetch = start->pspkg_fetch;
    session.pspkg_download = start->pspkg_download;
    session.resolving = start->resolving;
    session.release = *start->release;
    if (start->storage) session.storage = *start->storage;
    session.native_dialog = start->native;
    session.dialog_opened = false;
    session.native_failure[0] = session.job_id[0] = 0;
    copy_text(session.client_id, sizeof session.client_id, start->client);
    session.return_to_browser = start->return_to_browser;
    memset(&session.refresh_job, 0, sizeof session.refresh_job);
    if (start->refresh) session.refresh_job = *start->refresh;
    copy_text(session.title, sizeof session.title, start->title);
    random_hex(session.id, 16);
    session.started_ms = milliseconds();
    session.capture_ms = session.link_ms = session.validation_ms = 0;
    session.queued_ms = session.finished_ms = 0;
    session.scanned_bytes = session.candidates = session.browser_processes = 0;
    session.validations = session.validation_failures = 0;
    session.last_validation_failed = false;
    session.native_failure_kind = NULL;
    session.native_error = 0;
    session.diagnostic_provider = start->provider;
    session.diagnostic_operation = start->operation;
}

void orbit_browser_session_publish_locked(void) {
    session.busy = session.pending = true;
    atomic_store(&session.cancel, false);
    pthread_cond_signal(&session.changed);
}

typedef struct {
    bool record_time, clear_release, clear_download, clear_pspkg_fetch, clear_pspkg_download;
} BrowserSessionFinish;

void orbit_browser_session_finish_locked(const BrowserSessionFinish *finish) {
    if (finish->clear_release) memset(&session.release, 0, sizeof session.release);
    if (finish->clear_download) {
        session.mirror_page[0] = session.queued_job_id[0] = 0;
        memset(&session.refresh_job, 0, sizeof session.refresh_job);
        session.resolving = false;
    }
    if (finish->clear_pspkg_fetch) session.pspkg_fetch = false;
    if (finish->clear_pspkg_download) {
        memset(&session.pspkg_selected, 0, sizeof session.pspkg_selected);
        session.pspkg_download = false;
    }
    if (finish->record_time) session.finished_ms = milliseconds() - session.started_ms;
    session.busy = false;
}

struct BrowserQueueAdmission { bool busy, ready, stopped, available; };

struct BrowserQueueAdmission orbit_browser_queue_admission_locked(void) {
    return (struct BrowserQueueAdmission){session.busy, session.ready, session.stop, available()};
}

void orbit_browser_queue_id_locked(const char *id) {
    copy_text(session.queued_job_id, sizeof session.queued_job_id, id);
}

/* Borrowed native session fields. The Rust caller holds orbit.mutex while
 * reading the view and publishing any changes to the worker. */
typedef struct {
    const char *id, *state, *message, *job_id, *title, *client_id, *page, *native_failure;
    const char *pspkg_release_id, *pspkg_game, *pspkg_status;
    const char *diagnostic_provider, *diagnostic_operation, *native_failure_kind;
    const PspkgLink *links;
    size_t count;
    int64_t expires, elapsed, started, capture, link, validation, queued, now;
    uint64_t scanned_bytes;
    unsigned candidates, browser_processes, validations, validation_failures;
    int32_t native_error;
    bool available, busy, native_dialog, dialog_opened, account, check_account;
    bool resolving, pspkg_fetch, cancelled, last_validation_failed;
} BrowserView;

bool orbit_browser_busy_locked(void) { return session.busy; }

void orbit_browser_view_locked(BrowserView *out) {
    *out = (BrowserView){
        .id = session.id, .state = session.state, .message = session.message, .job_id = session.job_id,
        .title = session.title, .client_id = session.client_id,
        .page = session.mirror_page[0] ? session.mirror_page : session.release.browser_url,
        .native_failure = session.native_failure,
        .pspkg_release_id = session.pspkg_release_id, .pspkg_game = session.pspkg_game,
        .pspkg_status = session.pspkg_status, .diagnostic_provider = session.diagnostic_provider,
        .diagnostic_operation = session.diagnostic_operation, .native_failure_kind = session.native_failure_kind,
        .links = session.pspkg_links, .count = session.pspkg_count, .expires = session.pspkg_expires,
        .elapsed = session.busy && session.started_ms ? milliseconds() - session.started_ms : session.finished_ms,
        .started = session.started_ms, .capture = session.capture_ms, .link = session.link_ms,
        .validation = session.validation_ms, .queued = session.queued_ms, .now = time(NULL),
        .scanned_bytes = session.scanned_bytes, .candidates = session.candidates,
        .browser_processes = session.browser_processes, .validations = session.validations,
        .validation_failures = session.validation_failures, .native_error = session.native_error,
        .available = session.ready && available() && !session.stop, .busy = orbit_browser_busy_locked(),
        .native_dialog = session.native_dialog, .dialog_opened = session.dialog_opened,
        .account = session.account, .check_account = session.check_account, .resolving = session.resolving,
        .pspkg_fetch = session.pspkg_fetch, .cancelled = atomic_load(&session.cancel),
        .last_validation_failed = session.last_validation_failed,
    };
}

void orbit_browser_clear_choices_locked(void) {
    memset(session.pspkg_links, 0, sizeof session.pspkg_links);
    session.pspkg_count = 0;
}

void orbit_browser_opened_locked(void) { session.dialog_opened = true; }
void orbit_browser_cancel_locked(void) { atomic_store(&session.cancel, true); }
void orbit_browser_failure_locked(const char *kind, const char *message, int32_t code) {
    session.native_failure_kind = kind;
    session.native_error = code;
    copy_text(session.native_failure, sizeof session.native_failure, message);
}
void orbit_browser_state_locked(const char *state, const char *message) { state_locked(state, message); }
int orbit_browser_start_worker_locked(void) { return start_worker_locked(); }

const Release *orbit_browser_job_release(const Job *job) { return &job->release; }
const char *orbit_browser_job_storage(const Job *job) { return job->storage_id; }
bool orbit_browser_storage_matches(const Storage *storage, const Job *job) {
    return !strcmp(storage->root, job->root) && storage->device == job->device && storage->inode == job->inode;
}

void orbit_browser_pspkg_select_locked(const PspkgLink *choice, size_t index, bool torbox) {
    session.pspkg_selected = choice ? *choice : (PspkgLink){0};
    session.pspkg_selected_index = index;
    session.pspkg_torbox = torbox;
}

void orbit_browser_pspkg_bind_cache_locked(const char *id, const char *game) {
    orbit_browser_clear_choices_locked();
    session.pspkg_expires = 0;
    copy_text(session.pspkg_release_id, sizeof session.pspkg_release_id, id);
    copy_text(session.pspkg_game, sizeof session.pspkg_game, game);
}
