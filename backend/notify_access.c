#include "orbit.h"

void orbit_notification_settings_locked(unsigned *events, bool *console) {
    *events = orbit.notify_events;
    *console = orbit.download_notifications;
}

char *orbit_notification_version_locked(size_t *capacity) {
    *capacity = sizeof orbit.notified_update;
    return orbit.notified_update;
}

bool orbit_backend_test_mode(void) {
#ifdef ORBIT_TEST
    return true;
#else
    return false;
#endif
}
