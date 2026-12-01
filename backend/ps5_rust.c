#ifndef ORBIT_DESKTOP
#include <errno.h>
#include <dirent.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdint.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/statvfs.h>
#include <sys/link_elf.h>
#include <time.h>
#include <unistd.h>

int orbit_unrar_input_fd(void);

/* Only the PS5 build of unrar_sys is compiled to call this function. Its
 * filename API receives a private token for the verified input descriptor. */
int orbit_unrar_open(const char *path, int flags, ...) {
    int fd = orbit_unrar_input_fd();
    if (fd >= 0 && flags == O_RDONLY && !strcmp(path, "/.orbit-unrar-input")) return dup(fd);
    errno = EACCES;
    return -1;
}

/* FreeBSD Rust std probes loaded ELF objects for backtrace symbolization.
 * The payload loader does not expose that iteration API. */
int dl_iterate_phdr(__dl_iterate_hdr_callback callback, void *context) {
    (void)callback;
    (void)context;
    return 0;
}

/* Thread names are optional in Rust std. */
int pthread_setname_np(pthread_t thread, const char *name) {
    (void)thread;
    (void)name;
    return 0;
}

/* Rust's FreeBSD thread::sleep requests a relative monotonic delay, but
 * clock_nanosleep can return ENOSYS on PS5. The Rust runtime expects an
 * errno value directly and uses the remaining delay to retry EINTR. */
int __wrap_clock_nanosleep(clockid_t clock, int flags,
                           const struct timespec *delay, struct timespec *remaining) {
    if (clock != CLOCK_MONOTONIC && clock != CLOCK_REALTIME) return EINVAL;
    if (flags != 0) return ENOTSUP;
    return nanosleep(delay, remaining) == 0 ? 0 : errno;
}

/* Keep the SDK's libc layouts on the C side of this boundary. */
typedef struct { int64_t seconds, nanos; } OrbitRustTimestamp;

typedef struct {
    uint32_t mode, links;
    uint64_t device, inode;
    int64_t size, blocks;
    OrbitRustTimestamp accessed, modified, changed;
} OrbitRustMetadata;

int orbit_fs_stat(int fd, const char *name, OrbitRustMetadata *out) {
    struct stat st;
    int rc = name ? fstatat(fd, name, &st, AT_SYMLINK_NOFOLLOW) : fstat(fd, &st);
    if (!rc) *out = (OrbitRustMetadata){
        st.st_mode, st.st_nlink, st.st_dev, st.st_ino, st.st_size, st.st_blocks,
        {st.st_atim.tv_sec, st.st_atim.tv_nsec},
        {st.st_mtim.tv_sec, st.st_mtim.tv_nsec},
        {st.st_ctim.tv_sec, st.st_ctim.tv_nsec},
    };
    return rc;
}

const char *orbit_fs_read_dir(DIR *dir) {
    struct dirent *entry = readdir(dir);
    return entry ? entry->d_name : NULL;
}

int orbit_fs_available(int fd, uint64_t *size) {
    struct statvfs st;
    if (fstatvfs(fd, &st)) return -1;
    uint64_t block = st.f_frsize ? st.f_frsize : st.f_bsize;
    *size = block && st.f_bavail > UINT64_MAX / block ? UINT64_MAX : st.f_bavail * block;
    return 0;
}
#endif
