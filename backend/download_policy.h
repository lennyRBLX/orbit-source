#ifndef ORBIT_DOWNLOAD_POLICY_H
#define ORBIT_DOWNLOAD_POLICY_H
#include "cJSON.h"
#include <stdbool.h>
#include <stdint.h>
typedef struct { unsigned retries, delay, timeout, min_speed; } DownloadPolicy;
#define DOWNLOAD_POLICY_DEFAULT {3, 10, 60, 1}
/* Values are retries, seconds, seconds and KiB/s for the entire game. */
void download_policy_json(cJSON *object, const DownloadPolicy *policy);
void download_policy_load(const cJSON *object, DownloadPolicy *policy);
typedef struct { double since; int64_t bytes; } DownloadHealth;
bool download_stalled(DownloadHealth *health, double now, int64_t bytes, const DownloadPolicy *policy);
unsigned download_connections(unsigned count, unsigned attempts);
#endif
