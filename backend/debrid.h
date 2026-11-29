#ifndef ORBIT_DEBRID_H
#define ORBIT_DEBRID_H
#include "orbit.h"
/* Only the backend sees account credentials or temporary CDN addresses. */
int debrid_start(void);
void debrid_stop(void);
cJSON *debrid_status(void);
int debrid_action(const cJSON *input, char *error, size_t cap);
/* Called under orbit.mutex; does not perform network requests. */
int debrid_prepare_locked(const Release *release, Job *job, char *error, size_t cap);
/* A zero size means TorBox has yet to report a file length. */
bool debrid_size_allowed(int64_t size);
/* Reported host limits are advisory. */
bool debrid_default_locked(const Release *release);
bool debrid_link_covered_locked(const Release *release);
unsigned debrid_cache_revision_locked(const Release *release);
/* A validated file can come from cache or the account. An optional retry time
 * distinguishes a throttled lookup from a completed miss. */
bool debrid_web_metadata(const Release *release, unsigned revision, bool check_account_list, int64_t *size, time_t *retry_at);
bool debrid_job_account_locked(const Job *job);
/* Runs on the download worker. */
DebridResult debrid_resolve(Job *job, const Release *route, Release *resolved, time_t *retry_at,
                   char *error, size_t cap);
bool debrid_resume_after_missing_locked(Job *job, const Release *route);
bool debrid_transfer_url_allowed(const char *url);
#endif
