#include "browser_platform.h"

#ifndef ORBIT_DESKTOP
#include <stddef.h>
#include <string.h>
#include <sys/types.h>
#include <sys/proc.h>
#include <sys/sysctl.h>
#include <sys/user.h>

typedef enum { ORBIT_PROBE_ALL, ORBIT_PROBE_PROCESS, ORBIT_PROBE_MAP } OrbitProbeQuery;

int orbit_probe_query(OrbitProbeQuery kind, int pid, void *buffer, size_t *size) {
    static const int kinds[] = {KERN_PROC_PROC, KERN_PROC_PID, KERN_PROC_VMMAP};
    if ((unsigned)kind >= sizeof kinds / sizeof *kinds) return -1;
    int mib[] = {CTL_KERN, KERN_PROC, kinds[kind], pid};
    return sysctl(mib, 4, buffer, size, NULL, 0);
}

typedef struct {
    int pid;
    int64_t seconds, micros;
    char name[sizeof ((ProbeTarget *)0)->name];
} OrbitProbeProcess;

bool orbit_probe_process_record(const unsigned char *bytes, size_t length, OrbitProbeProcess *output) {
    struct kinfo_proc entry = {0};
    if (length < offsetof(struct kinfo_proc, ki_comm) + sizeof entry.ki_comm) return false;
    memcpy(&entry, bytes, length < sizeof entry ? length : sizeof entry);
    *output = (OrbitProbeProcess){entry.ki_pid, entry.ki_start.tv_sec, entry.ki_start.tv_usec, ""};
    memcpy(output->name, entry.ki_comm, sizeof output->name);
    return true;
}

typedef struct {
    uint64_t start, end;
    bool anonymous_type, readable, writable, executable, no_dump, file_backed;
} OrbitProbeMapping;

bool orbit_probe_mapping_record(const unsigned char *bytes, size_t length, OrbitProbeMapping *output) {
    struct kinfo_vmentry entry = {0};
    if (length < offsetof(struct kinfo_vmentry, kve_path) + 1) return false;
    memcpy(&entry, bytes, length < sizeof entry ? length : sizeof entry);
    *output = (OrbitProbeMapping){
        entry.kve_start, entry.kve_end,
        entry.kve_type == KVME_TYPE_DEFAULT || entry.kve_type == KVME_TYPE_SWAP,
        !!(entry.kve_protection & KVME_PROT_READ), !!(entry.kve_protection & KVME_PROT_WRITE),
        !!(entry.kve_protection & KVME_PROT_EXEC), !!(entry.kve_flags & KVME_FLAG_NOCOREDUMP),
        entry.kve_path[0] != 0,
    };
    return true;
}
#endif
