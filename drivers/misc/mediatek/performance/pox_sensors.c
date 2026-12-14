// SPDX-License-Identifier: GPL-2.0
/*
 * Sensor switches, all off at every boot.
 *
 *   /sys/kernel/pox_sensors: camera= mic= motion= light= proximity=
 *
 * proximity: 0 measured, 1 always far, 2 always near. The others are 0 or 1.
 * A muted sensor stops sending data; flush events still pass, so the HAL never
 * waits forever. A blocked camera fails to power on; the camera HAL does not
 * recover from that by itself, so it is restarted on unblock. A blocked microphone
 * records silence; the modem's call path does not pass through here.
 */
#include <linux/bitmap.h>
#include <linux/init.h>
#include <linux/kernel.h>
#include <linux/kobject.h>
#include <linux/pid.h>
#include <linux/pox_sensors.h>
#include <linux/sched/signal.h>
#include <linux/string.h>
#include <linux/sysfs.h>

enum { POX_PROX_MEASURED, POX_PROX_FAR, POX_PROX_NEAR };

#define POX_MINORS 256

static DECLARE_BITMAP(pox_motion_minors, POX_MINORS);
static DECLARE_BITMAP(pox_light_minors, POX_MINORS);
static int pox_camera, pox_mic, pox_motion, pox_light, pox_proximity;

/* Class device names of everything that reports how the phone moves. */
static const char * const pox_motion_names[] = {
	"m_acc_misc", "m_gyro_misc", "m_mag_misc", "m_la_misc", "m_grav_misc",
	"m_rv_misc", "m_grv_misc", "m_gmrv_misc", "m_fusion_misc",
	"m_step_c_misc", "m_pedo_misc", "m_pdr_misc", "m_act_misc",
	"m_shk_misc", "m_pkup_misc", "m_fdn_misc", "m_inpk_misc",
	"m_glg_misc", "m_frfl_misc",
};

void pox_sensors_register(unsigned int minor, const char *name)
{
	int i;

	if (minor >= POX_MINORS || !name)
		return;
	if (!strcmp(name, "m_als_misc"))
		set_bit(minor, pox_light_minors);
	for (i = 0; i < ARRAY_SIZE(pox_motion_names); i++)
		if (!strcmp(name, pox_motion_names[i]))
			set_bit(minor, pox_motion_minors);
}

bool pox_sensor_muted(unsigned int minor)
{
	if (minor >= POX_MINORS)
		return false;
	return (READ_ONCE(pox_motion) && test_bit(minor, pox_motion_minors)) ||
	       (READ_ONCE(pox_light) && test_bit(minor, pox_light_minors));
}

/* The hub reports 0 for near and 1 for far. */
int pox_sensor_proximity(int value)
{
	switch (READ_ONCE(pox_proximity)) {
	case POX_PROX_FAR:
		return 1;
	case POX_PROX_NEAR:
		return 0;
	default:
		return value;
	}
}

/* The process that was last refused the camera. */
static pid_t pox_camera_refused;

bool pox_camera_blocked(void)
{
	if (!READ_ONCE(pox_camera))
		return false;
	WRITE_ONCE(pox_camera_refused, task_tgid_nr(current));
	return true;
}

/* init starts the HAL again, with the camera in a clean state. */
static void pox_camera_restart_hal(void)
{
	pid_t pid = xchg(&pox_camera_refused, 0);
	struct task_struct *task;

	if (!pid)
		return;
	rcu_read_lock();
	task = find_task_by_pid_ns(pid, &init_pid_ns);
	if (task && !strcmp(task->group_leader->comm, "camerahalserver"))
		send_sig(SIGKILL, task, 1);
	rcu_read_unlock();
}

bool pox_mic_blocked(void)
{
	return READ_ONCE(pox_mic);
}

static const struct {
	const char *key;
	int *value;
	int max;
} pox_switches[] = {
	{ "camera", &pox_camera, 1 },
	{ "mic", &pox_mic, 1 },
	{ "motion", &pox_motion, 1 },
	{ "light", &pox_light, 1 },
	{ "proximity", &pox_proximity, POX_PROX_NEAR },
};

/* All pairs are checked before any is applied. */
int pox_sensors_apply(const char *buf)
{
	int next[ARRAY_SIZE(pox_switches)];
	char copy[96], *cursor = copy, *word, *eq;
	int i, v;

	if (strlcpy(copy, buf, sizeof(copy)) >= sizeof(copy))
		return -EINVAL;
	for (i = 0; i < ARRAY_SIZE(pox_switches); i++)
		next[i] = -1;

	while ((word = strsep(&cursor, " \t\n"))) {
		if (!*word)
			continue;
		eq = strchr(word, '=');
		if (!eq)
			return -EINVAL;
		*eq++ = '\0';
		for (i = 0; i < ARRAY_SIZE(pox_switches); i++)
			if (!strcmp(word, pox_switches[i].key))
				break;
		if (i == ARRAY_SIZE(pox_switches) || kstrtoint(eq, 10, &v) ||
		    v < 0 || v > pox_switches[i].max)
			return -EINVAL;
		next[i] = v;
	}

	for (i = 0; i < ARRAY_SIZE(pox_switches); i++)
		if (next[i] >= 0)
			WRITE_ONCE(*pox_switches[i].value, next[i]);
	if (!READ_ONCE(pox_camera))
		pox_camera_restart_hal();
	return 0;
}

ssize_t pox_sensors_print(char *buf, size_t size)
{
	ssize_t len = 0;
	int i;

	for (i = 0; i < ARRAY_SIZE(pox_switches); i++)
		len += scnprintf(buf + len, size - len, "%s%s=%d", i ? " " : "",
				 pox_switches[i].key,
				 READ_ONCE(*pox_switches[i].value));
	return len;
}

static ssize_t pox_sensors_show(struct kobject *kobj,
				struct kobj_attribute *attr, char *buf)
{
	ssize_t len = pox_sensors_print(buf, PAGE_SIZE - 1);

	buf[len++] = '\n';
	return len;
}

static ssize_t pox_sensors_store(struct kobject *kobj,
				 struct kobj_attribute *attr,
				 const char *buf, size_t count)
{
	int ret = pox_sensors_apply(buf);

	return ret ? ret : count;
}

static struct kobj_attribute pox_sensors_attr =
	__ATTR(pox_sensors, 0644, pox_sensors_show, pox_sensors_store);

static int __init pox_sensors_init(void)
{
	return sysfs_create_file(kernel_kobj, &pox_sensors_attr.attr);
}
late_initcall(pox_sensors_init);
