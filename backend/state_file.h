#ifndef ORBIT_STATE_FILE_H
#define ORBIT_STATE_FILE_H
#include <stddef.h>
/* Atomic replacement for an independently serialized file in a directory. */
int state_file_replace(int directory, const char *name, const char *temporary,
                       const char *data, size_t length);
#ifdef ORBIT_TEST
void state_file_enable_test_delay(void);
#endif
#endif
