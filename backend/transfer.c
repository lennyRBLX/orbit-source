#include "trust_store.h"
#include "orbit.h"
#include "power.h"
#include "firmware.h"
#include "image_format.h"
#include "packages.h"
#include "archive_account.h"
#include "viking_session.h"
#include "debrid.h"
#include "extract.h"
#include "provider_network.h"
#include "remote_sources.h"
#include "links.h"
#include "transfer_writer.h"
#include <ctype.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>
#include <sys/stat.h>
#include <sys/statvfs.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>
#ifdef ORBIT_BENCHMARK
#include "transfer_benchmark.h"
#endif
_Static_assert(sizeof(off_t) >= 8, "Orbit requires 64-bit file offsets");
_Static_assert(ORBIT_MAX_RANGES == 64, "Match the Rust transfer range capacity");
typedef struct {
    uint64_t peak, writes, syncs;
    double wait_seconds, write_seconds, sync_seconds;
} WriterStats;
typedef struct {
    int64_t *durable;
    int64_t total;
    unsigned count;
} TransferWriterJob;

TransferWriterJob orbit_transfer_writer_job(Job *job) {
    return (TransferWriterJob){job->range_received, job->total, job->range_count};
}

void orbit_transfer_writer_progress_locked(Job *job, int64_t received, double speed) {
    job->received = received;
    job->speed = speed;
}

void orbit_transfer_writer_stats_locked(Job *job, int64_t received, const WriterStats *stats) {
    job->received = received;
    job->transfer_stats.peak_buffered = stats->peak;
    job->transfer_stats.write_calls = stats->writes;
    job->transfer_stats.sync_calls = stats->syncs;
    job->transfer_stats.buffer_wait_seconds = stats->wait_seconds;
    job->transfer_stats.write_seconds = stats->write_seconds;
    job->transfer_stats.sync_seconds = stats->sync_seconds;
}

typedef struct {
    const char *etag, *modified;
    bool torbox;
} TransferJobRoute;

TransferJobRoute orbit_transfer_job_route(const Job *j) {
    if (!j) return (TransferJobRoute){.etag = "", .modified = ""};
    return (TransferJobRoute){
        j->etag, j->modified, !strcmp(j->delivery, "torbox")
    };
}

typedef struct {
    const char *filename;
    const int64_t *durable;
    bool archive_ready, segmented, resume_recorded, keep_packed, mirror;
} TransferJobDisk;

TransferJobDisk orbit_transfer_job_disk(const Job *j) {
    return (TransferJobDisk){
        j->filename, j->range_received, j->archive_ready, j->segmented,
        j->segmented || j->received || j->etag[0] || j->modified[0], j->keep_packed,
        j->mirror_id[0] || j->mirror_first[0]
    };
}

typedef struct {
    const Release *release;
    const int64_t *ranges;
    DownloadPolicy policy;
} TransferJobSeed;

TransferJobSeed orbit_transfer_job_seed_locked(Job *j) {
    return (TransferJobSeed){&j->release, j->range_received, orbit.download_policy};
}

bool orbit_transfer_job_stopped(const Job *j) {
    return atomic_load(&orbit.stop) || (j && (atomic_load(&j->pause) || atomic_load(&j->cancel)));
}

typedef struct {
    const char *agent, *viking_agent;
    bool use_socket_callback, allow_test_http;
} TransferOptions;

TransferOptions orbit_transfer_options(void) {
    return (TransferOptions){
        .agent = "OrbitStore/" ORBIT_VERSION,
        .viking_agent = "Mozilla/5.0 OrbitStore/" ORBIT_VERSION,
#if defined(ORBIT_BENCHMARK) || !defined(ORBIT_DESKTOP)
        .use_socket_callback = true,
#endif
#ifdef ORBIT_TEST
        .allow_test_http = true,
#endif
    };
}

unsigned orbit_transfer_job_ranges(const Job *j) { return j ? j->range_count : 0; }
unsigned orbit_transfer_job_connections(const Job *j) { return j->transfer_connections; }

typedef struct {
    unsigned attempts, retries, delay;
    bool has_validator;
} TransferRetryPolicy;

TransferRetryPolicy orbit_transfer_job_retry_policy_locked(const Job *j) {
    return (TransferRetryPolicy){
        j->attempts, orbit.download_policy.retries, orbit.download_policy.delay,
        j->etag[0] || j->modified[0]
    };
}

void orbit_transfer_range_attempt_locked(Job *j, unsigned attempts) {
    if (j->attempts < attempts) j->attempts = attempts;
    state_save_locked();
}

typedef struct {
    Release *release;
    int64_t received;
    uint64_t peak, writes, syncs;
    double wait_seconds, write_seconds, sync_seconds;
} TransferBenchmarkJob;

TransferBenchmarkJob orbit_transfer_benchmark_job(Job *j) {
    return (TransferBenchmarkJob){
        &j->release, j->received, j->transfer_stats.peak_buffered,
        j->transfer_stats.write_calls, j->transfer_stats.sync_calls,
        j->transfer_stats.buffer_wait_seconds, j->transfer_stats.write_seconds,
        j->transfer_stats.sync_seconds
    };
}

void orbit_transfer_benchmark_etag(Job *j, const char *etag) {
    copy_text(j->etag, sizeof j->etag, etag);
}

int orbit_transfer_benchmark_stage(Job *j, unsigned count, int64_t size) {
    j->range_count = j->transfer_connections = count;
    j->segmented = true;
    j->total = size;
    return state_save_locked();
}

extern unsigned orbit_transfer_retry_source(const char *, const char *);

static unsigned retry_source(const Job *job) {
    return orbit_transfer_retry_source(job->release.source, job->delivery);
}

typedef struct {
    const Release *release;
    const char *filename, *id, *password;
    const atomic_bool *pause, *cancel, *stop;
} TransferArchive;

TransferArchive orbit_transfer_extraction_job(const Job *j) {
    return (TransferArchive){
        &j->release, j->filename, j->id,
        j->archive_password[0] ? j->archive_password : j->release.archive_password,
        &j->pause, &j->cancel, &orbit.stop
    };
}

bool orbit_transfer_extraction_wait_locked(Job *j) {
    copy_text(j->status, sizeof j->status, "waiting-extraction");
    j->extracted = 0;
    j->archive_locked = false;
    j->speed = 0;
    j->output[0] = 0;
    return !orbit.delete_archives;
}

void orbit_transfer_extraction_sample_locked(Job *j, int64_t written, bool update_speed, double speed) {
    j->extracted = written;
    if (update_speed) j->speed = speed;
}

void orbit_transfer_inspected_locked(Job *j, int64_t size, const char *format) {
    j->inspected_size = size;
    copy_text(j->inspected_format, sizeof j->inspected_format, format);
}

void orbit_transfer_extraction_failed_locked(Job *j, bool password) {
    j->extracted = 0;
    j->archive_locked = password;
}

void orbit_transfer_extraction_published_locked(Job *j, const char *output, uint32_t firmware,
                                                bool backport, bool kept) {
    copy_text(j->output, sizeof j->output, output);
    j->extracted_firmware = firmware;
    j->extracted_backport = backport;
    j->archive_kept = kept;
    j->archive_ready = false;
}

typedef struct { unsigned *retries; bool started; } TransferTorboxState;

TransferTorboxState orbit_transfer_torbox_state_locked(Job *j) {
    return (TransferTorboxState){&j->debrid_retries, j->debrid_id >= 0 || j->debrid_submitted};
}

void orbit_transfer_delivery_phase_locked(Job *j, const char *phase) {
    copy_text(j->delivery_phase, sizeof j->delivery_phase, phase);
}

typedef struct {
    const Release *release;
    const char *mirror, *first;
    const atomic_bool *cancel;
    char *error;
    size_t error_cap;
    bool filename_empty, archive_ready, prefer_torbox, verified, torbox, direct_missing, state_failed;
} TransferMirrorState;

TransferMirrorState orbit_transfer_mirror_state_locked(Job *j) {
    return (TransferMirrorState){
        &j->release, j->mirror_id, j->mirror_first, &j->cancel, j->error, sizeof j->error,
        !j->filename[0], j->archive_ready, j->mirror_torbox, j->mirror_verified,
        !strcmp(j->delivery, "torbox"), j->direct_missing, orbit.state_failed
    };
}

void orbit_transfer_mirror_select_locked(Job *j, const char *id, bool torbox) {
    copy_text(j->mirror_id, sizeof j->mirror_id, id);
    j->mirror_torbox = torbox;
}

void orbit_transfer_mirror_reset_locked(Job *j, bool torbox, bool browser) {
    if (!torbox) copy_text(j->delivery, sizeof j->delivery, "direct");
    j->browser_pending = browser;
    j->direct_missing = j->mirror_verified = false;
    j->debrid_fallback = DEBRID_UNTRIED;
    j->debrid_submitted = false;
    j->debrid_submitted_at = 0;
    j->debrid_progress = 0;
    j->error[0] = j->delivery_phase[0] = 0;
    j->attempts = 0;
    j->retry_at = 0;
    copy_text(j->status, sizeof j->status, "queued");
}

void orbit_transfer_mirror_provider_locked(Job *j, bool browser, unsigned result) {
    copy_text(j->delivery, sizeof j->delivery, "direct");
    j->delivery_phase[0] = j->debrid_account[0] = 0;
    j->debrid_id = j->debrid_file = -1;
    j->debrid_submitted = false;
    j->debrid_submitted_at = 0;
    j->debrid_progress = 0;
    j->debrid_fallback = result;
    j->mirror_torbox |= j->release.mirror_key[0] != 0;
    j->mirror_verified = false;
    j->browser_pending = browser;
    j->attempts = 0;
    j->retry_at = 0;
    j->error[0] = 0;
    copy_text(j->status, sizeof j->status, "queued");
}

typedef struct {
    const atomic_bool *cancel_signal;
    const char *status;
    time_t *retry_at, *source_retry_at;
    unsigned *attempts;
    bool *retry_worker;
    char *verification;
    size_t verification_cap;
    int64_t received;
    unsigned retry_limit, retry_delay, debrid_fallback;
    bool torbox, paused, stopped, remove, keep_resume, archive_ready, direct_missing, segmented;
} TransferFinishState;

TransferFinishState orbit_transfer_finish_state_locked(Job *j) {
    return (TransferFinishState){
        &j->cancel, j->status, &j->retry_at, &orbit.source_retry_at[retry_source(j)],
        &j->attempts, &j->retry_worker, j->verification, sizeof j->verification, j->received,
        orbit.download_policy.retries, orbit.download_policy.delay, j->debrid_fallback,
        !strcmp(j->delivery, "torbox"), j->pause, orbit.stop, j->remove, j->etag[0] || j->modified[0],
        j->archive_ready, j->direct_missing, j->segmented
    };
}

void orbit_transfer_set_received_locked(Job *j, int64_t bytes) { j->received = bytes; }

int64_t orbit_transfer_received_locked(const Job *j) { return j->received; }

/* The next retry starts the count again. */
void orbit_transfer_reset_attempts_locked(Job *j) { j->attempts = 0; }

void orbit_transfer_reset_debrid_watch_locked(Job *j, bool reset) {
    j->speed = 0;
    if (reset) {
        j->debrid_watch = 0;
        j->debrid_retries = 0;
    }
}

void orbit_transfer_complete_locked(Job *j) {
    power_download_completed();
    /* A link installation leaves no file behind to record or install. */
    if (j->stream_install) return;
    packages_completed(j, j->id, j->output[0] ? j->output : j->filename, true);
}

bool orbit_transfer_stream_install_locked(const Job *j) { return j->stream_install; }

/* The installer is fed from the link; install_after still orders a chain. */
void orbit_job_set_stream_install_locked(Job *j) {
    j->stream_install = true;
    j->auto_install = false;
    state_save_locked();
}

/* Keep a package file instead: the job becomes a normal download. */
void orbit_job_clear_stream_install_locked(Job *j) {
    j->stream_install = false;
    state_save_locked();
}

const char *orbit_transfer_install_after_locked(const Job *j) { return j->install_after; }

void orbit_transfer_finish_notice_locked(Job *j, bool done, char *notice, size_t cap) {
    if (notify_wanted_locked(done ? NOTIFY_DOWNLOAD_FINISHED : NOTIFY_DOWNLOAD_FAILED))
        release_download_title(&j->release, notice, cap);
}

void orbit_transfer_cancel_partial_locked(Job *j) {
    job_delete_partial_locked(j, j->error, sizeof j->error);
}

int orbit_transfer_reset_partial_locked(Job *j) {
    j->received = 0;
    j->segmented = false;
    j->range_count = 0;
    memset(j->range_received, 0, sizeof j->range_received);
    j->etag[0] = j->modified[0] = 0;
    return state_save_locked();
}

void orbit_transfer_verifying_locked(Job *j) {
    copy_text(j->status, sizeof j->status, "verifying");
    j->speed = 0;
    state_save_locked();
}

int orbit_transfer_archive_ready_locked(Job *j) {
    j->archive_ready = true;
    return state_save_locked();
}

typedef struct {
    const Release *original;
    const char *etag, *modified, *storage_id, *root;
    unsigned attempts, connections, ranges;
    bool archive_ready, segmented, has_mirror, first_mirror, replacement, torbox, allow_test;
} TransferAttemptState;

TransferAttemptState orbit_transfer_attempt_state_locked(Job *j) {
    return (TransferAttemptState){
        .original = &j->release, .etag = j->etag, .modified = j->modified, .attempts = j->attempts,
        .storage_id = j->storage_id, .root = j->root,
        .connections = j->transfer_connections, .ranges = j->range_count, .archive_ready = j->archive_ready,
        .segmented = j->segmented, .torbox = !strcmp(j->delivery, "torbox"),
        .has_mirror = j->mirror_id[0] != 0, .first_mirror = j->mirror_first[0] != 0, .replacement = j->replacement.phase[0] != 0,
#ifdef ORBIT_TEST
        .allow_test = true,
#endif
    };
}

void orbit_transfer_rebind_locked(Job *j) {
    if (storage_rebind_locked(j) && storage_mark_locked(j)) (void)state_save_locked();
}

typedef struct {
    const char *id;
    uint64_t device, inode;
} TransferDestination;

TransferDestination orbit_transfer_destination_locked(const Job *job) {
    return (TransferDestination){job->storage_id, (uint64_t)job->device, (uint64_t)job->inode};
}

void orbit_transfer_set_fetch_size_locked(Job *job, int64_t length) {
    job->total = job->release.size = length;
}

int orbit_transfer_save_identity_locked(Job *j, int64_t offset, const char *etag, const char *modified) {
    if (!offset) {
        copy_text(j->etag, sizeof j->etag, etag);
        copy_text(j->modified, sizeof j->modified, modified);
    }
    j->received = offset;
    return state_save_locked();
}

int orbit_transfer_job_save_layout_locked(Job *j, unsigned count, int64_t offset) {
    j->segmented = true;
    j->range_count = count;
    j->range_received[0] = offset;
    return state_save_locked();
}

typedef struct {
    unsigned concurrent, connections, max_connections, default_connections, retries;
    bool stopping, state_failed;
} TransferSettings;

TransferSettings orbit_transfer_settings_locked(void) {
    return (TransferSettings){
        orbit.concurrent_downloads, orbit.download_connections, ORBIT_MAX_RANGES,
        ORBIT_DEFAULT_CONNECTIONS, orbit.download_policy.retries, orbit.stop, orbit.state_failed
    };
}

typedef struct {
    const char *status;
    unsigned order, attempts, connections;
    time_t retry_at, source_retry_at;
    bool active, retry_worker, awaiting_replacement, browser, torbox, pause, cancel;
} TransferJobRow;

TransferJobRow orbit_transfer_job_locked(Job *j) {
    return (TransferJobRow){
        j->status, j->order, j->attempts, j->transfer_connections, j->retry_at,
        orbit.source_retry_at[retry_source(j)], job_active(j), j->retry_worker,
        job_awaits_replacement(j), j->browser_pending, !strcmp(j->delivery, "torbox"), j->pause, j->cancel
    };
}

void orbit_transfer_set_retry_locked(Job *j, bool retain) { j->retry_worker = retain; }
void orbit_transfer_set_retry_at_locked(Job *j, time_t at) { j->retry_at = at; }
void orbit_transfer_set_connections_locked(Job *j, unsigned count) { j->transfer_connections = count; }

void orbit_transfer_set_status_locked(Job *j, const char *status, const char *error) {
    copy_text(j->status, sizeof j->status, status);
    if (error) copy_text(j->error, sizeof j->error, error);
}

bool orbit_transfer_notice_locked(Job *j, char *out, size_t cap) {
    if (!notify_wanted_locked(NOTIFY_DOWNLOAD_FAILED)) return false;
    release_download_title(&j->release, out, cap);
    return true;
}

int orbit_transfer_browser_start_locked(Job *j) {
    return browser_start_queued_locked(j, j->error, sizeof j->error);
}

bool orbit_transfer_source_enabled_locked(Job *j) { return source_enabled_locked(&j->release); }

bool orbit_transfer_paths_conflict_locked(const Job *j, const Job *other) {
    return other->id[0] && strcmp(other->status, "complete") &&
           strcmp(other->status, "cancelled") && job_paths_overlap(j, other);
}
