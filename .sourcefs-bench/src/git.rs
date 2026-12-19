//! Everything that talks to git: reading the tree, fetching blobs, writing the index.
//! The source repository is only ever read.

use sha1::{Digest, Sha1};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

pub fn err<S: Into<String>>(s: S) -> io::Error {
    io::Error::other(s.into())
}

pub fn hex(b: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = Vec::with_capacity(b.len() * 2);
    for &x in b {
        out.push(HEX[(x >> 4) as usize]);
        out.push(HEX[(x & 0xf) as usize]);
    }
    unsafe { String::from_utf8_unchecked(out) }
}

pub fn parse_oid(s: &[u8]) -> io::Result<[u8; 20]> {
    if s.len() != 40 {
        return Err(err("bad object id"));
    }
    let val = |c: u8| -> io::Result<u8> {
        match c {
            b'0'..=b'9' => Ok(c - b'0'),
            b'a'..=b'f' => Ok(c - b'a' + 10),
            b'A'..=b'F' => Ok(c - b'A' + 10),
            _ => Err(err("bad object id")),
        }
    };
    let mut out = [0u8; 20];
    for i in 0..20 {
        out[i] = (val(s[2 * i])? << 4) | val(s[2 * i + 1])?;
    }
    Ok(out)
}

pub fn git(dir: &Path, args: &[&str]) -> io::Result<Vec<u8>> {
    let o = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()?;
    if !o.status.success() {
        return Err(err(format!("git {}: {}", args.join(" "), String::from_utf8_lossy(&o.stderr).trim())));
    }
    Ok(o.stdout)
}

pub fn git_str(dir: &Path, args: &[&str]) -> io::Result<String> {
    Ok(String::from_utf8_lossy(&git(dir, args)?).trim().to_string())
}

pub struct Entry {
    pub mode: u32,
    pub oid: [u8; 20],
    pub size: u64,
    pub path: Vec<u8>,
}

/// All files, symlinks and submodules of `commit`. Sizes come from the object
/// database, so this needs the blobs to be present but never reads their contents.
pub fn ls_tree(repo: &Path, commit: &str) -> io::Result<Vec<Entry>> {
    let out = git(repo, &["ls-tree", "-r", "-l", "-z", "--full-tree", commit])?;
    let mut v = Vec::with_capacity(out.len() / 80);
    for rec in out.split(|&c| c == 0).filter(|r| !r.is_empty()) {
        let tab = rec.iter().position(|&c| c == b'\t').ok_or_else(|| err("bad ls-tree line"))?;
        let meta = std::str::from_utf8(&rec[..tab]).map_err(|_| err("bad ls-tree line"))?;
        let mut it = meta.split_ascii_whitespace();
        let mode_s = it.next().ok_or_else(|| err("bad ls-tree line"))?;
        let _kind_s = it.next().ok_or_else(|| err("bad ls-tree line"))?;
        let oid_s = it.next().ok_or_else(|| err("bad ls-tree line"))?;
        let size_s = it.next().ok_or_else(|| err("bad ls-tree line"))?;
        if it.next().is_some() {
            return Err(err("bad ls-tree line"));
        }
        v.push(Entry {
            mode: u32::from_str_radix(mode_s, 8).map_err(|_| err("bad mode"))?,
            oid: parse_oid(oid_s.as_bytes())?,
            size: size_s.parse().unwrap_or(0),
            path: rec[tab + 1..].to_vec(),
        });
    }
    Ok(v)
}

/// A long-lived `git cat-file --batch`.
pub struct BlobReader {
    repo: PathBuf,
    proc: Option<(Child, ChildStdin, BufReader<ChildStdout>)>,
    lazy: Option<crate::lazy::Lazy>,
}

impl Drop for BlobReader {
    fn drop(&mut self) {
        self.drop_proc();
    }
}

impl BlobReader {
    /// `repo` is a git directory, or an index file for a workspace fetched on demand
    /// (then `store` is where fetched data is kept).
    pub fn new(repo: PathBuf, store: PathBuf) -> Self {
        let lazy = if repo.is_file() {
            match crate::lazy::Lazy::open(&repo, &store) {
                Ok(l) => Some(l),
                Err(e) => {
                    eprintln!("sourcefs: {e}");
                    None
                }
            }
        } else {
            None
        };
        BlobReader { repo, proc: None, lazy }
    }

    fn ensure(&mut self) -> io::Result<&mut (Child, ChildStdin, BufReader<ChildStdout>)> {
        if self.proc.is_none() {
            let mut c = Command::new("git")
                .arg("-C")
                .arg(&self.repo)
                .args(["cat-file", "--batch"])
                .env_remove("GIT_DIR")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()?;
            let i = c.stdin.take().ok_or_else(|| err("no stdin"))?;
            let o = BufReader::with_capacity(64 * 1024, c.stdout.take().ok_or_else(|| err("no stdout"))?);
            self.proc = Some((c, i, o));
        }
        Ok(self.proc.as_mut().unwrap())
    }

    fn drop_proc(&mut self) {
        if let Some((mut c, _, _)) = self.proc.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    /// Writes blob `oid` to `dest`. On any failure the helper process is dropped,
    /// so a half-read reply can never leak into the next request.
    pub fn fetch(&mut self, oid: &[u8; 20], dest: &Path) -> io::Result<()> {
        if self.repo.is_file() {
            return match &mut self.lazy {
                Some(l) => l.fetch(oid, dest).inspect_err(|_| {
                    let _ = fs::remove_file(dest);
                }),
                None => Err(err("the workspace index could not be read")),
            };
        }
        let r = self.fetch_inner(oid, dest);
        if r.is_err() {
            self.drop_proc();
            let _ = fs::remove_file(dest);
        }
        r
    }

    pub fn fetch_bytes(&mut self, oid: &[u8; 20]) -> io::Result<Vec<u8>> {
        let r = self.fetch_bytes_inner(oid);
        if r.is_err() {
            self.drop_proc();
        }
        r
    }

    fn request_header(&mut self, oid: &[u8; 20]) -> io::Result<u64> {
        let oid_hex = hex(oid);
        let (_, stdin, stdout) = self.ensure()?;
        writeln!(stdin, "{oid_hex}")?;
        stdin.flush()?;
        let mut head = String::new();
        stdout.read_line(&mut head)?;
        let mut it = head.split_ascii_whitespace();
        let _ = it.next();
        let kind = it.next();
        let size_s = it.next();
        if kind != Some("blob") || size_s.is_none() || it.next().is_some() {
            return Err(err(format!("object {oid_hex} unavailable: {}", head.trim())));
        }
        size_s.unwrap().parse().map_err(|_| err("bad size"))
    }

    fn fetch_bytes_inner(&mut self, oid: &[u8; 20]) -> io::Result<Vec<u8>> {
        let size = self.request_header(oid)? as usize;
        let (_, _, stdout) = self.proc.as_mut().unwrap();
        let mut buf = vec![0u8; size];
        stdout.read_exact(&mut buf)?;
        let mut nl = [0u8; 1];
        stdout.read_exact(&mut nl)?;
        Ok(buf)
    }

    fn fetch_inner(&mut self, oid: &[u8; 20], dest: &Path) -> io::Result<()> {
        let size = self.request_header(oid)?;
        let (_, _, stdout) = self.proc.as_mut().unwrap();
        let mut out = fs::File::create(dest)?;
        if io::copy(&mut stdout.by_ref().take(size), &mut out)? != size {
            return Err(err("short read from git"));
        }
        let mut nl = [0u8; 1];
        stdout.read_exact(&mut nl)
    }
}

/// Writes a version 2 index whose stat data matches what the mount reports
/// (size and whole-second mtime). With `core.checkStat=minimal` git then
/// considers every untouched file clean without opening it.
pub fn write_index(dest: &Path, entries: &[Entry], mtime: u32) -> io::Result<()> {
    let mut sorted: Vec<&Entry> = entries.iter().collect();
    sorted.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    let est = 32 + sorted.iter().map(|e| 64 + e.path.len() + 8).sum::<usize>();
    let mut b = Vec::with_capacity(est);
    b.extend_from_slice(b"DIRC");
    b.extend_from_slice(&2u32.to_be_bytes());
    b.extend_from_slice(&(sorted.len() as u32).to_be_bytes());
    for e in sorted {
        let start = b.len();
        let submodule = e.mode == 0o160000;
        let t = if submodule { 0 } else { mtime };
        let size = if submodule { 0 } else { e.size as u32 };
        // ctime, ctime_ns, mtime, mtime_ns, dev, ino, mode, uid, gid, size
        for v in [t, 0, t, 0, 0, 0, e.mode, 0, 0, size] {
            b.extend_from_slice(&v.to_be_bytes());
        }
        b.extend_from_slice(&e.oid);
        b.extend_from_slice(&(e.path.len().min(0xfff) as u16).to_be_bytes());
        b.extend_from_slice(&e.path);
        let pad = 8 - ((b.len() - start) % 8);
        b.resize(b.len() + pad, 0);
    }
    let sum = Sha1::digest(&b);
    b.extend_from_slice(&sum);
    fs::write(dest, b)
}
