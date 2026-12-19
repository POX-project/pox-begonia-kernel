mod cache;
mod fast;
mod fs;
mod git;
mod lazy;
mod mount;
mod remote;
mod tracer;

use std::ffi::OsString;
use std::io;
use std::process::ExitCode;

const SHIM: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/ninja_shim.so"));

const USAGE: &str = "usage:
  sourcefs mount <git-repo> <dir> [--rev REV] [--store DIR] [--foreground]
  sourcefs umount <dir>
  sourcefs status <dir>            how much of a mount has been fetched
  sourcefs index <workspace> <projects.tsv> <index>
  sourcefs attach <mount> <project-path>
  sourcefs run [-v] -- <cmd>...    run a build step, or replay it from the cache
  sourcefs ninja [args]...         run ninja, caching each step and each whole clean build
  sourcefs stats                   replay counts
  sourcefs clear                   empty the build cache

environment: SOURCEFS_CACHE (default ~/.cache/sourcefs)
             SOURCEFS_ROOT  (project root, default: nearest directory with .git)
             SOURCEFS_FAST=1  record C compiles from their dependency file instead of
                              tracing them: faster first build, slightly less strict
             SOURCEFS_COMPACT_MISSING=1  coalesce verified ENOENT guards in fast mode";

fn dispatch(args: Vec<OsString>) -> io::Result<i32> {
    let rest = args.get(1..).unwrap_or_default();
    match args.first().and_then(|a| a.to_str()) {
        Some("-h" | "--help" | "help") if rest.is_empty() => {
            println!("{USAGE}");
            Ok(0)
        }
        Some("mount") => mount::mount(rest),
        Some("umount") if rest.len() == 1 => mount::umount(&rest[0]),
        Some("status") if rest.len() == 1 => mount::status(&rest[0]),
        Some("run") => {
            let verbose = rest.first().is_some_and(|a| a == "-v");
            let mut cmd = &rest[verbose as usize..];
            if cmd.first().is_some_and(|a| a == "--") {
                cmd = &cmd[1..];
            }
            if cmd.is_empty() {
                return Err(git::err(USAGE));
            }
            cache::run(cmd, verbose)
        }
        Some("ninja") => cache::ninja(rest, &cache::shim_path(SHIM)?),
        Some("attach") => lazy::attach(rest),
        Some("index") => lazy::generate(rest),
        Some("stats") if rest.is_empty() => cache::stats().map(|_| 0),
        Some("clear") if rest.is_empty() => cache::clear().map(|_| 0),
        _ => Err(git::err(USAGE)),
    }
}

fn main() -> ExitCode {
    match dispatch(std::env::args_os().skip(1).collect()) {
        Ok(c) => ExitCode::from(c as u8),
        Err(e) => {
            eprintln!("sourcefs: {e}");
            ExitCode::from(2)
        }
    }
}
