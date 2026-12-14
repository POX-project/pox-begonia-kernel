/* SPDX-License-Identifier: GPL-2.0 */
#ifndef _POX_MANAGER_H
#define _POX_MANAGER_H

#include <linux/types.h>

struct proc_dir_entry;

/* True when the APK at @path is signed by a certificate this kernel trusts. */
bool pox_apk_is_manager(const char *path);
bool pox_apk_is_callers(const char *apk);
/* The verified Manager app, or an administrator. */
bool pox_caller_may_tune(void);
/* The same, of whoever opened the node: an fd handed on grants nothing. */
bool pox_opener_may_tune(const struct file *file);
void pox_tune_create(struct proc_dir_entry *parent);
/* True while pox_tune itself is reading or writing a listed node. */
bool pox_is_tune_cred(const struct cred *cred);

#endif
