#include "orbit.h"

/* Populated once at startup before autoboot settings or API requests run. */
struct AutobootContext {
    const char *root;
    int port;
    bool available;
};

struct AutobootContext orbit_autoboot_context(void) {
    return (struct AutobootContext){orbit.system_root, orbit.port, orbit.autoboot};
}
