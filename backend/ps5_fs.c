/* SDK v0.43's raw *at stubs leave FreeBSD errors in rax with carry set.
 * Normalize them to POSIX -1/errno before the application sees a descriptor.
 * Linked with --wrap on PS5 only; desktop builds use the host libc.
 */
#ifndef ORBIT_DESKTOP
#include <errno.h>
#include <fcntl.h>
#include <stdarg.h>
#include <stdint.h>
#include <sys/stat.h>
#include <unistd.h>

extern int orbit_ps5_openat(int dir, const char *path, int flags, int mode);

/* Keep the variadic libc entry point in C. The normalized syscall and the
 * fixed-arity filesystem entry points are provided by the Rust backend. */
int __wrap_openat(int dir, const char *path, int flags, ...) {
    int mode = 0;
    if (flags & O_CREAT) {
        va_list args;
        va_start(args, flags);
        mode = va_arg(args, int);
        va_end(args);
    }
    return orbit_ps5_openat(dir, path, flags, mode);
}
#endif
