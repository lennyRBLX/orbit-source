#ifndef ORBIT_RECEIVE_H
#define ORBIT_RECEIVE_H
#include "orbit.h"
#define ORBIT_RECEIVE_CHUNK (8U * 1024U * 1024U)
#define ORBIT_RECEIVE_WINDOW 4U
int receive_start(void);
void receive_stop(void);
bool receive_available(void);
#endif
