#include "catalog_archive.h"
#include "network.h"
#include "orbit.h"
#include <openssl/rand.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
/* Built-in connection diagnostic. Live catalogue rows use compact wire indexes. */
static Release releases[1];
Orbit orbit = {.releases = releases,
               .mutex = PTHREAD_MUTEX_INITIALIZER,
               .changed = PTHREAD_COND_INITIALIZER,
               .port = ORBIT_HTTP_PORT,
               .state_fd = -1,
               .delete_archives = true,
               .extract_archives = true,
               .download_notifications = true,
               .notify_events = NOTIFY_EVENTS_ALL,
               .download_policy = DOWNLOAD_POLICY_DEFAULT,
               .concurrent_downloads = ORBIT_DEFAULT_DOWNLOADS,
               .download_connections = ORBIT_DEFAULT_CONNECTIONS};
bool orbit_state_stopping_locked(void) { return orbit.stop; }
size_t *orbit_favorites_count(void) { return &orbit.favorite_count; }
char *orbit_favorites_ids(void) { return (char *)&orbit.favorites; }
size_t orbit_favorites_capacity(void) { return sizeof orbit.favorites / sizeof *orbit.favorites; }

Release *orbit_remote_rows_locked(size_t *count) {
    *count = orbit.remote_release_count;
    return orbit.remote_releases;
}

void orbit_remote_clear_rows_locked(void) {
    free(orbit.remote_releases);
    orbit.remote_releases = NULL;
    orbit.remote_release_count = 0;
}

void copy_text(char *to, size_t cap, const char *s) {
    if (cap)
        snprintf(to, cap, "%s", s ? s : "");
}
const char *json_text(const cJSON *o, const char *k) {
    const cJSON *v = cJSON_GetObjectItemCaseSensitive(o, k);
    return cJSON_IsString(v) ? v->valuestring : "";
}
int64_t json_int(const cJSON *o, const char *k) {
    const cJSON *v = cJSON_GetObjectItemCaseSensitive(o, k);
    return cJSON_IsNumber(v) ? (int64_t)v->valuedouble : 0;
}
void random_hex(char *out, size_t n) {
    unsigned char b[32];
    if (n > 32 || RAND_bytes(b, (int)n) != 1) {
        fputs("Secure randomness unavailable\n", stderr);
        exit(1);
    }
    for (size_t i = 0; i < n; i++)
        snprintf(out + 2 * i, 3, "%02x", b[i]);
}
Release *release_find_into_locked(const char *id, Release *out) {
    if (catalog_archive_find_locked(id, out)) return out;
    return release_find(id);
}
Job *job_find(const char *id) {
    for (size_t i = 0; i < orbit.job_count; i++)
        if (!strcmp(orbit.jobs[i].id, id))
            return &orbit.jobs[i];
    return NULL;
}
void orbit_state_wait_until_locked(time_t deadline) {
    const struct timespec until = {.tv_sec = deadline};
    pthread_cond_timedwait(&orbit.changed, &orbit.mutex, &until);
}

const Job *orbit_state_job_row(size_t i, unsigned *order) {
    const Job *job = &orbit.jobs[i];
    if (!job->id[0]) return NULL;
    *order = job->order;
    return job;
}

extern int orbit_state_save(void);
int state_save_locked(void) { return orbit_state_save(); }
int orbit_state_dir(void) { return orbit.state_fd; }
void orbit_state_record_failure(bool failed) { orbit.state_failed = failed; }

void orbit_state_legacy_backup_created(void) { orbit.queue_backup_created = true; }

typedef struct {
    const char *preferred, *notified, *shutdown_job, *history_files, *last_delivery;
    time_t next_create;
    unsigned notifications, downloads, connections;
    unsigned present, enabled;
} SavedSettings;

size_t orbit_state_download_limit(void) { return ORBIT_MAX_DOWNLOADS; }
size_t orbit_state_connection_limit(void) { return ORBIT_MAX_RANGES; }

void orbit_state_restore_settings(const SavedSettings *settings) {
    const unsigned present = settings->present, enabled = settings->enabled;
    if (present & 1U) orbit.debrid_next_create = settings->next_create;
    copy_text(orbit.preferred_storage, sizeof orbit.preferred_storage, settings->preferred);
    if (present & 2U) orbit.delete_archives = (enabled & 2U) != 0;
    if (present & 4U) orbit.extract_archives = (enabled & 4U) != 0;
    if (present & 8U) orbit.download_notifications = (enabled & 8U) != 0;
    if (present & 16U) orbit.notify_events = settings->notifications;
    if (strlen(settings->notified) < sizeof orbit.notified_update)
        copy_text(orbit.notified_update, sizeof orbit.notified_update, settings->notified);
    if (present & 32U) orbit.delete_packages = (enabled & 32U) != 0;
    orbit.shutdown_when_done = (enabled & 64U) != 0;
    copy_text(orbit.shutdown_job, sizeof orbit.shutdown_job, settings->shutdown_job);
    copy_text(orbit.history_files, sizeof orbit.history_files, settings->history_files);
    copy_text(orbit.last_delivery, sizeof orbit.last_delivery, settings->last_delivery);
    if (settings->downloads) orbit.concurrent_downloads = settings->downloads;
    if (settings->connections) orbit.download_connections = settings->connections;
}

void orbit_state_restore_hold(size_t index, const char *hold) {
    if (index < sizeof orbit.shutdown_holds / sizeof *orbit.shutdown_holds)
        copy_text(orbit.shutdown_holds[index], sizeof orbit.shutdown_holds[index], hold);
}

bool orbit_state_add_token(const char *token, time_t used) {
    if (orbit.token_count == sizeof orbit.tokens / sizeof *orbit.tokens) return false;
    orbit.token_used[orbit.token_count] = used;
    copy_text(orbit.tokens[orbit.token_count++], sizeof *orbit.tokens, token);
    return true;
}

size_t orbit_state_game_id_capacity(void) { return ORBIT_GAME_ID_CAP; }

void orbit_state_restore_saved_lists(const cJSON *o) {
    download_policy_load(o, &orbit.download_policy);
    favorites_reconcile_catalogue_locked();
}
