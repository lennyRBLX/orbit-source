#ifndef ORBIT_RECEIVE_WORKER_H
#define ORBIT_RECEIVE_WORKER_H
#include <stdbool.h>
#include <stdint.h>

typedef struct Receiver Receiver;
typedef struct {
    char id[33];
    int64_t offset, size;
    bool failed, terminal, recovery_proof;
} OrbitReceiveWorkInfo;

void orbit_receive_lock(void);
void orbit_receive_unlock(void);
bool orbit_receive_wait_locked(uint32_t milliseconds);
void orbit_receive_wake_locked(void);
Receiver *orbit_receive_clone_locked(void);
OrbitReceiveWorkInfo orbit_receive_work_info(const Receiver *);
bool orbit_receive_matches_locked(const char *id, const char *owner);
void orbit_receive_chunk_started_locked(void);
bool orbit_receive_work_save(const Receiver *);
void orbit_receive_work_fallback(Receiver *, int64_t, bool);
void orbit_receive_work_clear_proof(Receiver *);
void orbit_receive_work_fail(Receiver *, const char *);
void orbit_receive_publish_work_locked(const Receiver *);

#endif
