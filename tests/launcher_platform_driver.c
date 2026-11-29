/* Bridge the launcher to host-controlled stand-ins for the PS5 APIs. */
#include "install.h"
#include <dlfcn.h>
#include <errno.h>
#include <inttypes.h>
#include <ps5/kernel.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <time.h>

static const char *installer;
static int user_result, appinst_result, install_result, metadata_after, waits;
static bool metadata, registered;

static int install_title(const char *title, const char *parent, void *options) {
    printf("mock install-title %s %s %d\n", title, parent, options != NULL);
    return install_result;
}

static int refresh_system(void *options) {
    printf("mock refresh-system %d\n", options != NULL);
    if (!metadata_after) metadata = true;
    return install_result;
}

int orbit_test_nanosleep(const struct timespec *delay, struct timespec *remaining) {
    printf("mock sleep %jd %ld %d\n", (intmax_t)delay->tv_sec, delay->tv_nsec, remaining != NULL);
    if (++waits == metadata_after) metadata = true;
    return 0;
}

static int title_exists(const char *id, int *out) {
    printf("mock title-exists %s\n", id);
    *out = registered;
    return 0;
}

int kernel_dynlib_handle(pid_t pid, const char *basename, uint32_t *handle) {
    printf("mock kernel-handle %jd %s\n", (intmax_t)pid, basename);
    *handle = 2;
    return 0;
}

intptr_t kernel_dynlib_resolve(pid_t pid, uint32_t handle, const char *nid) {
    printf("mock kernel-resolve %jd %" PRIu32 " %s\n", (intmax_t)pid, handle, nid);
    return !strcmp(installer, "nid") ? (intptr_t)install_title : 0;
}

void *orbit_test_dlsym(void *handle, const char *symbol) {
    printf("mock dlsym %d %s\n", handle == RTLD_DEFAULT, symbol);
    if (!strcmp(installer, "name") && !strcmp(symbol, "sceAppInstUtilAppInstallTitleDir"))
        return (void *)install_title;
    if (!strcmp(installer, "refresh") && !strcmp(symbol, "sceAppInstUtilAppInstallAll"))
        return (void *)refresh_system;
    if (!strcmp(installer, "refresh") && !strcmp(symbol, "sceAppInstUtilAppExists"))
        return (void *)title_exists;
    return NULL;
}

int orbit_test_lstat(const char *path, struct stat *out) {
    printf("mock lstat %s\n", path);
    if (!strcmp(path, "/user/appmeta")) {
        out->st_mode = S_IFDIR;
        return 0;
    }
    if (metadata && !strcmp(path, "/user/appmeta/ORBT00001/param.json")) {
        out->st_mode = S_IFREG;
        out->st_size = 200;
        return 0;
    }
    errno = ENOENT;
    return -1;
}

int sceUserServiceInitialize(void *options) {
    printf("mock user-init %d\n", options != NULL);
    return user_result;
}

int sceAppInstUtilInitialize(void) {
    puts("mock appinst-init");
    return appinst_result;
}

int sceAppInstUtilTerminate(void) {
    puts("mock appinst-term");
    return 0;
}

int sceUserServiceTerminate(void) {
    puts("mock user-term");
    return 0;
}

void orbit_launcher_record_error(const char *step, int system_error, int platform_error) {
    printf("mock error %s %s %08x\n", step,
           !system_error ? "0" : system_error == ENOSYS ? "ENOSYS" : system_error == ENOENT ? "ENOENT" : "other",
           (unsigned)platform_error);
}

int orbit_launcher_ensure_at(int state, const char *parent, bool (*registration_missing)(void),
                             int (*prepare)(void), int (*register_title)(void)) {
    printf("mock ensure-at %d %s\n", state, parent);
    printf("mock registration-missing %d\n", registration_missing());
    if (prepare()) return -1;
    return register_title() ? -1 : 1;
}

int main(int argc, char **argv) {
    if (argc != 8) return 2;
    installer = argv[1];
    user_result = atoi(argv[2]);
    appinst_result = atoi(argv[3]);
    install_result = (int)strtol(argv[4], NULL, 10);
    metadata = atoi(argv[5]);
    metadata_after = atoi(argv[6]);
    registered = atoi(argv[7]);
    int code = orbit_launcher_ensure(42);
    printf("result %d %s\n", code, orbit_launcher_registration_method());
}
