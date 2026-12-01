#ifndef ORBIT_DEBRID_ACCOUNT_H
#define ORBIT_DEBRID_ACCOUNT_H

#include "debrid.h"

#define DEBRID_KEY_CAP 513

typedef struct {
    char account[65];
    bool connected, busy, fresh, scheduled, has_key;
    time_t cache_retry_at;
} DebridAccountView;

typedef struct {
    const char *delivery, *status;
    bool present, retry_worker;
} DebridPauseJob;

/* All account views and key copies require orbit.mutex. */
DebridAccountView orbit_debrid_account_locked(void);
bool orbit_debrid_copy_key_locked(char key[DEBRID_KEY_CAP]);
bool orbit_debrid_stopped_locked(void);
void orbit_debrid_invalidate_key_locked(const char *key);
void orbit_debrid_cache_retry_locked(time_t deadline);
DebridPauseJob orbit_debrid_pause_view_locked(const Job *job);
void orbit_debrid_pause_write_locked(Job *job, const char *status);
const char *orbit_debrid_last_delivery_locked(void);

int64_t orbit_debrid_web_job_file(const Job *job);
void orbit_debrid_web_set_job_file_locked(Job *job, int64_t file_id);

typedef struct {
    int64_t id, file;
    time_t submitted_at, watch;
    double progress;
    unsigned attempts, retries;
    DebridResult fallback;
    bool submitted, direct_missing;
} DebridJobState;

typedef struct {
    time_t next;
    unsigned retries;
} DebridSubmissionClock;

DebridJobState orbit_debrid_job_state_locked(const Job *job);
void orbit_debrid_set_job_state_locked(Job *job, const DebridJobState *state);
DebridSubmissionClock orbit_debrid_submission_clock_locked(void);
void orbit_debrid_set_next_create_locked(time_t next);
const char *orbit_debrid_job_account(const Job *job);
const char *orbit_debrid_job_release_id(const Job *job);
typedef struct {
    char *output;
    size_t capacity;
} DebridErrorBuffer;

void orbit_debrid_bind_delivery_locked(Job *job, const char *delivery, const char *account);
bool orbit_debrid_state_failed_locked(void);
int orbit_debrid_delete_partial_locked(Job *job);
DebridErrorBuffer orbit_debrid_job_error_locked(Job *job);
void orbit_debrid_mark_fallback_locked(Job *job, const char *status);
typedef struct {
    const Release *release, *mirror;
    bool mirror_selected, paused, cancelled;
} DebridJobGate;

DebridJobGate orbit_debrid_job_gate_locked(const Job *job);

#endif
