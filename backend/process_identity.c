#include "process_identity.h"
#include <stdbool.h>
#include <stdint.h>

extern OrbitProcessIdentity orbit_process_unchecked(bool desktop);

#if defined(ORBIT_PROCESS_IDENTITY_EXPERIMENT) && !defined(ORBIT_DESKTOP)
#include <ps5/kernel.h>

typedef intptr_t (*ProcessLookup)(uint32_t, const char *);
extern OrbitProcessIdentity orbit_process_probe(ProcessLookup lookup);

static intptr_t process_symbol(uint32_t handle, const char *name) {
    return kernel_dynlib_dlsym(-1, handle, name);
}
#endif

OrbitProcessIdentity orbit_process_identity(void) {
#ifdef ORBIT_DESKTOP
    return orbit_process_unchecked(true);
#elif defined(ORBIT_PROCESS_IDENTITY_EXPERIMENT)
    return orbit_process_probe(process_symbol);
#else
    return orbit_process_unchecked(false);
#endif
}
