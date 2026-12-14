# Pox Kernel for Redmi Note 8 Pro (`begonia`) 🇵🇸 #FreePalestine

[![GitHub Repo](https://img.shields.io/badge/GitHub-POX--project%2Fpox--begonia--kernel-181717.svg?logo=github)](https://github.com/POX-project/pox-begonia-kernel)
[![Kernel Version](https://img.shields.io/badge/Kernel-Linux%204.14.357-green.svg?logo=linux)](https://github.com/POX-project/pox-begonia-kernel)
[![Pox Release](https://img.shields.io/badge/Pox%20Release-v3.0.0-blue.svg)](https://github.com/POX-project/pox-begonia-kernel)
[![Device](https://img.shields.io/badge/Device-Redmi%20Note%208%20Pro%20(begonia)-orange.svg?logo=xiaomi)](https://github.com/POX-project/pox-begonia-kernel)
[![SoC](https://img.shields.io/badge/SoC-MediaTek%20Helio%20G90T%20(MT6785)-red.svg)](https://github.com/POX-project/pox-begonia-kernel)
[![Solidarity](https://img.shields.io/badge/Stand%20With-Free%20Palestine%20🇵🇸-red?style=flat&colorA=000000&colorB=007A3D)](https://en.wikipedia.org/wiki/State_of_Palestine)
[![Maintainer](https://img.shields.io/badge/Maintainer-TXO%20R-purple.svg)](https://github.com/txorav)
[![License](https://img.shields.io/badge/License-GPLv2-yellow.svg)](COPYING)

**Pox Kernel** is a custom Linux `4.14.357` kernel for the **Xiaomi Redmi Note 8 Pro** (`begonia` / `begonia_in`, MediaTek MT6785 / Helio G90T). It uses a single base branch (`main`) with build-time patch sets in [`patches/`](patches/README.md) for root flavors, optional Sultan debloat, media stacks, container backports, and overclocking.

> *"We aim for stability, not for anything else."* — **Stand for Justice. Free Palestine 🇵🇸**

---

> [!CAUTION]
> **Disclaimer & Legacy Advisory**
> - Releases prior to **v3.0.0** (`0.9`, `1.0.0-Beta`, `2.0.0`) are historical/deprecated and lack the current `main` base fixes and unified patch architecture.
> - Flashing custom kernels carries inherent risk (bootloops, data loss, and hardware stress, especially when enabling overclocking). You flash at your own risk.

---

Every variant shares the core features: the OMX and Codec2 media stack
(one VCU + V4L2 driver that detects the userspace ABI at run time, from
`pacman-Sy/kernel_xiaomi_mt6785`), NoMount, the 18 W charging default and the
Extreme boot profile (unrooted builds only). Settings live in `arch/arm64/configs/pox_core.config`,
which `build.sh` merges into every defconfig. `c2` is still accepted in
`VARIANT` and does nothing.

Unrooted builds let Pox Manager, and no other app, change profiles, charging,
display, touch, sound and camera settings, plus a fixed table of memory,
scheduler, network and storage settings (`/proc/perfmgr/pox_tune`), and read
live CPU and battery values. Root builds force no profile at boot; the Manager
sets everything through root.

The kernel recognises the Manager by its APK signature, not its package name.
The app registers itself by writing its UID and APK path to
`/proc/perfmgr/manager_uid`. The kernel accepts it only when all of this holds:

- the caller names itself and its own APK (it owns that package's data folder);
- the signer's certificate is one the build pinned;
- the RSA/SHA-256 signature over the signed data verifies, checked in the kernel;
- the digest of the whole APK matches the signed one;
- the signing block holds nothing but the known entries.

A node opened by one process and written by another is refused. None of this
limits root, which can rewrite the kernel's memory: these checks are against
apps and scripts that do not have it.

Give the build the SHA-256 of the signing certificate, or the APK itself:

```bash
POX_MANAGER_CERT_SHA256=<64 hex digits>[,<another>] ./build.sh all
POX_MANAGER_APK=/path/to/PoxManager.apk ./build.sh all
```

Without either, the build succeeds with a warning and no app gets unrooted
control. In CI, set the repository variable `POX_MANAGER_CERT_SHA256`. The
certificate must be the one that signs the APK you ship: an APK signed with a
throwaway key (the CI fallback when no release key is configured) is refused.
Sign with an RSA key of up to 3072 bits (the `apksigner` default scheme).

## Build channels

`POX_CHANNEL` is `release`, `beta`, `alpha` or `custom` (the default, so an
undeclared build never passes for a release). Every channel but `release` is
part of the kernel release string (`4.14.357-Pox-v3.0.0-beta`) and Pox Manager
shows it as a badge; `/proc/perfmgr/pox_build` reports version, channel and
variant. A `release` build refuses to trust the Android debug certificate,
because adb can act as any app signed with it that is debuggable. The Manager
takes the same flag as `./gradlew assembleRelease -PpoxChannel=release`.

## Hardware & Build Specifications

| Component | Verified Specification |
| :--- | :--- |
| **Device** | Xiaomi Redmi Note 8 Pro (`begonia` / `begonia_in`) |
| **SoC** | MediaTek MT6785 (Helio G90T) |
| **Base Kernel** | Linux `4.14.357` (`arm64`, `LOCALVERSION="-Pox-v3.0.0"`) |
| **Partition Scheme** | A-only (`boot`) |
| **Toolchain** | TheRagingBeast TRB Clang 18 (`voltageos/clang` @ `b0fa406b`), `CLANG_TRIPLE=aarch64-linux-gnu-`, `CROSS_COMPILE=aarch64-linux-gnu-` |
| **Packaging** | AnyKernel3 flashable `.zip` via [`build.sh`](build.sh) |

---

## Variant & Patch Architecture

`main` is the sole clean unified source branch (Core defconfig merged with cherry-picked Pox features). Root flavors, optional feature sets (including `debloat`), and media overlays are modular `.patch` files under [`patches/`](patches/README.md) applied at build time and reverted cleanly with `./build.sh unvariant`.

### Root Flavors

| `VARIANT` | Patch Applied | Root / Hooking Stack | Manager Packaging |
| :--- | :--- | :--- | :--- |
| `vanilla` | *(none)* | Vanilla Core Pox (unrooted unified base) | None |
| `apatch` | `apatch.patch` | APatch / KernelPatch (`CONFIG_KALLSYMS_ALL=y`) | Latest APatch APK bundled & auto-flashed (`BUNDLE_ROOT=1`) |
| `folkpatch` | `folkpatch.patch` | FolkPatch / KernelPatch (`CONFIG_KALLSYMS_ALL=y`) | Latest FolkPatch APK bundled & auto-flashed (`BUNDLE_ROOT=1`) |
| `ksu` | `ksu.patch` | BakaSU submodule + SuSFS v2.4.0 + reboot guard | Manager installed separately |

### Composable Feature Sets & Overlays

Codec2, MIUI/HyperOS compatibility and Droidspaces are built into every variant; their old tokens are accepted and do nothing. The two optional sets compose with any root flavor and with each other, applied in `OVERLAY_ORDER`: `debloat` → `overclock`.

| Token | Patch Applied | Purpose |
| :--- | :--- | :--- |
| `debloat` (`sultan`) | `debloat.patch` | Optional Sultan debloat + `SULTAN_NO_LOGS` log stripping, sched rotation skip, and `debloat.config` fragment |
| `overclock` (`oc`) | `overclock.patch` | GPU overclock to 821, 835 or 850 MHz (stock 806) using the factory voltage table, and a switch that turns thermal throttling off. Both are off at boot; switch them on in Pox Manager (works without root). The CPU stays at stock clocks. Release builds include it. |

---

## Kernel Features and Debloat Scope (source/config review)

This section describes the source and configuration, not a claim that every feature has passed device testing.

- **On-demand Sultan debloat (`VARIANT=...,debloat` / `sultan`)**: `CONFIG_SULTAN_DEBLOAT=y` and `CONFIG_SULTAN_NO_LOGS=y` live in `patches/debloat.patch` alongside `arch/arm64/configs/debloat.config`. When enabled, the log macros compile out `pr_notice()`, `pr_info()`, `pr_debug()` and matching `dev_notice()`, `dev_info()`, `dev_dbg()` calls; the runtime filter defaults to suppressing NOTICE/INFO/DEBUG (levels 5–7), while retaining EMERG through WARNING (0–4). Warnings/errors remain in the printk ring buffer and `CONSOLE_LOGLEVEL_DEFAULT=1` / `MESSAGE_LOGLEVEL_DEFAULT=4` apply. Without `debloat`, the base keeps standard kernel logging (`CONSOLE_LOGLEVEL_DEFAULT=4`) and diagnostics enabled.
- **Diagnostics trimmed by `debloat.config`**: scheduler debug/statistics, fault injection, debugfs and selected debug/tracing buffers, NVT touchscreen debugfs, and selected MediaTek diagnostic loggers are disabled when `debloat` is applied. Task accounting, tracepoints/event tracing, `/proc/config.gz`, MTK RAM console, and DFD dump support remain enabled.
- **Charging safety**: `MTK_CHARGER_UNLIMITED` is disabled across all unified defconfigs. Both single- and dual-charger selection paths apply a final 500000 µA input and charge-current cap for USB host types, and an unrecognized Type-C Rp value falls back to 500000 µA. Thermal current requests remain authoritative.
- **Overclock**: not part of a plain `./build.sh`; release builds add it. Switched off, clocks stay at stock. Switched on, it lifts the skin-temperature cap and is not guaranteed to be stable on every phone.
- **Filesystems & Storage**: unified Core+Pox `begonia_user_defconfig` enables EROFS (ZIP compression + xattr/ACL), F2FS (LZ4/LZO/ZSTD compression), SquashFS (LZ4/LZO/XZ/ZLIB/ZSTD), CIFS (SMB3.1.1), NTFS, exFAT, VFAT, ISO9660, FUSE, and OverlayFS, while dropping unused legacy/desktop filesystems and vintage partition tables.
- **Performance & interfaces**: the existing `/proc/perfmgr/` controls, `xswapd` memcg reclaim, and ZRAM features are retained.
- **Stability fixes**: writable `sysctl_sched_migration_cost`, `SECTION_MISMATCH_WARN_ONLY` for Clang 18, and the `ksu.patch` reboot guard remain present.

---

## Installation

1. Ensure your Redmi Note 8 Pro (`begonia` / `begonia_in`) has an unlocked bootloader and a custom recovery (TWRP, OrangeFox, or PBRP).
2. Download the AnyKernel3 `.zip` for your desired variant from GitHub Releases or Actions artifacts.
3. Flash via recovery or `adb sideload`:

```bash
adb reboot recovery
adb shell twrp sideload
adb sideload Pox-3.0.0-<Edition>-<commit>-begonia.zip
adb reboot
```

### On-Device Verification

```bash
uname -a
# Expected: Linux localhost 4.14.357-Pox-v3.0.0 ...

cat /proc/perfmgr/gaming_mode
cat /proc/perfmgr/profile
```

---

## Building from Source

`build.sh` bootstraps its toolchain and AnyKernel3 dependencies into `./kerdevdep` and outputs build artifacts and `build/build-info.env` into `./build`.

```bash
git clone https://github.com/POX-project/pox-begonia-kernel.git
cd pox-begonia-kernel
git checkout main

./build.sh patches                        # list available patch sets
VARIANT=vanilla ./build.sh all            # Vanilla Core Pox with built-in 18 W charging target
VARIANT=vanilla,debloat ./build.sh all    # unrooted + optional Sultan debloat
VARIANT=apatch ./build.sh all             # APatch + bundled APK
VARIANT=folkpatch ./build.sh all          # FolkPatch
VARIANT=ksu,debloat,overclock ./build.sh all
./build.sh unvariant                      # restore clean main tree
```

Other `build.sh` actions: `kernel`, `zip`, `install`, `build-install`, `menuconfig`, `apply`, `clean`, `distclean`.

### GitHub Actions CI

[`.github/workflows/build.yml`](.github/workflows/build.yml) supports manual `workflow_dispatch` builds across any single combination or `root: all` (all 4 roots, optionally combined with `debloat` and `overclock`), uploads Actions artifacts, mirrors to Gofile, sends a single-message Telegram notification (when `TELEGRAM_BOT_TOKEN` / `TELEGRAM_CHAT_ID` secrets are set), and can publish to a GitHub Release (`release: true`).

A release ships two zips: `Pox-begonia-vanilla.zip` and `Pox-begonia-root.zip`. The root zip holds the APatch, FolkPatch and BakaSU installers, made with `tools/make-root-zip.sh`. Pox Manager tells it which to install; flashed by hand it goes by its file name (for example `Pox-begonia-root-apatch.zip`), then the last choice, then the running root, then BakaSU. It is published only by a `root: all` run.

---

## Documentation & Governance

- [`patches/README.md`](patches/README.md) — Detailed patch-set contents, composition order, and patch regeneration workflow.
- [`AGENTS.md`](AGENTS.md) — Repository rules, patch maintenance procedures, and verification gates.
- [`CHANGELOG.md`](CHANGELOG.md) — Release history.

---

## Credits & Acknowledgments

- **Maintainer**: **TXO R (Pox Project)** ([@txorav](https://github.com/txorav))
- **Linux Kernel & MediaTek**: Upstream Linux LTS and MT6785 BSP contributors
- **AnyKernel3**: osm0sis
- **Debloat & Root Ecosystems**: Sultan Alsawaf (`kerneltoast`), APatch, FolkPatch (`LyraVoid/FolkPatch`), BakaSU (`Baka-SU/BakaSU`), SuSFS, NoMount, Saikrishna1504 (MT6785 VCU/V4L2 Codec2), pacman-Sy (runtime Codec2/OMX compatibility)

---

## Solidarity & Free Palestine 🇵🇸

> **"Injustice anywhere is a threat to justice everywhere."**
> We stand in solidarity with the Palestinian people in their struggle for self-determination, freedom, and human rights.

---

## License

Distributed under the **GNU General Public License version 2 (GPL-2.0)**. See [`COPYING`](COPYING).
