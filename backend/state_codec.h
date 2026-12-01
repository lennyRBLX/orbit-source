#ifndef ORBIT_STATE_CODEC_H
#define ORBIT_STATE_CODEC_H
#include "orbit.h"
_Static_assert(DEBRID_MISSING == 3 && DEBRID_FAILED == 4 && DEBRID_TRANSIENT == 5,
               "Rust state codec debrid result values");

#define STATE_TEXT(field, width)
#define STATE_SCALAR(type, field)
#define STATE_ARRAY(type, field, width)
#define STATE_PLAN_TEXT(field, width) char field[width];
#define STATE_PLAN_SCALAR(type, field) type field;
typedef struct {
#include "state_job_fields.h"
} StateReplacement;
#undef STATE_TEXT
#undef STATE_SCALAR
#undef STATE_ARRAY
#undef STATE_PLAN_TEXT
#undef STATE_PLAN_SCALAR

#define STATE_TEXT(field, width) char field[width];
#define STATE_SCALAR(type, field) type field;
#define STATE_ARRAY(type, field, width) type field[width];
#define STATE_PLAN_TEXT(field, width)
#define STATE_PLAN_SCALAR(type, field)
typedef struct {
    const Release *release;
    StateReplacement replacement;
#include "state_job_fields.h"
} StateJob;
#undef STATE_TEXT
#undef STATE_SCALAR
#undef STATE_ARRAY
#undef STATE_PLAN_TEXT
#undef STATE_PLAN_SCALAR

typedef struct {
    const char *preferred_storage, *notified_update, *last_delivery, *shutdown_job, *history_files;
    const DownloadPolicy *policy;
    size_t token_count, hold_count;
    uint32_t notify_events, concurrent_downloads, download_connections;
    int64_t debrid_next_create;
    bool delete_archives, extract_archives, download_notifications, delete_packages, shutdown_when_done;
} StateDocument;

void orbit_state_read_job_locked(const Job *, StateJob *);
void orbit_state_read_document_locked(StateDocument *);
const char *orbit_state_shutdown_hold_locked(size_t);
const char *orbit_state_token_locked(size_t, int64_t *);
uint32_t orbit_state_firmware_locked(void);
bool orbit_state_restore_slot(const StateJob *);

#endif
