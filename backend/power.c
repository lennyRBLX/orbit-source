#include "power.h"
#ifndef ORBIT_DESKTOP
#include <dlfcn.h>
#endif

/* Rust owns the shutdown schedule. These borrowed fields require orbit.mutex. */
struct PowerSettings {
    const char *selected;
    const char (*holds)[16][65];
    bool enabled, receiver_active, files_storage_busy, library_storage_busy;
};
struct PowerJob {
    const char *id, *status;
    bool history_removing;
};
_Static_assert(sizeof orbit.shutdown_job == 24, "Power job ID capacity");
_Static_assert(sizeof orbit.shutdown_holds / sizeof *orbit.shutdown_holds == 16, "Power hold slots");
_Static_assert(sizeof *orbit.shutdown_holds == 65, "Power owner capacity");

struct PowerSettings orbit_power_read_locked(void) {
    return (struct PowerSettings){
        orbit.shutdown_job, &orbit.shutdown_holds, orbit.shutdown_when_done,
        orbit.receiver_active, orbit.files_storage_busy, orbit.library_storage_busy,
    };
}

struct PowerJob orbit_power_job_locked(const Job *job) {
    return (struct PowerJob){job->id, job->status, job->history_removing};
}

void orbit_power_set_preference_locked(bool enabled, const char *selected) {
    orbit.shutdown_when_done = enabled;
    copy_text(orbit.shutdown_job, sizeof orbit.shutdown_job, selected);
}

void orbit_power_set_hold_locked(size_t index, const char *owner) {
    copy_text(orbit.shutdown_holds[index], sizeof orbit.shutdown_holds[index], owner);
}

void orbit_power_stop_locked(void) { orbit.stop = true; }

bool orbit_power_test_mode(void) {
#ifdef ORBIT_TEST
    return true;
#else
    return false;
#endif
}

#ifndef ORBIT_DESKTOP
static pthread_once_t platform_once = PTHREAD_ONCE_INIT;
static int (*request_shutdown)(int);

static void load_platform(void) {
    void *module = dlopen("libSceSystemService.sprx", RTLD_NOW | RTLD_LOCAL);
    if (module) request_shutdown = (int (*)(int))dlsym(module, "sceShellCoreUtilRequestShutdown");
}
#endif

bool orbit_power_platform_available(void) {
#ifdef ORBIT_DESKTOP
    return false;
#else
    pthread_once(&platform_once, load_platform);
    return request_shutdown != NULL;
#endif
}

bool orbit_power_platform_shutdown(void) {
#ifdef ORBIT_DESKTOP
    return false;
#else
    return request_shutdown && request_shutdown(2) >= 0;
#endif
}
