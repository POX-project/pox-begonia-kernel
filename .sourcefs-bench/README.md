# SourceFS

SourceFS is an experimental Linux tool that mounts Git workspaces without
materializing every file up front and can replay verified build outputs.
The mount and cache are independent: `sourcefs run` works in an ordinary
checkout, without FUSE.

This is an independent project, not affiliated with Source.dev or its SourceFS product. See the
[measured results](docs/PARITY-RESULTS.md) for the workloads, environments,
and limits of the current evidence.

## Quick start

Use **x86-64 Linux**, Rust/Cargo (tested with Rust 1.85.1), Git, a C compiler,
and Python 3 for the doctor and benchmark. The build compiles a Ninja shim.
Mounts need FUSE 3, access to `/dev/fuse`, and `fusermount3`; replay needs
Linux process tracing, which some containers restrict. Install Ninja for the
Ninja wrapper; the integration suite also uses GCC and Make.

```sh
cargo build --locked --release
export PATH="$PWD/target/release:$PATH"
sourcefs --help
python3 tools/sourcefs-doctor.py target/release/sourcefs
```

The doctor reports FUSE availability and whether a traced copy replayed or
ran uncached. It does not mount a filesystem. Missing tracing can prevent
replay even when the command produces the correct bytes.

## Mount a Git checkout

Put the binary on your PATH (or use the full path to `target/release/sourcefs`).
Use a dedicated, empty mount directory and a separate store.

```sh
sourcefs mount /path/to/repo /path/to/workspace --rev HEAD --store /path/to/store
sourcefs status /path/to/workspace
git -C /path/to/workspace status
sourcefs umount /path/to/workspace
```

The mount exposes the selected **committed** tree, not uncommitted files in the
source checkout. Files are fetched as needed. Edits live in the mount store;
reuse the same mountpoint and store to resume. Preserve the source repository
and store if you need this workspace again. Keep a separate backup of work you
care about. Use `--foreground` to diagnose mount errors.

Older binaries cannot replay the new atomic journal frames. Before downgrading,
unmount normally to checkpoint outstanding writes and back up the store. Do not
open a store with an older binary immediately after a crash.

## Replay a build step

Try a disposable workspace. The second run should report a replay and
restore the removed output on a host that supports strict tracing. If it
runs uncached, the byte comparison checks correctness, not replay.

```sh
(
  set -eu
  demo=$(mktemp -d)
  cd "$demo"
  touch .sourcefs-root
  export SOURCEFS_CACHE="$demo/cache"
  printf 'int answer(void) { return 42; }\n' > hello.c
  sourcefs run -v -- cc -c hello.c -o hello.o </dev/null
  cp hello.o expected.o
  rm hello.o
  sourcefs run -v -- cc -c hello.c -o hello.o </dev/null
  cmp expected.o hello.o
  printf 'Demo files: %s\n' "$demo"
)
```

Use `-v` to see why a command was recorded, replayed, or run uncached.
Redirect stdin from `/dev/null` only when the command does not read input;
piped stdin bypasses the cache.

Use `sourcefs ninja -C out` to wrap your Ninja build. Start with standard
tracing and compare cached output against a clean build. `SOURCEFS_FAST=1`
opts into a less strict dependency-file path for supported C compiles; skip
it while investigating cache correctness.

- `SOURCEFS_CACHE`: local cache root (default `~/.cache/sourcefs`).
- `SOURCEFS_ROOT`: explicit project root (default: find the nearest Git root).
- `SOURCEFS_COMPACT_MISSING=1`: optional with fast mode. Guard groups of
  absent include candidates by their nearest-to-root confirmed missing
  directory or path. A newly present prefix triggers a miss, even if the
  expected header is still absent. Symlinks and other errors keep ordinary
  per-path checks. Uses a separate action-key space; seed it before timing
  warm replay. This does not fix fast mode's unobserved include lookups.
  Compact actions are not folded into whole-build Ninja records.
- `SOURCEFS_REMOTE`: optional shared cache directory or HTTP(S) endpoint.
  The HTTP(S) endpoint must implement SourceFS’s object paths and support the
  relevant GET and PUT operations; a generic cache service is not necessarily
  compatible. Only use a trusted cache: it can supply build outputs. Set
  `SOURCEFS_REMOTE_MODE=ro` to prevent uploads.
- `sourcefs clear`: clear the local build replay cache. Use a disposable
  `SOURCEFS_CACHE` for experiments and test runs.

## Index multiple Git projects

From a synced workspace, prepare a file with one
`relative-project-path<TAB>Git-URL<TAB>revision` per line. Use normalized
workspace-relative paths (or `.` for the workspace root). Index generation
resolves revisions to full commit IDs. Mount the resulting index instead of
a repository: basic workspaces use SFSIDX v1; projections use v2.

```sh
sourcefs index /path/to/synced-workspace projects.tsv workspace.sfsidx
sourcefs mount workspace.sfsidx /path/to/lazy-workspace
sourcefs attach /path/to/lazy-workspace relative-project-path
sourcefs umount /path/to/lazy-workspace
```

The client fetches blobs as they are read. `attach` adds Git metadata for
the named project and refuses to overwrite an existing checkout. Use the
default store for the example above. The client's Git must have access to
the listed URLs.
For Android Repo workspaces, export a flattened pinned manifest after a normal
sync. The converter runs offline and does not perform the initial sync:

```sh
repo manifest -r -o pinned.xml
python3 /path/to/sourcefs/tools/repo-projects.py pinned.xml https://example.org/path/to/manifest projects.tsv
sourcefs index /path/to/synced-workspace projects.tsv workspace.sfsidx
```

The manifest URL supplies the base for relative Git fetch URLs. Simple
`copyfile` and `linkfile` exports are projected from tracked Git metadata;
copy exports are read-only and preserve execute bits. Globbed exports and
unresolved or unsupported layout directives are rejected rather than ignored.
Clients need access to the indexed Git objects. This is not a replacement for
all of Repo's manifest or sync behavior. Projections are also rejected when
there is a project at the workspace root.

Use only indexes you generated or obtained from a trusted source. SourceFS
runs commands with your privileges; it is **not a security sandbox**.

## Test and benchmark

```sh
cargo test --locked
bash tests/e2e.sh --no-fuse
# On a host with FUSE and tracing enabled:
bash tests/e2e.sh --full
```

`--no-fuse` exercises replay, Ninja, and shared-cache behavior without mounts;
it still requires process tracing. `--full` also exercises mount persistence
and crash recovery. See [test prerequisites](tests/README.md).

`python3 bench/ninja_parity.py target/release/sourcefs` compares a generated
Ninja build with plain Ninja using output hashes and observed replay. The
[results](docs/PARITY-RESULTS.md) separate native-host fallback from actual
replay in an emulated Linux guest. Neither establishes AOSP build speed or
parity with the original product; see the [acceptance criteria](docs/PARITY.md).

## Contributing and release status

See [contribution guidelines](CONTRIBUTING.md), [security reporting](SECURITY.md),
and the [dependency license inventory](THIRD_PARTY.md).
This is a private release candidate, not a published open-source release.
See the [release checklist](docs/RELEASE.md) for the remaining gates.
