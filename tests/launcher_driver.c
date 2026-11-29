/* Supply a filesystem-backed registration service to the host launcher. */
#ifdef __linux__
#define _POSIX_C_SOURCE 200809L
#endif
#include "install.h"
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/stat.h>
#include <unistd.h>

static int state, prepared, registered, prepare_error, register_error;

static bool registration_missing(void) {
    struct stat st;
    return fstatat(state, "fixture-registration", &st, AT_SYMLINK_NOFOLLOW) && errno == ENOENT;
}

static int prepare(void) {
    prepared++;
    if (!prepare_error) return 0;
    orbit_launcher_record_error("title-registration-unavailable", ENOSYS, 0);
    return -1;
}

static int register_title(void) {
    registered++;
    if (register_error) {
        orbit_launcher_record_error("register-title", 0, register_error);
        return -1;
    }
    int fd = openat(state, "fixture-registration", O_WRONLY | O_CREAT | O_NOFOLLOW, 0600);
    if (fd < 0 || close(fd)) {
        perror("fixture-registration");
        exit(2);
    }
    return 0;
}

int main(int argc, char **argv) {
    if (argc != 5) return 2;
    state = open(argv[1], O_RDONLY | O_DIRECTORY);
    if (state < 0) {
        perror(argv[1]);
        return 2;
    }
    prepare_error = atoi(argv[3]);
    register_error = atoi(argv[4]);
    int code = orbit_launcher_ensure_at(state, argv[2], registration_missing, prepare, register_title);
    printf("result %d %d %d\n%s\n", code, prepared, registered, orbit_launcher_last_error());
    close(state);
    return 0;
}
