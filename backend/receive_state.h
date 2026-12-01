#ifndef ORBIT_RECEIVE_STATE_H
#define ORBIT_RECEIVE_STATE_H
#include "orbit.h"
#include "receive_worker.h"

typedef struct { uint64_t device, inode; } OrbitReceiveFileIdentity;

typedef struct {
    const char *storage, *root;
    const Release *content;
    uint64_t device, inode;
} OrbitReceivePin;

typedef struct {
    OrbitReceivePin pin;
    const char *id, *owner, *state, *error, *hash, *folder, *filename;
    int64_t offset, size;
    OrbitReceiveFileIdentity identity;
    bool active, partials_retained, recovery_proof;
} OrbitReceiveFile;

typedef struct {
    OrbitReceivePin pin;
    const char *id, *owner, *state, *name, *last;
    int64_t files, bytes, total;
    OrbitReceiveFileIdentity identity;
    bool open;
} OrbitReceiveBundle;

void orbit_receive_file_view(const Receiver *, OrbitReceiveFile *);
void orbit_receive_bundle_view_locked(OrbitReceiveBundle *);
void orbit_receive_install_file(const OrbitReceiveFile *);
void orbit_receive_install_bundle(const OrbitReceiveBundle *);
void orbit_receive_change_owners_locked(const char *, bool, bool);
void orbit_receive_record_bundle_file_locked(const char *, int64_t);
void orbit_receive_apply_work(Receiver *, const OrbitReceiveFile *);

void orbit_receive_touch(void);
int orbit_receive_save_file(const Receiver *);
int orbit_receive_save_bundle_locked(void);

bool orbit_receive_storage_occupied_locked(void);
void orbit_receive_set_reservation_locked(bool active, uint64_t device, uint64_t bytes,
                                         const char *path, bool wake);
void orbit_receive_file_finished_locked(void);
void orbit_receive_update_file_locked(const char *state, const char *hash);
void orbit_receive_bundle_finished_locked(void);

#endif
