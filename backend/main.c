#include "orbit.h"
#include "state_file.h"
#include "remote_sources.h"
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#ifndef ORBIT_DESKTOP
#include <ps5/kernel.h>
#endif
#ifdef ORBIT_INSTALL_LAUNCHER
#include "install.h"
#endif
#ifdef ORBIT_EMBED_RUNTIME
/* The runtime this payload saves on the console; see the runtime image target in Makefile. */
extern const unsigned char orbit_runtime_image[], orbit_runtime_image_end[];
#endif
struct OrbitBootPlatform {
    const unsigned char *runtime;
    size_t runtime_size, worker_stack;
    unsigned workers;
    int port;
    bool desktop, launcher;
    size_t catalogue_capacity;
};

struct OrbitBootOptions {
    const char *state, *storage, *catalogue, *system_root;
    int port;
    bool desktop, listen_all, autoboot;
};

extern int orbit_boot_run(int argc, char **argv, const struct OrbitBootPlatform *platform);

const char *orbit_boot_apply(const struct OrbitBootOptions *options) {
    copy_text(orbit.state_dir, sizeof orbit.state_dir, options->state);
    copy_text(orbit.desktop_storage, sizeof orbit.desktop_storage, options->storage);
#ifdef ORBIT_DESKTOP
    copy_text(orbit.desktop_catalogue, sizeof orbit.desktop_catalogue, options->catalogue);
#endif
    copy_text(orbit.system_root, sizeof orbit.system_root, options->system_root);
    orbit.port = options->port;
    orbit.desktop = options->desktop;
    orbit.listen_all = options->listen_all;
    orbit.autoboot = options->autoboot;
    return orbit.state_dir;
}

#ifdef ORBIT_STARTUP_TRACE
#include <openssl/err.h>
extern void orbit_trace(const char *);
extern void orbit_trace_number(const char *, long);
extern int orbit_fs_probe(int);
#endif

void orbit_service_trace(const char *step, int result) {
#ifdef ORBIT_STARTUP_TRACE
    if (!strcmp(step, "curl_global_init") || !strcmp(step, "state_load")) {
        orbit_trace_number(step, result);
        if (!strcmp(step, "curl_global_init") && result) {
            unsigned long error;
            char text[256];
            while ((error = ERR_get_error()) != 0) {
                ERR_error_string_n(error, text, sizeof text);
                orbit_trace(text);
            }
        }
    } else orbit_trace(step);
#else
    (void)step;
    (void)result;
#endif
}

unsigned orbit_service_trace_seconds(void) {
#ifdef ORBIT_STARTUP_TRACE
    return 20;
#else
    return 0;
#endif
}

int orbit_service_trace_fs(int state_fd) {
#ifdef ORBIT_STARTUP_TRACE
    return orbit_fs_probe(state_fd);
#else
    (void)state_fd;
    return 0;
#endif
}

void orbit_service_log(const char *message, bool is_error) {
    if (is_error) fprintf(stderr, "%s\n", message);
    else puts(message);
}

void orbit_service_state_fd(int fd) { orbit.state_fd = fd; }

void orbit_service_configure_signals(void (*callback)(int)) {
    signal(SIGTERM, callback);
    signal(SIGINT, callback);
}

bool orbit_service_identity(void) {
    orbit.process_identity = orbit_process_identity();
    return orbit.process_identity.state != ORBIT_PROCESS_UNCHECKED;
}

void orbit_service_pairing(const char *instance, const char *code) {
    copy_text(orbit.instance_id, sizeof orbit.instance_id, instance);
    copy_text(orbit.pair_code, sizeof orbit.pair_code, code);
}

uint32_t orbit_service_firmware(void) {
#ifndef ORBIT_DESKTOP
    orbit.firmware = kernel_get_fw_version();
#endif
    return orbit.firmware;
}

const char *orbit_service_launcher_state(void) { return orbit.launcher_status; }

void orbit_service_launcher_prepare(void) {
#ifdef ORBIT_INSTALL_LAUNCHER
    copy_text(orbit.launcher_status, sizeof orbit.launcher_status, "checking");
#else
    copy_text(orbit.launcher_status, sizeof orbit.launcher_status, "not-included");
#endif
}

int orbit_service_launcher_install(void) {
#ifdef ORBIT_INSTALL_LAUNCHER
    int result = orbit_launcher_ensure(orbit.state_fd);
    pthread_mutex_lock(&orbit.mutex);
    copy_text(orbit.launcher_status, sizeof orbit.launcher_status, result >= 0 ? "ready" : "error");
    copy_text(orbit.launcher_error, sizeof orbit.launcher_error, orbit_launcher_last_error());
    copy_text(orbit.launcher_registration_method, sizeof orbit.launcher_registration_method,
              orbit_launcher_registration_method());
    pthread_mutex_unlock(&orbit.mutex);
    return result;
#else
    return 0;
#endif
}

void orbit_service_stop_workers(void) {
    pthread_mutex_lock(&orbit.mutex);
    orbit.stop = true;
    pthread_cond_broadcast(&orbit.changed);
    pthread_mutex_unlock(&orbit.mutex);
}

void orbit_service_ready(void) {
    pthread_mutex_lock(&orbit.mutex);
    orbit.startup_complete = true;
    pthread_mutex_unlock(&orbit.mutex);
}

void orbit_service_clear_catalogue(void) {
    cJSON_Delete(orbit.catalog);
    cJSON_Delete(orbit.addons);
}

/* Only the host fixture boot path mutates this catalogue before service start. */
struct OrbitBootFixture {
    Release *releases;
    size_t count;
    cJSON *catalogue, *addons;
    uint32_t *firmware;
};

struct OrbitBootFixture orbit_boot_fixture(void) {
    return (struct OrbitBootFixture){
        orbit.releases, orbit.release_count, orbit.catalog, orbit.addons, &orbit.firmware,
    };
}

int main(int argc, char **argv) {
    /* The payload loader can close its output pipe before Orbit is ready. */
    signal(SIGPIPE, SIG_IGN);
    orbit_service_trace("main: stdio", 0);
#ifdef ORBIT_TEST
    state_file_enable_test_delay();
    pspkg_enable_test_origin();
#endif
    setvbuf(stdout, NULL, _IOLBF, 0);
    const struct OrbitBootPlatform platform = {
#ifdef ORBIT_EMBED_RUNTIME
        .runtime = orbit_runtime_image,
        .runtime_size = (size_t)(orbit_runtime_image_end - orbit_runtime_image),
#endif
        .worker_stack = ORBIT_THREAD_STACK, .workers = ORBIT_MAX_DOWNLOADS,
        .port = orbit.port,
#ifdef ORBIT_DESKTOP
        .desktop = true,
        .catalogue_capacity = sizeof orbit.desktop_catalogue,
#endif
#ifdef ORBIT_INSTALL_LAUNCHER
        .launcher = true,
#endif
    };
    return orbit_boot_run(argc, argv, &platform);
}
