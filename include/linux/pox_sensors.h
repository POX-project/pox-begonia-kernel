/* SPDX-License-Identifier: GPL-2.0 */
/* Pox sensor switches: proximity override, sensor mutes, camera and mic blocks. */
#ifndef _LINUX_POX_SENSORS_H
#define _LINUX_POX_SENSORS_H

#include <linux/types.h>

/* A sensor class device registered under this name and minor. */
void pox_sensors_register(unsigned int minor, const char *name);
/* True when this class's data events are to be dropped. */
bool pox_sensor_muted(unsigned int minor);
/* The proximity value to report: the measured one, or the forced one. */
int pox_sensor_proximity(int value);
bool pox_camera_blocked(void);
bool pox_mic_blocked(void);
/* "key=value" pairs, space separated; keys left out keep their value. */
int pox_sensors_apply(const char *buf);
ssize_t pox_sensors_print(char *buf, size_t size);

#endif
