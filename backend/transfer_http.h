#ifndef ORBIT_TRANSFER_HTTP_H
#define ORBIT_TRANSFER_HTTP_H
#include "orbit.h"

/* One response, reset whenever libcurl begins another HTTP response. */
typedef struct {
    long status;
    int64_t length, start, end, total;
    time_t retry_at;
    char etag[256], modified[128], type[128], error[256], disposition[512];
    bool accepted, challenge, unsupported_range, link_answered;
} TransferResponse;

typedef struct {
    TransferResponse *response;
    const Release *release;
    const char *etag, *modified;
    int64_t offset, limit;
    bool guarded, torbox, has_owner, probe, range_probe, capture_probe, link_probe;
} TransferHeaderContext;

size_t orbit_transfer_header(char *, size_t, size_t, void *);
bool orbit_transfer_strong_etag(const char *);
size_t orbit_transfer_body(char *, size_t, size_t, void *);
int orbit_transfer_progress(void *, int64_t, int64_t, int64_t, int64_t);
int orbit_transfer_prerequisite(void *, char *, char *, int, int);
#endif
