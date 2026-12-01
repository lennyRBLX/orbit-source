#ifndef ORBIT_FD_IO_H
#define ORBIT_FD_IO_H
#include <errno.h>
#include <stddef.h>
#include <unistd.h>

/* Write at the current offset, retrying interrupted and short writes. */
static inline int fd_write_all(int fd, const void *data, size_t size) {
    const unsigned char *next = data;
    while (size) {
        ssize_t written = write(fd, next, size);
        if (written < 0 && errno == EINTR) continue;
        if (written <= 0) return -1;
        next += written;
        size -= (size_t)written;
    }
    return 0;
}
#endif
