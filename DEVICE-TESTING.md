# Testing kernels on a begonia with no working screen touch or buttons

Read this before you reboot or flash the test phone.

## The constraint

The test phone's touchscreen and physical buttons are broken, and the owner
cannot be asked for input. Everything has to go through `adb` and `fastboot`
over USB. A state that needs a finger or a key press is permanent.

So: **do not do anything until you know how the phone gets back without one.**

## Rules

1. Test with `fastboot boot` (RAM boot). It writes nothing, and any reset
   returns to the flashed kernel.
2. Do not flash `boot` without a proven way out of a boot loop. There is none
   for a kernel that hangs or loops before userspace.
3. Never flash `recovery`, `vbmeta`, `lk` or partition tables. Recovery is the
   fallback.
4. Keep USB connected. `adb` authorisation must already be in place; the
   prompt cannot be accepted on the phone.
5. Run `adb shell sync` before a reboot you triggered from a test kernel.
6. A test kernel (with the dead-man patch) must never be flashed or released. Flashed, its built-in ramdisk slot is empty, there is no init, and the phone goes dark (this happened once). The installer now aborts on any kernel carrying the test marker, but do not rely on it: never put a deadman or leakcheck zip on the phone.

## Ways back that have worked

| Phone is in | Way out |
|---|---|
| Android | `adb reboot bootloader` or `adb reboot` |
| Fastboot | `fastboot reboot`, or `fastboot boot <img>` |
| PitchBlack recovery | It runs `adb` as root; `adb reboot` returns to Android |
| Test kernel hung after early init | Dead-man timer resets it (600 s default) |
| Test kernel asked to reboot | The reboot becomes a panic, then the flashed kernel boots |

Not covered: a hang before `core_initcall` runs, when the dead-man is not armed
yet. It has not happened, and nothing here proves the hardware watchdog catches
it.

Backups of `boot`, `recovery`, `dtbo`, `vbmeta` and `misc`, with checksums, are
expected in `build/device-backup/` (not committed). Verify them before any work,
and remake them if they are missing.

## Boot loop or unresponsive phone

Two tools get the phone to fastboot without buttons.

**On the PC**, `tools/devtest/rescue.sh [seconds] [phone-ip]` sends
`adb reboot bootloader` the moment the phone answers, even if it only stays up
for a few seconds. If `adb` stays `offline`, replug the USB cable.

**On the phone**, the root module in `tools/devtest/bootguard/` reboots to the
bootloader by itself when:

- three boots in a row never become healthy, or
- a boot has no `sys.boot_completed` after 240 s, or `system_server` keeps
  restarting.

Healthy means boot completed and `system_server` survived 60 s. Settings and the
log are in `/data/adb/pox_bootguard/` (`max`, `timeout`, `log`). To test it,
`touch /data/adb/pox_bootguard/drill` and reboot. Install it with:

```bash
adb push tools/devtest/bootguard /data/local/tmp/bootguard
adb shell 'su -c "cp -r /data/local/tmp/bootguard /data/adb/modules/pox_bootguard"'
```

It does **not** cover a kernel that panics or hangs before `post-fs-data`, a
phone without root, or a booted phone whose `adbd` stops answering. Rule 2 still
applies.

## RAM boot: why a plain image fails

The bootloader's `fastboot boot` differs from a normal boot:

- the ramdisk in the image is loaded at a bogus address, so it is unusable;
- the device-tree `bootargs` are dropped;
- `androidboot.vbmeta.device` and `androidboot.verifiedbootstate` are missing.
  Without them `init` asks for `reboot recovery` about 2 s into boot.

The fix is a test-only build with the ramdisk linked into the kernel, plus those
arguments put back into the image header.

## Procedure

Tools are in `tools/devtest/`. Work in a copy of the tree on a Linux filesystem;
the test patch and config must not reach the real tree.

```bash
# 1. ramdisk from the known-good boot image
python3 -I tools/devtest/mkimg.py ramdisk build/device-backup/boot.img /path/ramdisk.cpio

# 2. in the copy: add the dead-man, reboot trap and forced built-in ramdisk
git apply tools/devtest/testonly.patch
echo 'CONFIG_INITRAMFS_SOURCE="/path/ramdisk.cpio"' >> arch/arm64/configs/pox_core.config
VARIANT=folkpatch BUILD_DIR=/path/build OUT_DIR=/path/out bash build.sh all

# 3. put the new kernel into the boot image and restore the arguments
export VBMETA_PARTUUID=...   # from: adb shell su -c 'cat /proc/cmdline'  (read on the flashed kernel)
python3 -I tools/devtest/mkimg.py swap build/device-backup/boot.img /path/out/arch/arm64/boot/Image.gz-dtb nokp.img
#    KernelPatch variants only: patch on the phone (see below), giving kp.img
python3 -I tools/devtest/mkimg.py trim kp.img test-boot.img   # use nokp.img for non-KernelPatch builds

# 4. RAM boot and wait for Android (handles fastboot and recovery fallbacks)
bash tools/devtest/ramboot.sh test-boot.img

# 5. extend or disarm the dead-man while testing
adb shell "su -c 'echo 3600 > /sys/module/pox_deadman/parameters/timeout'"   # 0 disarms
```

`ramboot.sh` should end with `TEST-KERNEL`. `FLASHED-KERNEL` means the test
kernel failed and the phone fell back.

### KernelPatch (FolkPatch / APatch) patching

`tools/devtest/kpatch.sh` runs on the phone in `/data/local/tmp/poxkp/`, which
needs `kptools` and `kpimg` from the root manager's APK. It takes the superkey
from an already patched image, `/data/local/tmp/pox-boot-good.img`, and does not
print it. Keep it that way.

```bash
adb push nokp.img /data/local/tmp/poxkp/in.img
adb push tools/devtest/kpatch.sh /data/local/tmp/poxkp/
adb shell "su -c 'sh /data/local/tmp/poxkp/kpatch.sh'"
adb pull /data/local/tmp/poxkp/out.img kp.img
```

## Reading crash logs

`/sys/fs/pstore/console-ramoops` can be **stale**: the bootloader restores old
ramoops contents from the `expdb` partition. Before trusting a log, find
something in it unique to your boot, such as the build number and date from
`uname -v`.

## Driving Android without touch

```bash
adb shell input keyevent KEYCODE_WAKEUP
adb shell input swipe 500 1600 500 500 300     # also: input tap X Y, input text ...
adb exec-out screencap -p > screen.png
adb shell uiautomator dump /sdcard/ui.xml      # element bounds for tapping
```

## Codec check after any media driver change

A booting phone says nothing about video. Check both directions, and run the
same files on the flashed kernel before calling a failure a regression.

```bash
adb shell "screenrecord --time-limit 4 /data/local/tmp/enc.mp4; echo rc=\$?"   # hardware encoder
adb shell "su -c 'dmesg | grep -cE \"vpud killed|MTK_VCODEC.*ERROR\"'"
```

The `enum ipi_id` numbering in `mtk_vcu.h` is an interface with the ROM's
`vpud`. Removing or inserting an entry breaks video on the phone while the
kernel still builds and boots.

Known on both the old and new kernels (2026-12-13): the VP9 test clip fails in
`vpud` ("Invalid frame marker"), and HEVC decode logs two `need first seq
header` lines while succeeding.

## Traps found the hard way

- **Booting a vanilla (unrooted) kernel on this phone shows the USB debugging prompt.** A root module, `adb_unrestricted`, hides it on rooted boots only. Until the PC's key is stored ("always allow"), a vanilla boot shows `unauthorized`, which looks like a hung boot. Touch is broken: check this before switching to vanilla.
- **Never pull a boot image with `adb exec-out "su -c 'cat …'"`.** The copy comes out corrupted at the same size. `chmod 644` it, use `adb pull`, and compare `sha256sum` on both sides.
- **Test vanilla behaviour on a real vanilla kernel.** A test kernel that carries a root patch can relax SELinux and hide failures.
