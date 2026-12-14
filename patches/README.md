# Patch Sets (`patches/`)

`main` is the clean unified single source branch (Core defconfig merged with Pox feature cherry-picks, standard kernel logging and diagnostics intact). Root flavors, optional feature sets (including `debloat`), and media overlays are patch sets applied **at build time**
— no per-variant branches, no merge conflicts when upstream updates land.

Every variant shares the core features: the OMX and Codec2 media stack
(one VCU + V4L2 driver that detects the userspace ABI at run time, from
`pacman-Sy/kernel_xiaomi_mt6785`), NoMount, the 18 W charging default and the
Extreme boot profile. Settings live in `arch/arm64/configs/pox_core.config`,
which `build.sh` merges into every defconfig. `c2` is still accepted in
`VARIANT` and does nothing.

MIUI/HyperOS compatibility (WLAN module hardening and `miui.config`) and
Droidspaces (4.14 syscall, netlink and cgroup backports plus
`droidspaces.config`) are part of the base too. `miui`, `hyperos`,
`droidspaces` and `ds` are still accepted and do nothing.

## Roots

| Variant | Kernel side | Manager / flashing |
| --- | --- | --- |
| `vanilla` | none (`main` base) | none |
| `apatch` | `apatch.patch` (`root/apatch.env`) | latest APatch APK bundled, auto-flashed during kernel flash |
| `folkpatch` | `folkpatch.patch` (self-contained: `root/folkpatch.env`) | latest FolkPatch APK bundled, auto-flashed during kernel flash |
| `ksu` | `ksu.patch` (BakaSU submodule + SuSFS v2.4.0 + BakaSU/KOWSU manager support) | manager installed separately (BakaSU / KOWSU / Official) |

Each root patch adds a packaging profile at `root/<flavor>.env` (repo, zip/APK
names, manager package). `build.sh` sources it generically, so the flavor
definition lives in the patch, not in the build script. The resulting zip,
after writing the kernel, extracts the bundled manager package and runs its
installer against the new boot image (KernelPatch `InstallAP.sh`), then stages
the manager APK for first-boot install. Set `BUNDLE_ROOT=0` to disable, or
`APATCH_ZIP=/path/app.apk` / `FOLKPATCH_ZIP=/path/app.apk` to bundle a pinned
local build instead of latest.

The manager APK is downloaded from the root project's public **latest release**
page (`FolkPatch` / `APatch`), so no GitHub token or Actions secret is needed.
If the release page cannot be resolved, `build.sh` falls back to the public
REST API, and CI emits a warning annotation instead of shipping a zip without
the manager package.

## Overlays

| Overlay | Patch | Adds |
| --- | --- | --- |
| `debloat` | `debloat.patch` | Optional Sultan debloat + `SULTAN_NO_LOGS` log stripping, sched rotation skip, and `debloat.config` fragment |
| `overclock` | `overclock.patch` | Experimental CPU and GPU overclock, off until switched on. |

`debloat` and `overclock` are modular sets, not roots: they compose with every
root and with each other (`VARIANT=folkpatch,debloat`), and are applied in
canonical `OVERLAY_ORDER` (`debloat -> overclock`). `debloat.patch` ships
`arch/arm64/configs/debloat.config`, which `build.sh` merges into whichever
defconfig the root selected.

### Optional Sultan debloat policy (`debloat` / `sultan`)

When `debloat` (or `sultan`) is included in `VARIANT`, `patches/debloat.patch` and `arch/arm64/configs/debloat.config` suppress NOTICE/INFO/DEBUG log noise by default and disable selected optional debug, fault-injection, tracer-buffer, and vendor logger options. Warnings/errors remain in the kernel log buffer; the default console level is emergency-only. Task accounting, tracepoints/event tracing, `/proc/config.gz`, MTK RAM console, AEE panic retention, and DFD dumps are deliberately kept. Without `debloat`, the `main` base keeps standard diagnostics and logging enabled.

### `overclock` in detail

An experimental maximum overclock, off at every boot. The top steps are beyond
anything MediaTek rates this chip for and stability varies from phone to phone:
a step that is too high freezes or reboots the device.

| Part | Stock | Overclock steps | Highest voltage |
| --- | --- | --- | --- |
| Little cores (A55) | 2.00 GHz | 2.10, 2.20, 2.25, 2.30 GHz | 1.194 V, the regulator ceiling |
| Big cores (A76) | 2.05 GHz | 2.15, 2.20, 2.30, 2.40, 2.50 GHz | 1.194 V, the regulator ceiling |
| GPU (Mali-G76) | 806 MHz | 820 MHz to 1.1 GHz | 0.95 V |

With the switch off, clocks stay at stock. The added steps make room in the
16-entry CPU tables by dropping some low and middle steps; the thermal daemon's
caps and the 0.8 V step used by boot calibration are kept. Switching it on also
lifts the skin-temperature clock cap. Junction-temperature, power and charger
protections stay in place.

In Pox Manager, open **Tune → Overclock**. The root-owned
`/sys/kernel/pox_overclock` node and the `overclock=` key of
`/proc/perfmgr/pox_config` take `little big gpu` in kHz, `0` meaning stock.

## Selecting a variant

Local:

```bash
./build.sh patches                     # list patch sets
VARIANT=vanilla ./build.sh all
VARIANT=apatch ./build.sh all
VARIANT=folkpatch,debloat ./build.sh all
VARIANT=folkpatch,overclock ./build.sh all   # max performance
./build.sh unvariant                  # restore the clean main tree
```

`build.sh` refuses to build if a patch set from an earlier run is still
applied but was not requested (for example `ksu` followed by `vanilla`), and
`unvariant` reverses the applied sets (overlays first) so the tree can be
reused safely.

GitHub Actions: **Build & Release → Run workflow**, pick a root and, if wanted,
debloat or overclock. `VARIANT` also falls back to the branch/tag name, so `onyx-ksu-next`
still builds the KSU edition. Successful builds are mirrored to Gofile and
posted to Telegram as one message (zip + Gofile link + commit + changelog +
Actions run URL) when the `TELEGRAM_BOT_TOKEN` / `TELEGRAM_CHAT_ID` secrets are
configured.

## Patch sets

| Patch | Files | Notes |
| --- | --- | --- |
| `apatch.patch` | `drivers/kernelsu` symlink, `root/apatch.env` | used by `apatch` |
| `folkpatch.patch` | `drivers/kernelsu` symlink, `root/folkpatch.env` | standalone patch used by `folkpatch` |
| `ksu.patch` | `.gitmodules` + `KernelSU` gitlink (BakaSU), `bakasu_defconfig`, `fs/susfs.c` (v2.4.0) | root drivers, applied before overlays |
| `debloat.patch` | `SULTAN_DEBLOAT` / `SULTAN_NO_LOGS`, `debloat.config`, MTK telemetry/log trimming, sched rotation gate | optional feature set (`debloat` / `sultan`), composes with roots and overlays |
| `overclock.patch` | CPU OPP, energy-model and EEM input tables, `CONFIG_POX_OVERCLOCK` | performance set, composes with roots and overlays |

## Updating a patch

1. Collect the change on a branch or local tree based on `main`.
2. Regenerate the patch against the *current* `main` tree, limited to kernel
   sources and configs — never include `build.sh`, workflows, docs or
   `.gitignore` noise:

   ```bash
   git diff --no-color main..my-variant -- \
     arch/arm64/configs drivers fs include kernel lib mm net security scripts \
     .gitmodules KernelSU ksu-patches > patches/<name>.patch
   ```

   For a root that adds a submodule, keep the `KernelSU` gitlink and
   `.gitmodules` hunks; `build.sh` runs `git submodule update --init` after
   applying the patch. Fixes that must live inside the KernelSU submodule go
   to `ksu-patches/ksu/*.patch` (applied by `build.sh` with
   `--directory=KernelSU`), never into `KernelSU/` directly.

3. Verify it applies to a clean tree:

   ```bash
   git apply --check patches/<name>.patch
   VARIANT=<name> ./build.sh patches
   ```

4. Commit. The next workflow run with that variant picks it up.

## Rules

- A patch must apply cleanly to `main` with `git apply` (no fuzz). If it stops
  applying after an upstream sync, rebase the source change and regenerate.
- Keep patches scoped to their variant. Shared fixes belong on `main`.
- Defconfigs added by a patch must match the resolver
  (`begonia_apatch_defconfig`, `bakasu_defconfig`).
- Root patches are applied before overlays; keep them independently applicable.
