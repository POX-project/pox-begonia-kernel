//! Runs a command and reports every file-system access it and its descendants
//! make, *before* the access happens. A seccomp filter makes the kernel hand the
//! system calls of interest to us (user notification) and nothing else is
//! interrupted. Where that is unavailable (before Linux 5.19, or inside a container that already
//! uses it) ptrace is used instead. Synchronous wake-up (6.6) is much faster.
//! x86_64 only.

use crate::git::err;
use std::collections::{HashMap, HashSet};
use std::ffi::{CString, OsString};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};

#[cfg(not(target_arch = "x86_64"))]
compile_error!("the tracer supports x86_64 only");

pub enum Event {
    /// Metadata looked at (stat, access, chdir, unlink, mkdir, ...).
    Probe { path: PathBuf, follow: bool },
    /// Contents consumed (open for reading, exec, readlink, append).
    Read { path: PathBuf, follow: bool },
    /// readlink/readlinkat: only a Read if the path is an actual symlink.
    Readlink(PathBuf),
    /// execve/execveat: Read of the binary (and any #! interpreter).
    Exec(PathBuf),
    /// Directory entries listed.
    List(PathBuf),
    /// About to create, change or remove.
    Write { path: PathBuf, follow: bool },
    /// Something happened that makes the run unsafe to replay.
    Opaque(String),
}

// Sorted syscall numbers, x86_64 (includes 81 = fchdir for cwd cache invalidation).
const TRACED_SORTED: &[u32] = &[
    2, 4, 6, 21, 42, 59, 76, 78, 80, 81, 82, 83, 84, 85, 86, 87, 88, 89, 90, 91, 132, 217, 235,
    257, 258, 262, 263, 264, 265, 266, 267, 268, 269, 280, 316, 322, 332, 437, 439, 452,
];
const IO_URING_SETUP: u32 = 425;
const AUDIT_ARCH_X86_64: u32 = 0xc000_003e;

/// Emits a balanced binary search tree over `nums` (sorted) into `out`,
/// jumping to `ret_trace_idx` on match or `ret_allow_idx` on miss.
/// Since BPF jumps are relative forward offsets, we build bottom-up by emitting
/// nodes in pre-order and patching jump offsets.
fn build_bst(nums: &[u32], out: &mut Vec<libc::sock_filter>, trace_jumps: &mut Vec<(usize, bool)>, allow_jumps: &mut Vec<(usize, bool)>) {
    if nums.is_empty() {
        let idx = out.len();
        // Always jump to allow
        out.push(libc::sock_filter { code: 0x05, jt: 0, jf: 0, k: 0 });
        allow_jumps.push((idx, true)); // unconditional JA uses k
        return;
    }
    if nums.len() == 1 {
        let idx = out.len();
        out.push(libc::sock_filter { code: 0x15, jt: 0, jf: 0, k: nums[0] });
        trace_jumps.push((idx, true));
        allow_jumps.push((idx, false));
        return;
    }
    let mid = nums.len() / 2;
    let pivot = nums[mid];
    // if A == pivot -> trace
    let eq_idx = out.len();
    out.push(libc::sock_filter { code: 0x15, jt: 0, jf: 0, k: pivot });
    trace_jumps.push((eq_idx, true));
    // if A > pivot -> right subtree, else left subtree
    let gt_idx = out.len();
    out.push(libc::sock_filter { code: 0x25, jt: 0, jf: 0, k: pivot }); // BPF_JMP | BPF_JGT | BPF_K
    // Left subtree immediately follows (jf = 0)
    build_bst(&nums[..mid], out, trace_jumps, allow_jumps);
    let right_start = out.len();
    out[gt_idx].jt = (right_start - gt_idx - 1) as u8;
    build_bst(&nums[mid + 1..], out, trace_jumps, allow_jumps);
}

/// `trace` is the action for calls we watch, `foreign` for other ABIs.
fn filter(trace: u32, foreign: u32) -> Vec<libc::sock_filter> {
    let ld = |k| libc::sock_filter { code: 0x20, jt: 0, jf: 0, k };
    let jeq = |k, jt, jf| libc::sock_filter { code: 0x15, jt, jf, k };
    let jge = |k, jt, jf| libc::sock_filter { code: 0x35, jt, jf, k };
    let ret = |k| libc::sock_filter { code: 0x06, jt: 0, jf: 0, k };
    let mut f = vec![
        ld(4),
        jeq(AUDIT_ARCH_X86_64, 1, 0),
        ret(foreign), // 32-bit program: numbers differ
        ld(0),
        jge(0x4000_0000, 0, 1),
        ret(foreign), // x32 ABI
        jeq(IO_URING_SETUP, 0, 1),
        ret(libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32), // would bypass tracing
    ];
    let mut trace_jumps = Vec::new();
    let mut allow_jumps = Vec::new();
    build_bst(TRACED_SORTED, &mut f, &mut trace_jumps, &mut allow_jumps);
    let trace_idx = f.len();
    f.push(ret(trace));
    let allow_idx = f.len();
    f.push(ret(libc::SECCOMP_RET_ALLOW));
    for (idx, is_true) in trace_jumps {
        let off = (trace_idx - idx - 1) as u8;
        if is_true { f[idx].jt = off; } else { f[idx].jf = off; }
    }
    for (idx, is_true) in allow_jumps {
        let off = (allow_idx - idx - 1) as u32;
        if f[idx].code == 0x05 {
            f[idx].k = off;
        } else if is_true {
            f[idx].jt = off as u8;
        } else {
            f[idx].jf = off as u8;
        }
    }
    f
}

struct Ctx {
    buf: [u8; 4096],
    cwd: HashMap<i32, PathBuf>,
    incomplete: bool,
    observed_exec: bool,
}

impl Ctx {
    fn new() -> Self {
        Ctx { buf: [0u8; 4096], cwd: HashMap::with_capacity(32), incomplete: false, observed_exec: false }
    }

    fn report_incomplete(&mut self, out: &mut dyn FnMut(Event)) {
        if std::mem::take(&mut self.incomplete) {
            out(Event::Opaque("incomplete filesystem trace".into()));
        }
    }

    fn finish(&self, out: &mut dyn FnMut(Event)) {
        // A successful spawn alone does not prove the runner received syscall
        // notifications. Missing exec makes even a zero-output action unsafe.
        if !self.observed_exec {
            out(Event::Opaque("no executable observed by the filesystem tracer".into()));
        }
    }

    fn read_mem(pid: i32, addr: u64, buf: &mut [u8]) -> usize {
        let local = libc::iovec { iov_base: buf.as_mut_ptr().cast(), iov_len: buf.len() };
        let remote = libc::iovec { iov_base: addr as *mut libc::c_void, iov_len: buf.len() };
        let n = unsafe { libc::process_vm_readv(pid, &local, 1, &remote, 1, 0) };
        n.max(0) as usize
    }

    fn read_cstr(&mut self, pid: i32, mut addr: u64) -> Option<Vec<u8>> {
        if addr == 0 {
            return None;
        }
        // Fast path: 99% of paths fit in 256 bytes and don't cross a page.
        let page_rem = 4096 - (addr % 4096) as usize;
        let first_len = page_rem.min(256);
        let n = Self::read_mem(pid, addr, &mut self.buf[..first_len]);
        if n == 0 {
            return None;
        }
        if let Some(z) = self.buf[..n].iter().position(|&c| c == 0) {
            return Some(self.buf[..z].to_vec());
        }
        let mut out = self.buf[..n].to_vec();
        addr += n as u64;
        loop {
            let len = 4096 - (addr % 4096) as usize;
            let n = Self::read_mem(pid, addr, &mut self.buf[..len]);
            if n == 0 {
                return None;
            }
            if let Some(z) = self.buf[..n].iter().position(|&c| c == 0) {
                out.extend_from_slice(&self.buf[..z]);
                return Some(out);
            }
            out.extend_from_slice(&self.buf[..n]);
            addr += n as u64;
            if out.len() > 8192 {
                return None;
            }
        }
    }

    fn fd_path(&mut self, pid: i32, fd: i32) -> Option<PathBuf> {
        if fd == libc::AT_FDCWD {
            if let Some(p) = self.cwd.get(&pid) {
                return Some(p.clone());
            }
            let link = format!("/proc/{pid}/cwd");
            let p = self.link_path(&link)?;
            self.cwd.insert(pid, p.clone());
            return Some(p);
        }
        let link = format!("/proc/{pid}/fd/{fd}");
        self.link_path(&link)
    }

    fn link_path(&mut self, link: &str) -> Option<PathBuf> {
        match std::fs::read_link(link) {
            Ok(path) if path.is_absolute() => Some(path),
            _ => {
                self.incomplete = true;
                None
            }
        }
    }

    /// Reads the raw path and resolves its base directory while the child is paused.
    fn capture_at(&mut self, pid: i32, dirfd: u64, ptr: u64) -> Option<RawPath> {
        let Some(raw) = self.read_cstr(pid, ptr) else {
            self.incomplete = true;
            return None;
        };
        if raw.is_empty() {
            return None;
        }
        if raw[0] == b'/' {
            Some(RawPath { base: None, rel: raw })
        } else {
            let base = self.fd_path(pid, dirfd as i32)?;
            Some(RawPath { base: Some(base), rel: raw })
        }
    }
}

struct RawPath {
    base: Option<PathBuf>,
    rel: Vec<u8>,
}

impl RawPath {
    fn resolve(self) -> PathBuf {
        let full = match self.base {
            None => PathBuf::from(OsString::from_vec(self.rel)),
            Some(mut b) => {
                b.push(OsString::from_vec(self.rel));
                b
            }
        };
        clean(&full)
    }
}

/// Removes `.` and resolves `..` the way the kernel does (after following
/// symlinks in what precedes it), leaving other symlinks visible.
pub fn clean(p: &Path) -> PathBuf {
    let b = p.as_os_str().as_bytes();
    // Fast path: already canonical absolute path without `//` or `/.`
    if b.first() == Some(&b'/')
        && !b.windows(2).any(|w| w == b"//" || w == b"/.")
    {
        if b.len() > 1 && b.last() == Some(&b'/') {
            return PathBuf::from(OsString::from_vec(b[..b.len() - 1].to_vec()));
        }
        return p.to_path_buf();
    }
    let mut out = PathBuf::from("/");
    for c in p.components() {
        match c {
            Component::Normal(n) => out.push(n),
            Component::ParentDir => {
                if let Ok(real) = out.canonicalize() {
                    out = real;
                }
                out.pop();
            }
            _ => {}
        }
    }
    out
}

fn open_is_write(flags: i32) -> bool {
    flags & libc::O_ACCMODE != libc::O_RDONLY || flags & (libc::O_CREAT | libc::O_TRUNC) != 0
}

fn open_events(path: PathBuf, flags: i32, out: &mut dyn FnMut(Event)) {
    let writes = open_is_write(flags);
    let follow = flags & libc::O_NOFOLLOW == 0;
    if flags & libc::O_PATH != 0 || (!writes && flags & libc::O_DIRECTORY != 0) {
        out(Event::Probe { path, follow });
    } else if !writes {
        out(Event::Read { path, follow });
    } else {
        if flags & libc::O_EXCL != 0 {
            out(Event::Probe { path: path.clone(), follow: false });
        } else if flags & libc::O_TRUNC == 0 {
            out(Event::Read { path: path.clone(), follow });
        }
        out(Event::Write { path, follow });
    }
}

/// Captures read-only syscall arguments so the caller can immediately resume
/// the child before running `clean()` and `on(Event)`. Returns `Some(deferred)`
/// if the syscall is read-only and safe to process after resuming, or `None`
/// if it was already processed synchronously (mutating / list / chdir / connect).
enum Deferred {
    Open { path: RawPath, flags: i32 },
    Probe { path: RawPath, follow: bool },
    Readlink(RawPath),
    Exec(RawPath),
}

impl Deferred {
    fn emit(self, out: &mut dyn FnMut(Event)) {
        match self {
            Deferred::Open { path, flags } => open_events(path.resolve(), flags, out),
            Deferred::Probe { path, follow } => out(Event::Probe { path: path.resolve(), follow }),
            Deferred::Readlink(path) => out(Event::Readlink(path.resolve())),
            Deferred::Exec(path) => out(Event::Exec(path.resolve())),
        }
    }
}

fn handle_syscall(ctx: &mut Ctx, pid: i32, nr: i64, args: &[u64; 6], out: &mut dyn FnMut(Event)) -> Option<Deferred> {
    let [a0, a1, a2, a3, a4, _] = *args;
    let cwd = libc::AT_FDCWD as u64;
    let nofollow = |flags: u64| flags as i32 & libc::AT_SYMLINK_NOFOLLOW != 0;

    // Fast path: read-only syscalls capture raw path and defer everything else until after child resumes.
    match nr {
        2 => {
            let flags = a1 as i32;
            let p = ctx.capture_at(pid, cwd, a0)?;
            if !open_is_write(flags) {
                return Some(Deferred::Open { path: p, flags });
            }
            open_events(p.resolve(), flags, out);
            return None;
        }
        257 => {
            let flags = a2 as i32;
            let p = ctx.capture_at(pid, a0, a1)?;
            if !open_is_write(flags) {
                return Some(Deferred::Open { path: p, flags });
            }
            open_events(p.resolve(), flags, out);
            return None;
        }
        437 => {
            let mut how = [0u8; 8];
            if Ctx::read_mem(pid, a2, &mut how) != how.len() {
                ctx.incomplete = true;
                return None;
            }
            let flags = u64::from_ne_bytes(how) as i32;
            let p = ctx.capture_at(pid, a0, a1)?;
            if !open_is_write(flags) {
                return Some(Deferred::Open { path: p, flags });
            }
            open_events(p.resolve(), flags, out);
            return None;
        }
        4 => return ctx.capture_at(pid, cwd, a0).map(|path| Deferred::Probe { path, follow: true }),
        6 => return ctx.capture_at(pid, cwd, a0).map(|path| Deferred::Probe { path, follow: false }),
        262 => return ctx.capture_at(pid, a0, a1).map(|path| Deferred::Probe { path, follow: !nofollow(a3) }),
        332 => return ctx.capture_at(pid, a0, a1).map(|path| Deferred::Probe { path, follow: !nofollow(a2) }),
        21 => return ctx.capture_at(pid, cwd, a0).map(|path| Deferred::Probe { path, follow: true }),
        269 => return ctx.capture_at(pid, a0, a1).map(|path| Deferred::Probe { path, follow: true }),
        439 => return ctx.capture_at(pid, a0, a1).map(|path| Deferred::Probe { path, follow: !nofollow(a3) }),
        89 => return ctx.capture_at(pid, cwd, a0).map(Deferred::Readlink),
        267 => return ctx.capture_at(pid, a0, a1).map(Deferred::Readlink),
        59 | 322 => {
            let path = if nr == 59 {
                ctx.capture_at(pid, cwd, a0)
            } else {
                ctx.capture_at(pid, a0, a1)
            };
            if path.is_some() {
                ctx.observed_exec = true;
            } else {
                ctx.incomplete = true;
            }
            return path.map(Deferred::Exec);
        }
        _ => {}
    }

    // Synchronous path: mutating / chdir / list / connect syscalls.
    let at = |ctx: &mut Ctx, dirfd: u64, ptr: u64| ctx.capture_at(pid, dirfd, ptr).map(RawPath::resolve);
    let change = |p: Option<PathBuf>, follow: bool, out: &mut dyn FnMut(Event)| {
        if let Some(path) = p {
            out(Event::Probe { path: path.clone(), follow });
            out(Event::Write { path, follow });
        }
    };
    let rename = |from: Option<PathBuf>, to: Option<PathBuf>, out: &mut dyn FnMut(Event)| {
        if let (Some(from), Some(to)) = (from, to) {
            match from.symlink_metadata() {
                Ok(m) if m.is_dir() => out(Event::Opaque("renames a directory".into())),
                _ => {
                    out(Event::Read { path: from.clone(), follow: false });
                    out(Event::Write { path: from, follow: false });
                    out(Event::Write { path: to, follow: false });
                }
            }
        }
    };

    match nr {
        80 => {
            if let Some(path) = at(ctx, cwd, a0) {
                out(Event::Probe { path, follow: true });
            }
            ctx.cwd.clear();
        }
        81 => {
            ctx.cwd.clear();
        }
        85 => {
            if let Some(p) = at(ctx, cwd, a0) {
                open_events(p, libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC, out);
            }
        }
        78 | 217 => {
            if let Some(p) = ctx.fd_path(pid, a0 as i32) {
                out(Event::List(p));
            }
        }
        76 => {
            if let Some(path) = at(ctx, cwd, a0) {
                out(Event::Read { path: path.clone(), follow: true });
                out(Event::Write { path, follow: true });
            }
        }
        83 => change(at(ctx, cwd, a0), false, out),
        258 => change(at(ctx, a0, a1), false, out),
        84 | 87 => change(at(ctx, cwd, a0), false, out),
        263 => change(at(ctx, a0, a1), false, out),
        88 => change(at(ctx, cwd, a1), false, out),
        266 => change(at(ctx, a1, a2), false, out),
        86 => {
            if let Some(path) = at(ctx, cwd, a0) {
                out(Event::Read { path, follow: false });
            }
            change(at(ctx, cwd, a1), false, out);
        }
        265 => {
            if let Some(path) = at(ctx, a0, a1) {
                out(Event::Read { path, follow: false });
            }
            change(at(ctx, a2, a3), false, out);
        }
        82 => {
            let f = at(ctx, cwd, a0);
            let t = at(ctx, cwd, a1);
            rename(f, t, out);
        }
        264 => {
            let f = at(ctx, a0, a1);
            let t = at(ctx, a2, a3);
            rename(f, t, out);
        }
        316 => {
            if a4 as u32 & libc::RENAME_EXCHANGE != 0 {
                out(Event::Opaque("exchanges two files".into()));
            }
            let f = at(ctx, a0, a1);
            let t = at(ctx, a2, a3);
            rename(f, t, out);
        }
        90 | 132 | 235 => change(at(ctx, cwd, a0), true, out),
        268 | 452 => change(at(ctx, a0, a1), true, out),
        91 => change(ctx.fd_path(pid, a0 as i32), true, out),
        280 => {
            let p = if a1 == 0 { ctx.fd_path(pid, a0 as i32) } else { at(ctx, a0, a1) };
            change(p, !nofollow(a3), out);
        }
        42 => {
            let mut addr = [0u8; 110];
            let len = (a2 as usize).min(addr.len());
            let n = Ctx::read_mem(pid, a1, &mut addr[..len]);
            if n < len {
                ctx.incomplete = true;
            }
            if n >= 2 {
                match u16::from_ne_bytes([addr[0], addr[1]]) as i32 {
                    libc::AF_INET | libc::AF_INET6 => out(Event::Opaque("uses the network".into())),
                    libc::AF_UNIX => {
                        let s = String::from_utf8_lossy(&addr[2..n]).into_owned();
                        if !s.contains("nscd") && !s.starts_with("/run/systemd/") {
                            out(Event::Opaque(format!("talks to a daemon at {}", s.trim_matches('\0'))));
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    None
}

// <linux/seccomp.h>
#[repr(C)]
#[derive(Default)]
struct Notif {
    id: u64,
    pid: u32,
    flags: u32,
    nr: i32,
    arch: u32,
    ip: u64,
    args: [u64; 6],
}

#[repr(C)]
struct Resp {
    id: u64,
    val: i64,
    error: i32,
    flags: u32,
}

const NOTIF_RECV: libc::c_ulong = 0xc050_2100;
const NOTIF_SEND: libc::c_ulong = 0xc018_2101;
const NOTIF_SET_FLAGS: libc::c_ulong = 0x4008_2104;
const SYNC_WAKE_UP: libc::c_ulong = 1;
const FLAG_CONTINUE: u32 = 1;
const FILTER_NEW_LISTENER: libc::c_ulong = 1 << 3;
const FILTER_WAIT_KILLABLE: libc::c_ulong = 1 << 5;

#[repr(C, align(8))]
struct Control([u8; 32]);

/// Async-signal-safe: passes one descriptor over a socket.
unsafe fn send_fd(sock: i32, fd: i32) -> bool {
    let mut byte = 0u8;
    let mut iov = libc::iovec { iov_base: (&mut byte as *mut u8).cast(), iov_len: 1 };
    let mut control = Control([0; 32]);
    let mut msg: libc::msghdr = std::mem::zeroed();
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.0.as_mut_ptr().cast();
    msg.msg_controllen = libc::CMSG_SPACE(4) as usize;
    let c = libc::CMSG_FIRSTHDR(&msg);
    (*c).cmsg_level = libc::SOL_SOCKET;
    (*c).cmsg_type = libc::SCM_RIGHTS;
    (*c).cmsg_len = libc::CMSG_LEN(4) as usize;
    std::ptr::write_unaligned(libc::CMSG_DATA(c).cast::<i32>(), fd);
    libc::sendmsg(sock, &msg, 0) == 1
}

fn recv_fd(sock: i32) -> Option<OwnedFd> {
    let mut byte = 0u8;
    let mut iov = libc::iovec { iov_base: (&mut byte as *mut u8).cast(), iov_len: 1 };
    let mut control = Control([0; 32]);
    unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.0.as_mut_ptr().cast();
        msg.msg_controllen = control.0.len();
        if libc::recvmsg(sock, &mut msg, libc::MSG_CMSG_CLOEXEC) != 1 {
            return None;
        }
        let c = libc::CMSG_FIRSTHDR(&msg);
        if c.is_null() || (*c).cmsg_type != libc::SCM_RIGHTS {
            return None;
        }
        Some(OwnedFd::from_raw_fd(std::ptr::read_unaligned(libc::CMSG_DATA(c).cast::<i32>())))
    }
}

pub enum Child {
    /// The kernel notifies us; fast.
    Notify { pid: i32, listener: OwnedFd },
    /// Fallback where a container already owns the one allowed listener.
    Ptrace(i32),
}

/// Forks `argv` under the filter. `stdio` are descriptors to install as 0, 1, 2.
pub fn spawn(argv: &[OsString], stdio: [i32; 3]) -> io::Result<Child> {
    if std::env::var_os("SOURCEFS_TRACER").is_none_or(|v| v != "ptrace") {
        if let Some(c) = spawn_notify(argv, stdio)? {
            return Ok(c);
        }
    }
    spawn_ptrace(argv, stdio).map(Child::Ptrace)
}

/// `None` if this kernel or container does not allow a notification listener.
fn spawn_notify(argv: &[OsString], stdio: [i32; 3]) -> io::Result<Option<Child>> {
    let args: Vec<CString> = argv
        .iter()
        .map(|a| CString::new(a.as_bytes()).map_err(|_| err("argument contains NUL")))
        .collect::<io::Result<_>>()?;
    let mut ptrs: Vec<*const libc::c_char> = args.iter().map(|a| a.as_ptr()).collect();
    ptrs.push(std::ptr::null());
    let f = filter(libc::SECCOMP_RET_USER_NOTIF, libc::SECCOMP_RET_USER_NOTIF);
    let prog = libc::sock_fprog { len: f.len() as u16, filter: f.as_ptr() as *mut _ };
    let mut pair = [0i32; 2];
    if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0, pair.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let (ours, theirs) = unsafe { (OwnedFd::from_raw_fd(pair[0]), OwnedFd::from_raw_fd(pair[1])) };
    // Orphaned grandchildren come to us, so we know when the whole tree is gone.
    unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) };
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(io::Error::last_os_error());
    }
    if pid == 0 {
        // Child: only async-signal-safe calls from here on.
        unsafe {
            for (to, &from) in stdio.iter().enumerate() {
                libc::dup2(from, to as i32);
            }
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                libc::_exit(126);
            }
            let flags = FILTER_NEW_LISTENER | FILTER_WAIT_KILLABLE;
            let fd = libc::syscall(libc::SYS_seccomp, libc::SECCOMP_SET_MODE_FILTER, flags, &prog) as i32;
            if fd < 0 || !send_fd(theirs.as_raw_fd(), fd) {
                libc::_exit(126);
            }
            libc::close(fd);
            libc::execvp(ptrs[0], ptrs.as_ptr());
            libc::_exit(127);
        }
    }
    drop(theirs);
    let Some(listener) = recv_fd(ours.as_raw_fd()) else {
        unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) };
        return Ok(None);
    };
    // Optional: older kernels refuse, and only speed is lost.
    unsafe { libc::ioctl(listener.as_raw_fd(), NOTIF_SET_FLAGS, SYNC_WAKE_UP) };
    Ok(Some(Child::Notify { pid, listener }))
}

/// Answers notifications until every descendant has exited; returns the root's exit code.
pub fn run(child: Child, on: &mut dyn FnMut(Event)) -> io::Result<i32> {
    match child {
        Child::Notify { pid, listener } => run_notify(pid, listener, on),
        Child::Ptrace(pid) => run_ptrace(pid, on),
    }
}

fn run_notify(root: i32, listener: OwnedFd, on: &mut dyn FnMut(Event)) -> io::Result<i32> {
    let fd = listener.as_raw_fd();
    let mut ctx = Ctx::new();
    let mut code = 1;
    let mut poll = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    loop {
        // The timeout only matters on kernels that do not report POLLHUP.
        let n = unsafe { libc::poll(&mut poll, 1, 10) };
        if n > 0 && poll.revents & libc::POLLIN != 0 {
            let mut req = Notif::default();
            if unsafe { libc::ioctl(fd, NOTIF_RECV, &mut req) } != 0 {
                continue; // the caller was killed before we got to it
            }
            let deferred = if req.arch != AUDIT_ARCH_X86_64 || req.nr as u32 >= 0x4000_0000 {
                on(Event::Opaque("runs a 32-bit program".into()));
                None
            } else {
                handle_syscall(&mut ctx, req.pid as i32, req.nr as i64, &req.args, on)
            };
            ctx.report_incomplete(on);
            // Record before letting the call go ahead: the file's state now is what
            // the process is about to see.
            if let Some(d) = deferred {
                d.emit(on);
            }
            let resp = Resp { id: req.id, val: 0, error: 0, flags: FLAG_CONTINUE };
            unsafe { libc::ioctl(fd, NOTIF_SEND, &resp) };
            continue;
        }
        let hung_up = n > 0 && poll.revents & (libc::POLLHUP | libc::POLLERR) != 0;
        loop {
            let mut status = 0;
            let flags = if hung_up { libc::__WALL } else { libc::__WALL | libc::WNOHANG };
            match unsafe { libc::waitpid(-1, &mut status, flags) } {
                0 => break,
                p if p > 0 => {
                    ctx.cwd.remove(&p);
                    if p == root {
                        code = if libc::WIFEXITED(status) { libc::WEXITSTATUS(status) } else { 128 + libc::WTERMSIG(status) };
                    }
                }
                _ => match io::Error::last_os_error().raw_os_error() {
                    Some(libc::EINTR) => {}
                    Some(libc::ECHILD) => {
                        ctx.finish(on);
                        return Ok(code);
                    }
                    _ => return Err(io::Error::last_os_error()),
                },
            }
        }
    }
}

fn ptrace(req: libc::c_uint, pid: i32, data: usize) -> libc::c_long {
    unsafe { libc::ptrace(req, pid, std::ptr::null_mut::<libc::c_void>(), data as *mut libc::c_void) }
}

fn spawn_ptrace(argv: &[OsString], stdio: [i32; 3]) -> io::Result<i32> {
    let args: Vec<CString> = argv
        .iter()
        .map(|a| CString::new(a.as_bytes()).map_err(|_| err("argument contains NUL")))
        .collect::<io::Result<_>>()?;
    let mut ptrs: Vec<*const libc::c_char> = args.iter().map(|a| a.as_ptr()).collect();
    ptrs.push(std::ptr::null());
    let f = filter(libc::SECCOMP_RET_TRACE, libc::SECCOMP_RET_TRACE | 1);
    let prog = libc::sock_fprog { len: f.len() as u16, filter: f.as_ptr() as *mut _ };
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(io::Error::last_os_error());
    }
    if pid == 0 {
        // Child: only async-signal-safe calls from here on.
        unsafe {
            for (to, &from) in stdio.iter().enumerate() {
                libc::dup2(from, to as i32);
            }
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
            if libc::ptrace(libc::PTRACE_TRACEME, 0, 0, 0) != 0 {
                libc::_exit(126);
            }
            libc::raise(libc::SIGSTOP);
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                || libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &prog) != 0
            {
                libc::_exit(126);
            }
            libc::execvp(ptrs[0], ptrs.as_ptr());
            libc::_exit(127);
        }
    }
    let mut status = 0;
    if unsafe { libc::waitpid(pid, &mut status, 0) } != pid || !libc::WIFSTOPPED(status) {
        return Err(err("cannot trace the command (is ptrace blocked here?)"));
    }
    let opts = libc::PTRACE_O_TRACESECCOMP
        | libc::PTRACE_O_TRACEFORK
        | libc::PTRACE_O_TRACEVFORK
        | libc::PTRACE_O_TRACECLONE
        | libc::PTRACE_O_TRACEEXEC
        | libc::PTRACE_O_EXITKILL;
    if ptrace(libc::PTRACE_SETOPTIONS, pid, opts as usize) != 0 {
        return Err(io::Error::last_os_error());
    }
    ptrace(libc::PTRACE_CONT, pid, 0);
    Ok(pid)
}

fn run_ptrace(root: i32, on: &mut dyn FnMut(Event)) -> io::Result<i32> {
    let mut ctx = Ctx::new();
    let mut code = 1;
    let mut seen: HashSet<i32> = HashSet::from([root]);
    loop {
        let mut status = 0;
        let pid = unsafe { libc::waitpid(-1, &mut status, libc::__WALL) };
        if pid < 0 {
            let e = io::Error::last_os_error();
            match e.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::ECHILD) => {
                    ctx.finish(on);
                    return Ok(code);
                }
                _ => return Err(e),
            }
        }
        if libc::WIFEXITED(status) || libc::WIFSIGNALED(status) {
            seen.remove(&pid);
            ctx.cwd.remove(&pid);
            if pid == root {
                code = if libc::WIFEXITED(status) { libc::WEXITSTATUS(status) } else { 128 + libc::WTERMSIG(status) };
            }
            continue;
        }
        if !libc::WIFSTOPPED(status) {
            continue;
        }
        let new = seen.insert(pid);
        let mut deliver = libc::WSTOPSIG(status);
        let event = status >> 16;
        let mut deferred = None;
        if event == libc::PTRACE_EVENT_SECCOMP {
            let mut msg: libc::c_ulong = 0;
            ptrace(libc::PTRACE_GETEVENTMSG, pid, &mut msg as *mut _ as usize);
            let mut regs: libc::user_regs_struct = unsafe { std::mem::zeroed() };
            if msg == 1 {
                on(Event::Opaque("runs a 32-bit program".into()));
            } else if ptrace(libc::PTRACE_GETREGS, pid, &mut regs as *mut _ as usize) == 0 {
                let args = [regs.rdi, regs.rsi, regs.rdx, regs.r10, regs.r8, regs.r9];
                deferred = handle_syscall(&mut ctx, pid, regs.orig_rax as i64, &args, on);
            } else {
                ctx.incomplete = true;
            }
            ctx.report_incomplete(on);
            deliver = 0;
        } else if event != 0 || (new && deliver == libc::SIGSTOP) {
            deliver = 0;
        }
        if let Some(d) = deferred {
            d.emit(on);
        }
        ptrace(libc::PTRACE_CONT, pid, deliver as usize);
    }
}


#[cfg(test)]
mod tests {
    use super::{Ctx, Event};

    #[test]
    fn missing_exec_and_unreadable_path_make_a_trace_uncacheable() {
        let mut ctx = Ctx::new();
        let mut opaque = 0;
        let mut observe = |event| {
            if matches!(event, Event::Opaque(_)) {
                opaque += 1;
            }
        };
        assert!(ctx.capture_at(std::process::id() as i32, libc::AT_FDCWD as u64, 0).is_none());
        ctx.report_incomplete(&mut observe);
        ctx.report_incomplete(&mut observe);
        ctx.finish(&mut observe);
        assert_eq!(opaque, 2);
    }
}
