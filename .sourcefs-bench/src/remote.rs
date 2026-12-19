//! Shared build cache: a second place to look for, and keep, cache entries.
//!
//! `SOURCEFS_REMOTE` names it:
//!   * a directory (a network disk, a mounted drive): `/mnt/cache` or `dir:/mnt/cache`
//!   * a web server that accepts GET and PUT: `https://host/prefix`
//!     (extra request header from `SOURCEFS_REMOTE_HEADER`, e.g. `Authorization: Bearer ...`)
//!   * any command pair: `SOURCEFS_REMOTE_GET` / `SOURCEFS_REMOTE_PUT` run through `sh -c`
//!     with `SFS_REL` (the object name) and `SFS_FILE` (a local file) in the environment;
//!     `SOURCEFS_REMOTE_HAS` is optional and exits 0 when the object exists.
//! `SOURCEFS_REMOTE_MODE=ro` only reads. Everything here is best effort: when the
//! remote is slow or down, the build runs as if there were none.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

fn temporary(dest: &Path) -> io::Result<PathBuf> {
    loop {
        let index = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let path = dest.with_file_name(format!(".sourcefs-{}-{index}.part", std::process::id()));
        match fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(_) => return Ok(path),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

enum Kind {
    Dir(PathBuf),
    Http { base: String, header: Option<String> },
    Cmd { get: String, put: String, has: Option<String> },
}

pub struct Remote {
    kind: Kind,
    pub writable: bool,
}

fn run(cmd: &mut Command) -> bool {
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

impl Remote {
    pub fn from_env() -> Option<Remote> {
        let writable = std::env::var("SOURCEFS_REMOTE_MODE").map_or(true, |m| m != "ro");
        if let (Ok(get), Ok(put)) = (std::env::var("SOURCEFS_REMOTE_GET"), std::env::var("SOURCEFS_REMOTE_PUT")) {
            return Some(Remote { kind: Kind::Cmd { get, put, has: std::env::var("SOURCEFS_REMOTE_HAS").ok() }, writable });
        }
        let spec = std::env::var("SOURCEFS_REMOTE").ok().filter(|s| !s.is_empty())?;
        let kind = if spec.starts_with("http://") || spec.starts_with("https://") {
            Kind::Http { base: spec.trim_end_matches('/').to_string(), header: std::env::var("SOURCEFS_REMOTE_HEADER").ok() }
        } else {
            Kind::Dir(PathBuf::from(spec.strip_prefix("dir:").unwrap_or(&spec)))
        };
        Some(Remote { kind, writable })
    }

    fn curl(&self, base: &str, header: &Option<String>) -> Command {
        let mut c = Command::new("curl");
        c.args(["-fsS", "--retry", "2", "--connect-timeout", "10", "--max-time", "600"]);
        if let Some(h) = header {
            c.arg("-H").arg(h);
        }
        let _ = base;
        c
    }

    /// Copies object `rel` to `dest` (atomically). False when absent or on any error.
    pub fn get(&self, rel: &str, dest: &Path) -> bool {
        self.get_checked(rel, dest, |_| true)
    }

    /// Publish only after checking the downloaded temporary object.
    pub fn get_checked(&self, rel: &str, dest: &Path, check: impl FnOnce(&Path) -> bool) -> bool {
        if let Some(d) = dest.parent().filter(|p| !p.as_os_str().is_empty()) {
            if fs::create_dir_all(d).is_err() {
                return false;
            }
        }
        let Ok(tmp) = temporary(dest) else { return false };
        let ok = match &self.kind {
            Kind::Dir(d) => fs::copy(d.join(rel), &tmp).is_ok(),
            Kind::Http { base, header } => run(self.curl(base, header).arg("-o").arg(&tmp).arg(format!("{base}/{rel}"))),
            Kind::Cmd { get, .. } => run(Command::new("sh").arg("-c").arg(get).env("SFS_REL", rel).env("SFS_FILE", &tmp)),
        };
        if ok && check(&tmp) && fs::rename(&tmp, dest).is_ok() {
            return true;
        }
        let _ = fs::remove_file(&tmp);
        false
    }

    pub fn has(&self, rel: &str) -> bool {
        match &self.kind {
            Kind::Dir(d) => d.join(rel).exists(),
            Kind::Http { base, header } => run(self.curl(base, header).arg("-I").arg(format!("{base}/{rel}"))),
            Kind::Cmd { has: Some(h), .. } => run(Command::new("sh").arg("-c").arg(h).env("SFS_REL", rel)),
            Kind::Cmd { .. } => false,
        }
    }

    /// Uploads local file `src` as `rel`. Dir uploads are atomic, so readers never see half a file.
    pub fn put(&self, rel: &str, src: &Path) -> bool {
        if !self.writable {
            return false;
        }
        match &self.kind {
            Kind::Dir(d) => {
                let dest = d.join(rel);
                if let Some(p) = dest.parent() {
                    if fs::create_dir_all(p).is_err() {
                        return false;
                    }
                }
                let Ok(tmp) = temporary(&dest) else { return false };
                let ok = fs::copy(src, &tmp).is_ok() && fs::rename(&tmp, &dest).is_ok();
                if !ok {
                    let _ = fs::remove_file(&tmp);
                }
                ok
            }
            Kind::Http { base, header } => run(self.curl(base, header).arg("-T").arg(src).arg(format!("{base}/{rel}"))),
            Kind::Cmd { put, .. } => run(Command::new("sh").arg("-c").arg(put).env("SFS_REL", rel).env("SFS_FILE", src)),
        }
    }

    /// Uploads `rel` unless the remote already has it.
    pub fn put_new(&self, rel: &str, src: &Path) -> bool {
        self.has(rel) || self.put(rel, src)
    }
}

pub fn blob_rel(hex: &str) -> String {
    format!("cas/{}/{}", &hex[..2], &hex[2..])
}

/// Runs `jobs` closures on up to `threads` threads and waits for all of them.
pub fn parallel<T: Send>(items: Vec<T>, threads: usize, f: impl Fn(T) + Sync) {
    let workers = threads.max(1).min(items.len());
    if workers <= 1 {
        items.into_iter().for_each(f);
        return;
    }
    let queue = std::sync::Mutex::new(items);
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| loop {
                let next = queue.lock().unwrap_or_else(|p| p.into_inner()).pop();
                match next {
                    Some(i) => f(i),
                    None => break,
                }
            });
        }
    });
}

#[allow(dead_code)]
pub fn describe(r: &Remote) -> io::Result<String> {
    Ok(match &r.kind {
        Kind::Dir(d) => format!("directory {}", d.display()),
        Kind::Http { base, .. } => format!("web {base}"),
        Kind::Cmd { .. } => "commands".to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_validation_preserves_existing_destination() -> io::Result<()> {
        let dir = std::env::temp_dir().join(format!("sourcefs-remote-test-{}-{}",
            std::process::id(), NEXT_TEMP.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir(&dir)?;
        let result = (|| {
            fs::write(dir.join("remote"), b"corrupt")?;
            let dest = dir.join("local");
            fs::write(&dest, b"good")?;
            let remote = Remote { kind: Kind::Dir(dir.clone()), writable: false };
            assert!(!remote.get_checked("remote", &dest, |p| {
                assert_eq!(fs::read(&dest).unwrap(), b"good");
                assert_eq!(fs::read(p).unwrap(), b"corrupt");
                false
            }));
            assert_eq!(fs::read(&dest)?, b"good");
            assert_eq!(fs::read_dir(&dir)?.count(), 2);
            assert!(remote.get_checked("remote", &dest, |p| p.is_file()));
            assert_eq!(fs::read(&dest)?, b"corrupt");
            Ok(())
        })();
        fs::remove_dir_all(dir)?;
        result
    }
}

#[cfg(test)]
mod parallel_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn runs_every_item_once_for_empty_small_and_parallel_batches() {
        for (count, threads) in [(0, 8), (1, 8), (2, 8), (8, 0), (30, 3)] {
            let seen = AtomicU64::new(0);
            parallel((0..count).collect(), threads, |item| {
                let bit = 1 << item;
                assert_eq!(seen.fetch_or(bit, Ordering::Relaxed) & bit, 0);
            });
            assert_eq!(seen.load(Ordering::Relaxed), (1 << count) - 1);
        }
    }
}
