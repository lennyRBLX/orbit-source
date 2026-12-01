#include "orbit.h"

struct DiagnosticJob {
    const char *source, *status, *error;
    unsigned attempts, connections;
    int64_t received, total;
    uint64_t peak_buffered, write_calls, sync_calls;
    double buffer_wait_seconds, write_seconds, sync_seconds;
};

struct DiagnosticJob orbit_diagnostic_job_locked(const Job *job) {
    return (struct DiagnosticJob){
        job->release.source, job->status, job->error, job->attempts,
        job->transfer_connections ? job->transfer_connections : job->segmented ? job->range_count : 1,
        job->received, job->total,
        job->transfer_stats.peak_buffered, job->transfer_stats.write_calls, job->transfer_stats.sync_calls,
        job->transfer_stats.buffer_wait_seconds, job->transfer_stats.write_seconds, job->transfer_stats.sync_seconds,
    };
}

struct DiagnosticSystem {
    const char *launcher_status, *launcher_method, *process_status;
    unsigned firmware, catalogue_revision;
    int original_length, current_length, native_result;
    bool desktop, state_healthy, queue_backup, launcher_error;
};

struct DiagnosticSystem orbit_diagnostic_system_locked(void) {
    return (struct DiagnosticSystem){
        orbit.launcher_status, orbit.launcher_registration_method,
        orbit_process_state(orbit.process_identity.state),
        orbit.firmware, orbit.catalog_revision,
        orbit.process_identity.original_length, orbit.process_identity.current_length,
        orbit.process_identity.native_result,
        orbit.desktop, !orbit.state_failed, orbit.queue_backup_created, orbit.launcher_error[0] != 0,
    };
}

const char *orbit_diagnostic_version(void) { return ORBIT_VERSION; }

struct DiagnosticDrive {
    char id[24], label[64], root[512];
    uint64_t device, inode;
    bool external;
};

size_t orbit_diagnostic_drives(struct DiagnosticDrive *out, size_t capacity) {
    Storage drives[ORBIT_MAX_STORAGE];
    size_t count = storage_list(drives);
    if (count > capacity) count = capacity;
    for (size_t i = 0; i < count; i++) {
        copy_text(out[i].id, sizeof out[i].id, drives[i].id);
        copy_text(out[i].label, sizeof out[i].label, drives[i].label);
        copy_text(out[i].root, sizeof out[i].root, drives[i].root);
        out[i].device = (uint64_t)drives[i].device;
        out[i].inode = (uint64_t)drives[i].inode;
        out[i].external = drives[i].external;
    }
    return count;
}

size_t orbit_diagnostic_drive_capacity(void) { return ORBIT_MAX_STORAGE; }
