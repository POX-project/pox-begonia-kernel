//! `sourcefs run`: replay a command's recorded outputs when everything it read
//! last time is unchanged; otherwise run it under the tracer and record it.

use crate::fast;
use crate::git::{err, hex, parse_oid};
use crate::tracer::{self, Event};
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use crate::remote::{self, Remote};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::{CString, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{symlink, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const FORMAT: &str = "sourcefs-action-4";
/// Git blob SHA-1 of empty data (`blob 0\0`).
const EMPTY_BLOB_ID: [u8; 20] = [
    0xe6, 0x9d, 0xe2, 0x9b, 0xb2, 0xd1, 0xd6, 0x43, 0x4b, 0x8b,
    0x29, 0xae, 0x77, 0x5a, 0xd8, 0xc2, 0xe4, 0x8c, 0x53, 0x91,
];

/// Environment variables that describe the terminal session, not the build.
const VOLATILE: &[&str] = &[
    "_", "SHLVL", "OLDPWD", "PWD", "TERM", "COLORTERM", "COLUMNS", "LINES", "DISPLAY", "WAYLAND_DISPLAY",
    "WINDOWID", "LS_COLORS", "XAUTHORITY", "LD_PRELOAD", "MAKE_TERMOUT", "MAKE_TERMERR",
];
const VOLATILE_PREFIX: &[&str] = &["SSH_", "XDG_SESSION", "DBUS_", "SOURCEFS_", "TERM_"];

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
enum State {
    Missing,
    File { id: [u8; 20], exec: bool },
    /// Probe-only (stat/access/non-symlink readlink): no content read, no SHA-1.
    FileMeta { size: u64, exec: bool },
    Dir,
    Link(Vec<u8>),
    Other,
}

#[derive(Serialize, Deserialize)]
enum Input {
    Path { path: Vec<u8>, follow: bool, state: State },
    /// Directory listing, ignoring names the step itself writes.
    List { path: Vec<u8>, ignore: Vec<Vec<u8>>, digest: [u8; 20] },
    /// A full subtree with a verified ENOENT prefix. Appended for old records.
    AbsentPrefix { path: Vec<u8> },
}

#[derive(Serialize, Deserialize)]
enum Output {
    Gone,
    Dir(u32),
    File { id: [u8; 20], mode: u32 },
    Link(Vec<u8>),
}

#[derive(Serialize, Deserialize)]
struct Record {
    inputs: Vec<Input>,
    outputs: Vec<(Vec<u8>, Output)>,
    stdout: [u8; 20],
    stderr: [u8; 20],
}

pub fn cache_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("SOURCEFS_CACHE") {
        return PathBuf::from(d);
    }
    PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| "/tmp".into())).join(".cache/sourcefs")
}

fn cstr(p: &Path) -> Option<CString> {
    CString::new(p.as_os_str().as_bytes()).ok()
}

/// The blob id a SourceFS mount already knows, so hashing needs no fetch.
fn mount_oid(p: &Path) -> Option<[u8; 20]> {
    let c = cstr(p)?;
    let mut buf = [0u8; 64];
    let n = unsafe {
        libc::getxattr(
            c.as_ptr(),
            c"user.sourcefs.oid".as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    };
    if n == 40 {
        parse_oid(&buf[..40]).ok()
    } else {
        None
    }
}

/// Lock-free, multi-process-safe mmap stat cache (`stat.idx`).
/// 65536 slots x 128 bytes = 8 MB sparse file (only touched pages use disk).
const STAT_SLOTS: usize = 32768;
const STAT_MASK: usize = STAT_SLOTS - 1;

#[repr(C, align(64))]
struct StatSlot {
    /// 0 = empty, odd = writer active, even > 0 = valid seqlock generation.
    seq: AtomicU64,
    dev: AtomicU64,
    ino: AtomicU64,
    size: AtomicU64,
    mtime: AtomicU64,
    mtime_nsec: AtomicU64,
    ctime: AtomicU64,
    ctime_nsec: AtomicU64,
    /// 20-byte OID packed into 3 u64s (24 bytes).
    oid0: AtomicU64,
    oid1: AtomicU64,
    oid2: AtomicU64,
    _pad: [u64; 5],
}

const _: () = assert!(std::mem::size_of::<StatSlot>() == 128);

struct StatCache {
    ptr: *mut StatSlot,
    len: usize,
}

impl StatCache {
    fn open(path: &Path) -> Option<Self> {
        let len = STAT_SLOTS * std::mem::size_of::<StatSlot>();
        let f = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path).ok()?;
        let cur = f.metadata().ok()?.len() as usize;
        if cur < len {
            f.set_len(len as u64).ok()?;
        }
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                f.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return None;
        }
        Some(StatCache { ptr: ptr.cast(), len })
    }

    fn slot(&self, idx: usize) -> &StatSlot {
        unsafe { &*self.ptr.add(idx & STAT_MASK) }
    }

    fn hash_key(dev: u64, ino: u64, size: u64, mtime: u64, mtime_ns: u64, ctime: u64, ctime_ns: u64) -> usize {
        let mut h = dev.wrapping_mul(0x9e3779b97f4a7c15)
            ^ ino.wrapping_mul(0xbf58476d1ce4e5b9)
            ^ size.wrapping_mul(0x94d049bb133111eb)
            ^ mtime
            ^ mtime_ns.rotate_left(17)
            ^ ctime.rotate_left(31)
            ^ ctime_ns.rotate_left(47);
        h ^= h >> 30;
        h = h.wrapping_mul(0xbf58476d1ce4e5b9);
        h ^= h >> 27;
        h as usize
    }

    fn get(&self, m: &fs::Metadata) -> Option<[u8; 20]> {
        let (dev, ino, size) = (m.dev(), m.ino(), m.size());
        let (mt, mns, ct, cns) = (m.mtime() as u64, m.mtime_nsec() as u64, m.ctime() as u64, m.ctime_nsec() as u64);
        let base = Self::hash_key(dev, ino, size, mt, mns, ct, cns);
        for probe in 0..2 {
            let s = self.slot(base + probe);
            let s1 = s.seq.load(Ordering::Acquire);
            if s1 == 0 || (s1 & 1) != 0 {
                continue;
            }
            let ok = s.dev.load(Ordering::Relaxed) == dev
                && s.ino.load(Ordering::Relaxed) == ino
                && s.size.load(Ordering::Relaxed) == size
                && s.mtime.load(Ordering::Relaxed) == mt
                && s.mtime_nsec.load(Ordering::Relaxed) == mns
                && s.ctime.load(Ordering::Relaxed) == ct
                && s.ctime_nsec.load(Ordering::Relaxed) == cns;
            if !ok {
                continue;
            }
            let o0 = s.oid0.load(Ordering::Relaxed);
            let o1 = s.oid1.load(Ordering::Relaxed);
            let o2 = s.oid2.load(Ordering::Relaxed);
            std::sync::atomic::fence(Ordering::Acquire);
            if s.seq.load(Ordering::Relaxed) == s1 {
                let mut oid = [0u8; 20];
                oid[0..8].copy_from_slice(&o0.to_ne_bytes());
                oid[8..16].copy_from_slice(&o1.to_ne_bytes());
                oid[16..20].copy_from_slice(&o2.to_ne_bytes()[..4]);
                return Some(oid);
            }
        }
        None
    }

    fn put(&self, m: &fs::Metadata, oid: &[u8; 20]) {
        let (dev, ino, size) = (m.dev(), m.ino(), m.size());
        let (mt, mns, ct, cns) = (m.mtime() as u64, m.mtime_nsec() as u64, m.ctime() as u64, m.ctime_nsec() as u64);
        let base = Self::hash_key(dev, ino, size, mt, mns, ct, cns);
        // Prefer an empty slot among the 2 probes, otherwise overwrite slot 0.
        let idx = if self.slot(base).seq.load(Ordering::Relaxed) == 0 {
            base
        } else if self.slot(base + 1).seq.load(Ordering::Relaxed) == 0 {
            base + 1
        } else {
            base
        };
        let s = self.slot(idx);
        let s1 = s.seq.load(Ordering::Relaxed);
        if (s1 & 1) != 0 {
            return;
        }
        if s.seq.compare_exchange(s1, s1.wrapping_add(1), Ordering::AcqRel, Ordering::Relaxed).is_err() {
            return;
        }
        s.dev.store(dev, Ordering::Relaxed);
        s.ino.store(ino, Ordering::Relaxed);
        s.size.store(size, Ordering::Relaxed);
        s.mtime.store(mt, Ordering::Relaxed);
        s.mtime_nsec.store(mns, Ordering::Relaxed);
        s.ctime.store(ct, Ordering::Relaxed);
        s.ctime_nsec.store(cns, Ordering::Relaxed);
        let mut tail = [0u8; 8];
        tail[..4].copy_from_slice(&oid[16..20]);
        s.oid0.store(u64::from_ne_bytes(oid[0..8].try_into().unwrap()), Ordering::Relaxed);
        s.oid1.store(u64::from_ne_bytes(oid[8..16].try_into().unwrap()), Ordering::Relaxed);
        s.oid2.store(u64::from_ne_bytes(tail), Ordering::Relaxed);
        s.seq.store(s1.wrapping_add(2), Ordering::Release);
    }
}

impl Drop for StatCache {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr.cast(), self.len);
        }
    }
}

/// Path relocation: anything under the project root is stored relative to it, so
/// a record made in one checkout applies to another.
struct Root(Vec<u8>);

impl Root {
    fn find(cwd: &Path) -> Root {
        if let Some(r) = std::env::var_os("SOURCEFS_ROOT") {
            return Root(tracer::clean(Path::new(&r)).into_os_string().into_vec());
        }
        let r = cwd.ancestors().find(|a| a.join(".git").exists()).unwrap_or(cwd);
        Root(r.as_os_str().as_bytes().to_vec())
    }

    fn pack(&self, b: &[u8]) -> Vec<u8> {
        let r = &self.0[..];
        if r.len() < 2 {
            return b.to_vec();
        }
        let mut out = Vec::with_capacity(b.len());
        let mut i = 0;
        while i < b.len() {
            let after = b.get(i + r.len());
            let boundary = !matches!(after, Some(c) if c.is_ascii_alphanumeric() || b"-_.".contains(c));
            if b[i..].starts_with(r) && boundary {
                out.extend_from_slice(b"\0R");
                i += r.len();
            } else {
                out.push(b[i]);
                i += 1;
            }
        }
        out
    }

    fn unpack(&self, b: &[u8]) -> PathBuf {
        let v = match b.strip_prefix(b"\0R") {
            Some(rest) => [&self.0[..], rest].concat(),
            None => b.to_vec(),
        };
        PathBuf::from(OsString::from_vec(v))
    }
}

/// Device numbers of live SourceFS mounts. The content-id attribute is trusted
/// only there: `cp -a` copies it onto ordinary files, where it goes stale.
fn our_devices() -> HashSet<u64> {
    let info = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    info.lines()
        .filter(|l| l.split_once(" - ").is_some_and(|(_, fs)| fs.starts_with("fuse sourcefs ")))
        .filter_map(|l| {
            let (major, minor) = l.split_ascii_whitespace().nth(2)?.split_once(':')?;
            Some(libc::makedev(major.parse().ok()?, minor.parse().ok()?))
        })
        .collect()
}

struct Store {
    devices: HashSet<u64>,
    dir: PathBuf,
    stat_cache: Option<StatCache>,
    memo: HashMap<(u64, u64, u64, i64, i64, i64, i64), [u8; 20]>,
    remote: Option<Remote>,
}

impl Store {
    fn open() -> io::Result<Store> {
        let dir = cache_dir();
        if !dir.join("tmp").exists() {
            for d in ["cas", "ac", "tmp"] {
                fs::create_dir_all(dir.join(d))?;
            }
        }
        let dir = dir.canonicalize()?;
        let stat_cache = StatCache::open(&dir.join("stat.idx"));
        Ok(Store { devices: our_devices(), dir, stat_cache, memo: HashMap::new(), remote: Remote::from_env() })
    }

    /// Publishes atomically so parallel build steps never see partial files.
    fn publish(&self, dest: &Path, data: &[u8]) -> io::Result<()> {
        if let Some(d) = dest.parent() {
            if !d.exists() {
                fs::create_dir_all(d)?;
            }
        }
        let tmp = self.dir.join("tmp").join(format!("{}-{}", std::process::id(), hex(&Sha1::digest(data))));
        fs::write(&tmp, data)?;
        fs::rename(tmp, dest)
    }

    fn blob_path(&self, id: &[u8; 20]) -> PathBuf {
        let h = hex(id);
        self.dir.join("cas").join(&h[..2]).join(&h[2..])
    }

    fn put(&self, data: &[u8]) -> io::Result<[u8; 20]> {
        if data.is_empty() {
            return Ok(EMPTY_BLOB_ID);
        }
        let id = blob_id_bytes(data);
        let p = self.blob_path(&id);
        if !p.exists() {
            self.publish(&p, data)?;
        }
        Ok(id)
    }

    fn get(&self, id: &[u8; 20]) -> io::Result<Vec<u8>> {
        if *id == EMPTY_BLOB_ID {
            return Ok(Vec::new());
        }
        self.have_blob(id);
        fs::read(self.blob_path(id))
    }

    /// True when the blob is in the local store, fetching it from the shared cache if needed.
    fn have_blob(&self, id: &[u8; 20]) -> bool {
        let p = self.blob_path(id);
        if p.exists() {
            return true;
        }
        let Some(r) = &self.remote else { return false };
        r.get_checked(&remote::blob_rel(&hex(id)), &p, |tmp| {
            tmp.metadata().is_ok_and(|m| blob_id_file(tmp, m.len()).is_ok_and(|g| g == *id))
        }) || p.is_file()
    }

    /// Makes the shared cache hold record `rec_path` and the blobs it needs.
    fn share(&self, slot: &Path, rec_path: &Path) {
        let Some(r) = self.remote.as_ref().filter(|r| r.writable) else { return };
        let (Some(key), Some(rec)) = (slot.file_name().and_then(|k| k.to_str()), read_record(rec_path)) else { return };
        let mut ids: Vec<[u8; 20]> = vec![rec.stdout, rec.stderr];
        ids.extend(rec.outputs.iter().filter_map(|(_, o)| if let Output::File { id, .. } = o { Some(*id) } else { None }));
        ids.retain(|i| *i != EMPTY_BLOB_ID);
        ids.sort_unstable();
        ids.dedup();
        let paths: Vec<([u8; 20], PathBuf)> = ids.into_iter().map(|id| (id, self.blob_path(&id))).collect();
        remote::parallel(paths, 8, |(id, p)| {
            if p.exists() {
                r.put_new(&remote::blob_rel(&hex(&id)), &p);
            }
        });
        r.put(&format!("ac/{key}"), rec_path);
    }

    /// Looks for a record for `slot` in the shared cache; true if a new one arrived.
    fn pull(&self, slot: &Path) -> bool {
        let Some(r) = &self.remote else { return false };
        let Some(key) = slot.file_name().and_then(|k| k.to_str()) else { return false };
        let tmp = self.dir.join("tmp").join(format!("pull-{}-{key}", std::process::id()));
        if !r.get(&format!("ac/{key}"), &tmp) {
            return false;
        }
        let fresh = fs::read(&tmp).ok().is_some_and(|data| {
            let dest = slot.join(hex(&Sha1::digest(&data)));
            !dest.exists() && self.publish(&dest, &data).is_ok()
        });
        let _ = fs::remove_file(&tmp);
        fresh
    }

    /// Git blob id of a regular file, memoised on its identity and timestamps.
    fn file_id(&mut self, p: &Path, m: &fs::Metadata) -> Option<[u8; 20]> {
        let mkey = (m.dev(), m.ino(), m.size(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec());
        if let Some(&id) = self.memo.get(&mkey) {
            return Some(id);
        }
        if let Some(sc) = &self.stat_cache {
            if let Some(id) = sc.get(m) {
                self.memo.insert(mkey, id);
                return Some(id);
            }
        }
        let id = if self.devices.contains(&m.dev()) {
            mount_oid(p).or_else(|| blob_id_file(p, m.size()).ok())?
        } else {
            blob_id_file(p, m.size()).ok()?
        };
        // A file written within the last moments may change again unnoticed.
        let age = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0) - m.ctime();
        if age > 2 {
            if let Some(sc) = &self.stat_cache {
                sc.put(m, &id);
            }
            self.memo.insert(mkey, id);
        }
        Some(id)
    }

    fn state(&mut self, p: &Path, follow: bool, need_content: bool) -> State {
        let m = if follow { fs::metadata(p) } else { fs::symlink_metadata(p) };
        let Ok(m) = m else { return State::Missing };
        if m.is_dir() {
            State::Dir
        } else if m.file_type().is_symlink() {
            fs::read_link(p).map(|t| State::Link(t.into_os_string().into_vec())).unwrap_or(State::Other)
        } else if m.is_file() {
            let exec = m.mode() & 0o111 != 0;
            if !need_content {
                return State::FileMeta { size: m.size(), exec };
            }
            match self.file_id(p, &m) {
                Some(id) => State::File { id, exec },
                None => State::Other,
            }
        } else {
            State::Other
        }
    }
}

/// Streams a file through SHA-1 in 64 KB chunks (no huge heap allocation for 35 MB binaries).
fn blob_id_file(p: &Path, size: u64) -> io::Result<[u8; 20]> {
    let mut f = File::open(p)?;
    let mut h = Sha1::new();
    let mut hdr = [0u8; 32];
    let mut w = &mut hdr[..];
    let _ = write!(w, "blob {size}\0");
    let used = 32 - w.len();
    h.update(&hdr[..used]);
    let mut buf = [0u8; 65536];
    let mut total = 0u64;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        total += n as u64;
    }
    if total != size {
        // File changed concurrently while hashing: fall back to exact bytes.
        return Ok(blob_id_bytes(&fs::read(p)?));
    }
    Ok(h.finalize().into())
}

pub fn blob_id_bytes(data: &[u8]) -> [u8; 20] {
    let mut h = Sha1::new();
    let mut hdr = [0u8; 32];
    let mut w = &mut hdr[..];
    let _ = write!(w, "blob {}\0", data.len());
    let used = 32 - w.len();
    h.update(&hdr[..used]);
    h.update(data);
    h.finalize().into()
}

pub fn blob_id(data: &[u8]) -> String {
    hex(&blob_id_bytes(data))
}

fn names(dir: &Path) -> Vec<Vec<u8>> {
    let mut v: Vec<Vec<u8>> = fs::read_dir(dir)
        .map(|d| d.flatten().map(|e| e.file_name().into_vec()).collect())
        .unwrap_or_default();
    v.sort_unstable();
    v
}

fn listing_digest(names: &[Vec<u8>], ignore: &[Vec<u8>]) -> [u8; 20] {
    let mut h = Sha1::new();
    for n in names.iter().filter(|n| !ignore.contains(n)) {
        h.update(n);
        h.update([0]);
    }
    h.finalize().into()
}

fn action_key(argv: &[OsString], cwd: &Path, root: &Root) -> String {
    let mut h = Sha1::new();
    let mut add = |b: &[u8]| {
        h.update((b.len() as u64).to_le_bytes());
        h.update(b);
    };
    add(FORMAT.as_bytes());
    add(&root.pack(cwd.as_os_str().as_bytes()));
    add(&(argv.len() as u64).to_le_bytes());
    for a in argv {
        add(&root.pack(a.as_bytes()));
    }
    let env: BTreeMap<OsString, OsString> = std::env::vars_os().collect();
    for (k, v) in env {
        let k_str = k.to_string_lossy();
        if VOLATILE.contains(&k_str.as_ref()) || VOLATILE_PREFIX.iter().any(|p| k_str.starts_with(p)) {
            continue;
        }
        add(k.as_bytes());
        add(&root.pack(v.as_bytes()));
    }
    hex(&h.finalize())
}

/// The first input that differs from what was recorded, if any.
fn changed(store: &mut Store, root: &Root, rec: &Record) -> Option<PathBuf> {
    rec.inputs.iter().find(|i| !match i {
        Input::Path { path, follow, state } => {
            let p = root.unpack(path);
            let need_content = matches!(state, State::File { .. });
            let now = match store.state(&p, *follow, need_content) {
                State::Link(t) => State::Link(root.pack(&t)),
                s => s,
            };
            now == *state
        }
        Input::List { path, ignore, digest } => listing_digest(&names(&root.unpack(path)), ignore) == *digest,
        Input::AbsentPrefix { path } => fast::still_enoent(&root.unpack(path)),
    })
    .map(|i| match i {
        Input::Path { path, .. } | Input::List { path, .. } | Input::AbsentPrefix { path } => root.unpack(path),
    })
}

/// `SOURCEFS_EXPLAIN=<file>` records why steps were not replayed.
fn explain(argv: &[OsString], why: &str) {
    if let Some(f) = std::env::var_os("SOURCEFS_EXPLAIN") {
        log_to(Path::new(&f), why, argv);
    }
}

fn remove_any(p: &Path) -> io::Result<()> {
    match fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => fs::remove_dir(p),
        Ok(_) => fs::remove_file(p),
        Err(_) => Ok(()),
    }
}

/// Reject unsupported or malformed destinations before touching any output.
/// This is not protection against concurrent changes to the checkout.
fn validate_output_paths(root: &Root, outputs: &[(Vec<u8>, Output)]) -> io::Result<()> {
    let base = Path::new(std::ffi::OsStr::from_bytes(&root.0));
    if outputs.is_empty() {
        return Ok(());
    }
    if !base.is_absolute() || base.canonicalize()? != base {
        return Err(err("cache output root must be a real absolute directory"));
    }
    let mut known: HashMap<&Path, &Output> = HashMap::new();
    let mut previous: Option<&[u8]> = None;
    for (raw, output) in outputs {
        let key = raw.as_slice();
        let Some(relative) = key.strip_prefix(b"\0R/") else {
            return Err(err("cache output is not relative to the project root"));
        };
        if relative.contains(&0)
            || relative.split(|b| *b == b'/').any(|part| matches!(part, b"" | b"." | b".."))
            || previous.is_some_and(|before| before >= key)
        {
            return Err(err("cache output paths must be normalized, unique, and sorted"));
        }
        previous = Some(key);
        if matches!(output, Output::Dir(mode) | Output::File { mode, .. } if mode & !0o777 != 0) {
            return Err(err("cache output uses unsupported permission bits"));
        }
        let path = Path::new(std::ffi::OsStr::from_bytes(relative));
        for ancestor in path.ancestors().skip(1).filter(|p| !p.as_os_str().is_empty()) {
            let known_parent = known.get(ancestor).copied();
            if known_parent.is_some_and(|parent| match parent {
                Output::Dir(_) => false,
                Output::Gone => !matches!(output, Output::Gone),
                _ => true,
            }) {
                return Err(err("cache output has a non-directory recorded parent"));
            }
            match fs::symlink_metadata(base.join(ancestor)) {
                Ok(m) if !m.is_dir() => return Err(err("cache output parent is not a real directory")),
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        known.insert(path, output);
    }
    Ok(())
}

fn restore(store: &Store, root: &Root, rec: &Record) -> io::Result<()> {
    validate_output_paths(root, &rec.outputs)?;
    // Verify all CAS blobs exist before mutating the working tree.
    for (_, o) in &rec.outputs {
        if let Output::File { id, .. } = o {
            if *id != EMPTY_BLOB_ID && !store.have_blob(id) {
                return Err(err("missing cache blob"));
            }
        }
    }
    let out = store.get(&rec.stdout)?;
    let errs = store.get(&rec.stderr)?;

    // `outputs` is sorted by path, so parents precede children.
    for (p, o) in rec.outputs.iter().rev() {
        if matches!(o, Output::Gone) {
            remove_any(&root.unpack(p))?;
        }
    }
    for (p, o) in &rec.outputs {
        let p = root.unpack(p);
        if let (false, Some(d)) = (matches!(o, Output::Gone), p.parent()) {
            if !d.exists() {
                fs::create_dir_all(d)?;
            }
        }
        match o {
            Output::Gone => {}
            Output::Dir(mode) => {
                if !fs::symlink_metadata(&p).is_ok_and(|m| m.is_dir()) {
                    remove_any(&p)?;
                    fs::create_dir(&p)?;
                }
                fs::set_permissions(&p, fs::Permissions::from_mode(*mode))?;
            }
            Output::File { id, mode } => {
                remove_any(&p)?;
                let mut dst = OpenOptions::new().write(true).create_new(true).mode(*mode).open(&p)?;
                if *id != EMPTY_BLOB_ID {
                    let mut src = File::open(store.blob_path(id))?;
                    io::copy(&mut src, &mut dst)?;
                }
                // umask may have stripped bits from mode(2); only chmod if needed.
                if *mode & 0o7777 != dst.metadata().map(|m| m.mode() & 0o7777).unwrap_or(0) {
                    fs::set_permissions(&p, fs::Permissions::from_mode(*mode))?;
                }
            }
            Output::Link(t) => {
                remove_any(&p)?;
                symlink(root.unpack(t), &p)?;
            }
        }
    }
    if !out.is_empty() {
        io::stdout().write_all(&out)?;
        io::stdout().flush()?;
    }
    if !errs.is_empty() {
        io::stderr().write_all(&errs)?;
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PendingKind {
    Probe,
    Readlink,
    Read,
    Exec,
}

impl PendingKind {
    fn merge(self, other: PendingKind) -> PendingKind {
        use PendingKind::*;
        match (self, other) {
            (Exec, _) | (_, Exec) => Exec,
            (Read, _) | (_, Read) => Read,
            (Readlink, _) | (_, Readlink) => Readlink,
            (Probe, Probe) => Probe,
        }
    }
}

/// What `stat` saw when a path was first touched. Hashing happens later, so this
/// is how a change in between (someone saving a file mid-build) is noticed.
#[derive(Clone, Copy, PartialEq)]
struct Seen {
    kind: u32,
    /// dev, ino, size, mtime, ctime. Zero for directories: their times move
    /// whenever anything is created in them.
    identity: (u64, u64, u64, i64, i64, i64, i64),
}

impl Seen {
    fn of(path: &Path, follow: bool) -> Option<Seen> {
        let m = if follow { fs::metadata(path) } else { fs::symlink_metadata(path) }.ok()?;
        let identity = match m.is_dir() {
            true => Default::default(),
            false => (m.dev(), m.ino(), m.size(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec()),
        };
        Some(Seen { kind: m.mode() & libc::S_IFMT, identity })
    }

    /// For a probe only existence and type matter; for content, the identity and
    /// that nothing changed it since the step began (same clock as the kernel's
    /// file times).
    fn still(before: Option<Seen>, path: &Path, follow: bool, content: bool, start: (i64, i64)) -> bool {
        let now = Seen::of(path, follow);
        if !content {
            return before.map(|s| s.kind) == now.map(|s| s.kind);
        }
        before == now && now.is_none_or(|s| (s.identity.5, s.identity.6) <= start)
    }
}

fn filesystem_now() -> io::Result<(i64, i64)> {
    let mut t: libc::timespec = unsafe { std::mem::zeroed() };
    // The coarse clock can lag an already written file's ctime and wrongly
    // invalidate the first build after an edit.
    if unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &mut t) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((t.tv_sec, t.tv_nsec))
}

#[derive(Default)]
struct Trace {
    start: (i64, i64),
    /// Deferred inputs: (path, follow) -> kind. Resolved after child exits (or before any Write to path).
    pending: HashMap<(PathBuf, bool), (PendingKind, Option<Seen>)>,
    /// Already-snapshotted inputs (flushed before a write to the same path/prefix).
    inputs: BTreeMap<(PathBuf, bool), (State, bool)>,
    lists: BTreeMap<PathBuf, Vec<Vec<u8>>>,
    /// path -> did it exist before the first write.
    writes: BTreeMap<PathBuf, bool>,
    opaque: Option<String>,
}

impl Trace {
    fn resolve_one(store: &mut Store, inputs: &mut BTreeMap<(PathBuf, bool), (State, bool)>, path: PathBuf, follow: bool, kind: PendingKind) {
        let mut record = |path: PathBuf, follow: bool, need_content: bool| {
            match inputs.get_mut(&(path.clone(), follow)) {
                Some((st, content)) => {
                    if need_content && matches!(st, State::FileMeta { .. }) {
                        *st = store.state(&path, follow, true);
                    }
                    *content |= need_content;
                }
                None => {
                    let st = store.state(&path, follow, need_content);
                    inputs.insert((path, follow), (st, need_content));
                }
            }
        };
        match kind {
            PendingKind::Probe => record(path, follow, false),
            PendingKind::Read => record(path, follow, true),
            PendingKind::Readlink => {
                let is_link = path.is_symlink();
                record(path, false, is_link);
            }
            PendingKind::Exec => {
                let mut head = [0u8; 256];
                let n = File::open(&path).and_then(|mut f| f.read(&mut head)).unwrap_or(0);
                if let Some(line) = head[..n].strip_prefix(b"#!") {
                    let line = line.split(|&c| c == b'\n').next().unwrap_or_default();
                    if let Some(i) = line.split(|c| c.is_ascii_whitespace()).find(|w| !w.is_empty()) {
                        let interp = PathBuf::from(OsString::from_vec(i.to_vec()));
                        record(interp, true, true);
                    }
                }
                record(path, true, true);
            }
        }
    }

    fn flush_matching(&mut self, store: &mut Store, target: &Path) {
        if self.pending.is_empty() {
            return;
        }
        let mut to_flush = Vec::new();
        for k in self.pending.keys() {
            if k.0 == target || k.0.starts_with(target) {
                to_flush.push(k.clone());
            }
        }
        for k in to_flush {
            if let Some((kind, seen)) = self.pending.remove(&k) {
                self.resolve_checked(store, k.0, k.1, kind, seen);
            }
        }
    }

    fn on(&mut self, store: &mut Store, e: Event) {
        let skip = |p: &Path| {
            ["/proc", "/sys", "/dev"].iter().any(|d| p.starts_with(d)) || p.starts_with(&store.dir)
        };
        match e {
            Event::Opaque(why) => self.opaque = Some(why),
            Event::Probe { path, .. } | Event::Read { path, .. } if skip(&path) => {}
            Event::Readlink(ref p) | Event::Exec(ref p) if skip(p) => {}
            Event::List(p) | Event::Write { path: p, .. } if skip(&p) => {}
            Event::Probe { path, follow } => self.defer_input(path, follow, PendingKind::Probe),
            Event::Read { path, follow } => self.defer_input(path, follow, PendingKind::Read),
            Event::Readlink(path) => self.defer_input(path, false, PendingKind::Readlink),
            Event::Exec(path) => self.defer_input(path, true, PendingKind::Exec),
            Event::List(p) => {
                self.lists.entry(p).or_insert_with_key(|p| names(p));
            }
            Event::Write { mut path, follow } => {
                // Writing through a symlink changes its target.
                if follow && path.is_symlink() {
                    self.flush_matching(store, &path);
                    if !self.writes.contains_key(&path) {
                        Self::resolve_one(store, &mut self.inputs, path.clone(), false, PendingKind::Read);
                    }
                    if let Ok(real) = path.canonicalize() {
                        path = real;
                    }
                }
                // Snapshot any deferred reads/probes on this path before it is mutated!
                self.flush_matching(store, &path);
                let existed = path.symlink_metadata().is_ok();
                self.writes.entry(path).or_insert(existed);
            }
        }
    }

    fn defer_input(&mut self, path: PathBuf, follow: bool, kind: PendingKind) {
        if self.writes.contains_key(&path) {
            return;
        }
        self.pending
            .entry((path, follow))
            .and_modify(|(k, _)| *k = k.merge(kind))
            .or_insert_with_key(|(p, f)| (kind, Seen::of(p, *f)));
    }

    fn resolve_checked(&mut self, store: &mut Store, path: PathBuf, follow: bool, kind: PendingKind, seen: Option<Seen>) {
        Self::resolve_one(store, &mut self.inputs, path.clone(), follow, kind);
        // After hashing, so a change while hashing is caught too.
        let content = matches!(kind, PendingKind::Read | PendingKind::Exec);
        if !Seen::still(seen, &path, follow, content, self.start) {
            self.opaque = Some(format!("{} changed while the step ran", path.display()));
        }
    }

    fn record(mut self, store: &mut Store, root: &Root) -> io::Result<Record> {
        // Resolve all remaining deferred inputs now that the child has exited.
        let pending = std::mem::take(&mut self.pending);
        for ((path, follow), (kind, seen)) in pending {
            self.resolve_checked(store, path, follow, kind, seen);
        }
        if let Some(why) = self.opaque.take() {
            return Err(err(why));
        }

        let mut local_inputs = Vec::new();
        let mut ext_inputs = Vec::new();
        for ((path, follow), (mut state, content)) in self.inputs {
            // Merely checking for (or removing) a file that the step then
            // produces is not a dependency on its previous contents.
            if !content && self.writes.contains_key(&path) {
                continue;
            }
            if let State::Link(t) = &state {
                state = State::Link(root.pack(t));
            }
            let packed = root.pack(path.as_os_str().as_bytes());
            let is_local = packed.starts_with(b"\0R");
            let inp = Input::Path { path: packed, follow, state };
            if is_local {
                local_inputs.push(inp);
            } else {
                ext_inputs.push(inp);
            }
        }
        // Check project-local files FIRST on replay so 1-file edits fail fast!
        let mut inputs = local_inputs;
        inputs.extend(ext_inputs);

        for (dir, seen) in self.lists {
            let ignore: Vec<Vec<u8>> = self
                .writes
                .keys()
                .filter(|w| w.parent() == Some(&dir))
                .filter_map(|w| w.file_name().map(|n| n.as_bytes().to_vec()))
                .collect();
            let digest = listing_digest(&seen, &ignore);
            inputs.push(Input::List { path: root.pack(dir.as_os_str().as_bytes()), ignore, digest });
        }
        let mut outputs = Vec::new();
        for (path, existed) in self.writes {
            let out = match fs::symlink_metadata(&path) {
                Err(_) if existed => Output::Gone,
                Err(_) => continue, // temporary file
                Ok(m) if m.is_dir() => Output::Dir(m.mode() & 0o7777),
                Ok(m) if m.file_type().is_symlink() => {
                    Output::Link(root.pack(fs::read_link(&path)?.as_os_str().as_bytes()))
                }
                Ok(m) if m.is_file() => Output::File { id: store.put(&fs::read(&path)?)?, mode: m.mode() & 0o7777 },
                Ok(_) => return Err(err(format!("{} is not a regular file", path.display()))),
            };
            outputs.push((root.pack(path.as_os_str().as_bytes()), out));
        }
        Ok(Record { inputs, outputs, stdout: EMPTY_BLOB_ID, stderr: EMPTY_BLOB_ID })
    }
}

fn log(store_dir: &Path, what: &str, argv: &[OsString]) {
    log_to(&store_dir.join("log"), what, argv)
}

fn log_to(file: &Path, what: &str, argv: &[OsString]) {
    let cmd = argv.iter().map(|a| a.to_string_lossy()).collect::<Vec<_>>().join(" ").replace('\n', " ");
    if let Ok(mut f) = OpenOptions::new().append(true).create(true).open(file) {
        let _ = f.write_all(format!("{what}\t{cmd}\n").as_bytes());
    }
}

fn pipe() -> io::Result<(File, OwnedFd)> {
    let mut fd = [0i32; 2];
    if unsafe { libc::pipe2(fd.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { (File::from_raw_fd(fd[0]), OwnedFd::from_raw_fd(fd[1])) })
}

fn tee(mut from: File, mut to: impl Write + Send + 'static) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut all = Vec::new();
        let mut buf = [0u8; 8192];
        while let Ok(n @ 1..) = from.read(&mut buf) {
            all.extend_from_slice(&buf[..n]);
            let _ = to.write_all(&buf[..n]).and_then(|_| to.flush());
        }
        all
    })
}

/// A terminal, /dev/null, or a pipe that can never deliver anything (GNU make
/// hands most parallel jobs one). Real piped data is an input we cannot replay.
fn stdin_is_empty() -> bool {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(0, &mut st) } != 0 {
        return false;
    }
    match st.st_mode & libc::S_IFMT {
        libc::S_IFCHR => true,
        libc::S_IFIFO => {
            // Writers all gone and nothing buffered.
            let mut p = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
            let mut waiting: libc::c_int = 0;
            unsafe {
                libc::poll(&mut p, 1, 0) == 1
                    && p.revents & libc::POLLHUP != 0
                    && libc::ioctl(0, libc::FIONREAD, &mut waiting) == 0
                    && waiting == 0
            }
        }
        _ => false,
    }
}

/// Restores the newest record in `slot` whose inputs are all unchanged.
fn try_replay(store: &mut Store, root: &Root, slot: &Path, argv: &[OsString], verbose: bool) -> bool {
    try_replay_local(store, root, slot, argv, verbose) || (store.pull(slot) && try_replay_local(store, root, slot, argv, verbose))
}

fn try_replay_local(store: &mut Store, root: &Root, slot: &Path, argv: &[OsString], verbose: bool) -> bool {
    let mut records: Vec<(SystemTime, PathBuf)> = fs::read_dir(slot)
        .map(|d| d.flatten().filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path()))).collect())
        .unwrap_or_default();
    records.sort_unstable_by(|a, b| b.cmp(a));
    for (_, path) in records {
        let Some(rec) = read_record(&path) else { continue };
        if let Some(p) = changed(store, root, &rec) {
            explain(argv, &format!("changed {}", p.display()));
            continue;
        }
        match restore(store, root, &rec) {
            Ok(()) => {
                manifest(Some(&path));
                if verbose {
                    // One write, so parallel steps do not interleave mid-line.
                    let _ = io::stderr().write_all(format!("sourcefs: replayed {} outputs\n", rec.outputs.len()).as_bytes());
                }
                return true;
            }
            Err(e) => eprintln!("sourcefs: replay failed ({e}); running the command"),
        }
    }
    false
}

fn read_record(path: &Path) -> Option<Record> {
    fs::read(path).ok().and_then(|b| bincode::deserialize(&b).ok())
}

/// Tells an enclosing `sourcefs ninja` which record covers this step; `None`
/// means the step has none, so the build as a whole cannot be recorded.
fn manifest(record: Option<&Path>) {
    if let Some(f) = std::env::var_os("SOURCEFS_MANIFEST") {
        if let Ok(mut f) = fs::OpenOptions::new().append(true).open(f) {
            let mut line = record.map_or_else(|| b"!".to_vec(), |p| p.as_os_str().as_bytes().to_vec());
            line.push(b'\n');
            let _ = f.write_all(&line);
        }
    }
}

pub fn run(argv: &[OsString], verbose: bool) -> io::Result<i32> {
    // Compiler feature probes (kbuild compiles /dev/null into a `.tmp_<pid>`
    // directory) never repeat and cost more to trace than to run.
    if argv.iter().any(|a| a == "/dev/null") && argv.iter().any(|a| a.as_bytes().starts_with(b".tmp_")) {
        let s = Command::new(&argv[0]).args(&argv[1..]).status()?;
        return Ok(s.code().unwrap_or(1));
    }
    if !stdin_is_empty() {
        if verbose {
            eprintln!("sourcefs: data on stdin; running without the cache");
        }
        manifest(None);
        let s = Command::new(&argv[0]).args(&argv[1..]).status()?;
        return Ok(s.code().unwrap_or(1));
    }
    let mut store = Store::open()?;
    let cwd = std::env::current_dir()?;
    let root = Root::find(&cwd);
    let quick = std::env::var_os("SOURCEFS_FAST").is_some_and(|v| v == "1").then(|| fast::parse(argv, &cwd)).flatten();
    let compact = std::env::var_os("SOURCEFS_COMPACT_MISSING").is_some_and(|v| v == "1");
    let mut keyed = argv.to_vec();
    if quick.is_some() {
        // Never mix tracing, ordinary fast, and compact fast records.
        keyed.push(if compact { "\0fast-compact" } else { "\0fast" }.into());
    }
    let key = action_key(&keyed, &cwd, &root);
    let slot = store.dir.join("ac").join(&key);

    if try_replay(&mut store, &root, &slot, argv, verbose) {
        log(&store.dir, "hit", argv);
        return Ok(0);
    }

    if !slot.exists() {
        explain(argv, "new command");
    }
    // `.incbin` pulls in files no dependency file mentions.
    if let Some(job) = quick.filter(|j| !mentions_incbin(&j.source)) {
        return compile_and_record(&mut store, &root, &cwd, &slot, argv, &job, compact);
    }
    let null = File::open("/dev/null")?;
    let (out_r, out_w) = pipe()?;
    let (err_r, err_w) = pipe()?;
    let start = filesystem_now()?;
    let child = tracer::spawn(argv, [null.as_raw_fd(), out_w.as_raw_fd(), err_w.as_raw_fd()])?;
    drop((out_w, err_w));
    let t_out = tee(out_r, io::stdout());
    let t_err = tee(err_r, io::stderr());
    let mut trace = Trace { start, ..Trace::default() };
    let code = tracer::run(child, &mut |e| trace.on(&mut store, e))?;
    let out = t_out.join().unwrap_or_default();
    let errs = t_err.join().unwrap_or_default();

    let why = match (&trace.opaque, code) {
        (Some(w), _) => Some(w.clone()),
        (None, c) if c != 0 => Some(format!("exit status {c}")),
        _ => None,
    };
    if let Some(why) = why {
        log(&store.dir, "uncached", argv);
        manifest(None);
        explain(argv, &format!("uncached: {why}"));
        if verbose {
            eprintln!("sourcefs: not cached: {why}");
        }
        return Ok(code);
    }
    // A failure to record must not fail a build step that succeeded.
    let saved = (|| -> io::Result<()> {
        let mut rec = trace.record(&mut store, &root)?;
        rec.stdout = store.put(&out)?;
        rec.stderr = store.put(&errs)?;
        let data = bincode::serialize(&rec).map_err(io::Error::other)?;
        let dest = slot.join(hex(&Sha1::digest(&data)));
        store.publish(&dest, &data)?;
        store.share(&slot, &dest);
        manifest(Some(&dest));
        Ok(())
    })();
    match saved {
        Ok(()) => log(&store.dir, "miss", argv),
        Err(e) => {
            manifest(None);
            eprintln!("sourcefs: not cached: {e}")
        }
    }
    Ok(code)
}

/// `sourcefs ninja`. A clean build whose every step has a record is folded into
/// one build record; next time the whole tree is restored without starting ninja.
/// The ninja to run: SOURCEFS_NINJA when a wrapper sits in front of the real one.
fn real_ninja() -> Command {
    Command::new(std::env::var_os("SOURCEFS_NINJA").unwrap_or_else(|| "ninja".into()))
}

/// Options that matter for listing commands, and the goals that follow them.
/// Progress flags are dropped: a status pipe nobody reads would block the listing.
fn split_goals(args: &[OsString]) -> (Vec<OsString>, Vec<OsString>) {
    let (mut opts, mut goals) = (Vec::new(), Vec::new());
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let b = a.as_bytes();
        match b {
            b"--frontend_file" | b"--frontend" => drop(it.next()),
            b"-d" => drop(it.next()),
            b"-C" | b"-f" | b"-j" | b"-k" | b"-l" | b"-w" | b"-o" => {
                opts.push(a.clone());
                opts.extend(it.next().cloned());
            }
            _ if b.starts_with(b"-") => opts.push(a.clone()),
            _ => goals.push(a.clone()),
        }
    }
    (opts, goals)
}

pub fn ninja(args: &[OsString], shim: &Path) -> io::Result<i32> {
    let mut cmd = real_ninja();
    cmd.args(args);
    // Don't overwrite the caller's preload or strip it from Ninja children.
    if std::env::var_os("LD_PRELOAD").is_some_and(|value| !value.is_empty()) {
        return Err(std::os::unix::process::CommandExt::exec(&mut cmd));
    }
    cmd.env("LD_PRELOAD", shim).env("SOURCEFS_BIN", std::env::current_exe()?);
    // Tools and dry runs build nothing.
    let tool = args.iter().any(|a| {
        let a = a.as_bytes();
        a.starts_with(b"-t") || a.starts_with(b"-n") || a.starts_with(b"-h") || a == b"--version" || a == b"--help"
    });
    if tool || !stdin_is_empty() {
        return Err(std::os::unix::process::CommandExt::exec(&mut cmd));
    }
    let mut store = Store::open()?;
    let cwd = std::env::current_dir()?;
    let root = Root::find(&cwd);
    // How many jobs run at once does not change what is built.
    let mut argv = vec![OsString::from("sourcefs-build:ninja")];
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_bytes() {
            b"-j" | b"-l" => drop(it.next()),
            b if b.starts_with(b"-j") || b.starts_with(b"-l") => {}
            _ => argv.push(a.clone()),
        }
    }
    let slot = store.dir.join("ac").join(action_key(&argv, &cwd, &root));
    if try_replay(&mut store, &root, &slot, &argv, false) {
        log(&store.dir, "build-hit", &argv);
        println!("sourcefs: whole build replayed from the cache");
        return Ok(0);
    }
    let list = store.dir.join("tmp").join(format!("manifest-{}", std::process::id()));
    File::create(&list)?;
    let status = cmd.env("SOURCEFS_MANIFEST", &list).status()?;
    let steps = fs::read_to_string(&list).unwrap_or_default();
    let _ = fs::remove_file(&list);
    if status.success() {
        // Failing to fold only costs speed next time.
        if let Err(e) = fold(&mut store, &root, &cwd, args, &steps, &slot) {
            explain(&argv, &format!("build not recorded: {e}"));
        }
    }
    Ok(status.code().unwrap_or(1))
}

/// The directory ninja works in, its build file and the files that one pulls in.
fn build_files(cwd: &Path, args: &[OsString]) -> (PathBuf, Vec<PathBuf>, PathBuf) {
    let (mut dir, mut file) = (cwd.to_path_buf(), PathBuf::from("build.ninja"));
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let b = a.as_bytes();
        for (flag, is_dir) in [(&b"-C"[..], true), (&b"-f"[..], false)] {
            let Some(rest) = b.strip_prefix(flag) else { continue };
            let value = match rest.is_empty() {
                true => it.next().cloned().unwrap_or_default(),
                false => OsString::from_vec(rest.to_vec()),
            };
            match is_dir {
                true => dir = tracer::clean(&dir.join(value)),
                false => file = PathBuf::from(value),
            }
        }
    }
    let mut files = vec![dir.join(file)];
    let mut builddir = dir.clone();
    let mut i = 0;
    while i < files.len() && files.len() < 10_000 {
        for line in fs::read_to_string(&files[i]).unwrap_or_default().lines() {
            if let Some(f) = line.strip_prefix("include ").or_else(|| line.strip_prefix("subninja ")) {
                let f = dir.join(f.trim());
                if !files.contains(&f) {
                    files.push(f);
                }
            } else if let Some(v) = line.strip_prefix("builddir").and_then(|r| r.trim_start().strip_prefix('=')) {
                builddir = dir.join(v.trim());
            }
        }
        i += 1;
    }
    (dir, files, builddir)
}

fn fold(store: &mut Store, root: &Root, cwd: &Path, args: &[OsString], steps: &str, slot: &Path) -> io::Result<()> {
    let (opts, goals) = split_goals(args);
    let listed = real_ninja().args(&opts).args(["-t", "commands"]).args(&goals).output()?;
    let wanted = listed.stdout.iter().filter(|&&c| c == b'\n').count();
    let done = steps.lines().count();
    if !listed.status.success() || done == 0 || done != wanted {
        return Err(err(format!("{done} of {wanted} steps ran; only a clean build is recorded")));
    }
    let mut records = Vec::with_capacity(done);
    for line in steps.lines() {
        records.push(read_record(Path::new(line)).ok_or_else(|| err("a step was not cacheable"))?);
    }
    let (_, files, builddir) = build_files(cwd, args);
    let mut produced: BTreeSet<Vec<u8>> =
        records.iter().flat_map(|r| r.outputs.iter().map(|(p, _)| p.clone())).collect();
    for name in [".ninja_log", ".ninja_deps"] {
        produced.insert(root.pack(builddir.join(name).as_os_str().as_bytes()));
    }
    // What is on disk now is the result; depfiles ninja has consumed are gone.
    let mut outputs = Vec::new();
    for packed in &produced {
        let path = root.unpack(packed);
        let Ok(m) = fs::symlink_metadata(&path) else { continue };
        let out = if m.is_dir() {
            Output::Dir(m.mode() & 0o7777)
        } else if m.file_type().is_symlink() {
            Output::Link(root.pack(fs::read_link(&path)?.as_os_str().as_bytes()))
        } else {
            Output::File { id: store.put(&fs::read(&path)?)?, mode: m.mode() & 0o7777 }
        };
        outputs.push((packed.clone(), out));
    }
    // Inputs of the build are inputs of its steps that no step produced.
    let mut inputs = Vec::new();
    let mut known = BTreeSet::new();
    for rec in records {
        for i in rec.inputs {
            match &i {
                Input::List { .. } => return Err(err("a step lists a directory")),
                Input::AbsentPrefix { .. } => return Err(err("a step uses a compact absence guard")),
                Input::Path { path, .. } if produced.contains(path) => {}
                Input::Path { .. } => {
                    if known.insert(bincode::serialize(&i).map_err(io::Error::other)?) {
                        inputs.push(i);
                    }
                }
            }
        }
    }
    for f in files {
        let state = store.state(&f, true, true);
        inputs.push(Input::Path { path: root.pack(f.as_os_str().as_bytes()), follow: true, state });
    }
    let empty = store.put(b"")?;
    let rec = Record { inputs, outputs, stdout: empty, stderr: empty };
    if let Some(p) = changed(store, root, &rec) {
        return Err(err(format!("{} changed during the build", p.display())));
    }
    let data = bincode::serialize(&rec).map_err(io::Error::other)?;
    let dest = slot.join(hex(&Sha1::digest(&data)));
    store.publish(&dest, &data)?;
    store.share(slot, &dest);
    Ok(())
}

fn mentions_incbin(p: &Path) -> bool {
    fs::read(p).map_or(true, |d| d.windows(6).any(|w| w == b"incbin"))
}

/// Runs a compile untraced and records it from its dependency file.
fn compile_and_record(
    store: &mut Store,
    root: &Root,
    cwd: &Path,
    slot: &Path,
    argv: &[OsString],
    job: &fast::Compile,
    compact: bool,
) -> io::Result<i32> {
    let start = filesystem_now()?;
    let mut child =
        Command::new(&argv[0]).args(&argv[1..]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let out = child.stdout.take().map(|f| tee(File::from(OwnedFd::from(f)), io::stdout()));
    let errs = child.stderr.take().map(|f| tee(File::from(OwnedFd::from(f)), io::stderr()));
    let status = child.wait()?;
    let out = out.and_then(|t| t.join().ok()).unwrap_or_default();
    let errs = errs.and_then(|t| t.join().ok()).unwrap_or_default();
    let code = status.code().unwrap_or(1);
    let saved = (|| -> io::Result<()> {
        if !status.success() {
            return Err(err(format!("exit status {code}")));
        }
        let deps = fast::dependencies(&fs::read(&job.depfile)?, cwd);
        if !deps.contains(&job.source) {
            return Err(err("dependency file does not list the source"));
        }
        let mut inputs = Vec::new();
        let mut add = |store: &mut Store, path: &Path, content: bool| {
            let state = store.state(path, true, content);
            inputs.push(Input::Path { path: root.pack(path.as_os_str().as_bytes()), follow: true, state });
        };
        // Project files first: they are what changes.
        for d in deps.iter().chain([&job.compiler]) {
            let m = fs::metadata(d)?;
            add(store, d, true);
            if (m.ctime(), m.ctime_nsec()) > start {
                return Err(err(format!("{} changed while compiling", d.display())));
            }
            if d != &job.compiler && mentions_incbin(d) {
                return Err(err(format!("{} uses incbin", d.display())));
            }
        }
        let (exact, prefixes) = fast::absent(job, &deps, compact);
        for p in exact {
            add(store, &p, false);
        }
        for p in prefixes {
            if !fast::still_enoent(&p) {
                return Err(err(format!("{} appeared while recording", p.display())));
            }
            inputs.push(Input::AbsentPrefix { path: root.pack(p.as_os_str().as_bytes()) });
        }
        let mut outputs = Vec::new();
        for p in [&job.object, &job.depfile] {
            let m = fs::metadata(p)?;
            let out = Output::File { id: store.put(&fs::read(p)?)?, mode: m.mode() & 0o7777 };
            outputs.push((root.pack(p.as_os_str().as_bytes()), out));
        }
        // The replay validator requires canonical path ordering. Compiler
        // argument order does not imply the object sorts before its depfile.
        outputs.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let rec = Record { inputs, outputs, stdout: store.put(&out)?, stderr: store.put(&errs)? };
        let data = bincode::serialize(&rec).map_err(io::Error::other)?;
        let dest = slot.join(hex(&Sha1::digest(&data)));
        store.publish(&dest, &data)?;
        store.share(&slot, &dest);
        manifest(Some(&dest));
        Ok(())
    })();
    match saved {
        Ok(()) => log(&store.dir, "miss", argv),
        Err(e) => {
            manifest(None);
            log(&store.dir, "uncached", argv);
            explain(argv, &format!("uncached: {e}"));
        }
    }
    Ok(code)
}

pub fn stats() -> io::Result<()> {
    let dir = cache_dir();
    let text = fs::read_to_string(dir.join("log")).unwrap_or_default();
    let count = |w: &str| text.lines().filter(|l| l.split('\t').next() == Some(w)).count();
    println!("cache {}", dir.display());
    println!("replayed {}\nexecuted and recorded {}\nnot cacheable {}", count("hit"), count("miss"), count("uncached"));
    println!("whole builds replayed {}", count("build-hit"));
    Ok(())
}

pub fn clear() -> io::Result<()> {
    let dir = cache_dir();
    for d in ["cas", "ac", "stat", "tmp"] {
        match fs::remove_dir_all(dir.join(d)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    let _ = fs::remove_file(dir.join("stat.idx"));
    let _ = fs::remove_file(dir.join("log"));
    Ok(())
}

pub fn shim_path(bytes: &[u8]) -> io::Result<PathBuf> {
    let store = Store::open()?;
    let p = store.dir.join(format!("ninja-shim-{}.so", &blob_id(bytes)[..12]));
    if !p.exists() {
        store.publish(&p, bytes)?;
    }
    Ok(p)
}

#[cfg(test)]
mod output_path_tests {
    use super::*;

    #[test]
    fn output_metadata_is_checked_without_writing_to_destinations() -> io::Result<()> {
        let dir = std::env::temp_dir().join(format!("sourcefs-path-test-{}", std::process::id()));
        fs::create_dir(&dir)?;
        let result = (|| {
            let base = dir.canonicalize()?;
            let root = Root(base.as_os_str().as_bytes().to_vec());
            let pair = |path: &[u8], output| (path.to_vec(), output);
            validate_output_paths(&root, &[
                pair(b"\0R/build", Output::Dir(0o755)),
                pair(b"\0R/build/result", Output::File { id: EMPTY_BLOB_ID, mode: 0o644 }),
            ])?;
            for bad in [b"unrooted".as_slice(), b"\0R/", b"\0R/./unused", b"\0R/build/../unused"] {
                assert!(validate_output_paths(&root, &[pair(bad, Output::Gone)]).is_err());
            }
            assert!(validate_output_paths(&root, &[
                pair(b"\0R/build", Output::Link(b"elsewhere".to_vec())),
                pair(b"\0R/build/result", Output::Gone),
            ]).is_err());
            assert!(validate_output_paths(&root, &[
                pair(b"\0R/build", Output::Dir(0o755)),
                pair(b"\0R/build", Output::Gone),
            ]).is_err());
            fs::create_dir(base.join("real"))?;
            symlink("real", base.join("linked"))?;
            assert!(validate_output_paths(&root, &[pair(b"\0R/linked/result", Output::Gone)]).is_err());
            assert!(validate_output_paths(&root, &[pair(b"\0R/build", Output::Dir(0o4755))]).is_err());
            assert!(!base.join("build").exists());
            Ok(())
        })();
        fs::remove_dir_all(dir)?;
        result
    }
}
