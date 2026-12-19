//! Creating, resuming and tearing down mounts.

use crate::fs::{Kind, Node, Saved, SourceFs, State, Tree, XATTR_STATS};
use crate::git::{self, err};
use fuser::{MountOption, Session};
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Serialize, Deserialize)]
struct Config {
    repo: PathBuf,
    #[serde(default)]
    index: bool,
    mountpoint: PathBuf,
    commit: String,
}

fn stats_of(dir: &Path) -> Option<String> {
    let p = CString::new(dir.as_os_str().as_bytes()).ok()?;
    let n = CString::new(XATTR_STATS).ok()?;
    let mut buf = [0u8; 512];
    let len = unsafe { libc::getxattr(p.as_ptr(), n.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
    (len > 0).then(|| String::from_utf8_lossy(&buf[..len as usize]).into_owned())
}

/// Where the store of the mount at `mnt` lives by default.
pub fn store_for(mnt: &Path) -> PathBuf {
    let id = git::hex(&Sha1::digest(mnt.as_os_str().as_bytes()));
    crate::cache::cache_dir().join("mounts").join(&id[..16])
}

pub fn status(dir: &OsStr) -> io::Result<i32> {
    let s = stats_of(Path::new(dir)).ok_or_else(|| err("not a SourceFS mount"))?;
    print!("{s}");
    Ok(0)
}

pub fn umount(dir: &OsStr) -> io::Result<i32> {
    let s = Command::new("fusermount3").arg("-u").arg(dir).status()?;
    Ok(s.code().unwrap_or(1))
}

struct Item<'a> {
    mode: u32,
    oid: [u8; 20],
    size: u64,
    path: &'a [u8],
    target: Option<&'a [u8]>,
}

/// Builds the namespace for `entries`. `link_target` supplies a symlink's target
/// when the entry does not carry one.
fn fill_tree(tree: &mut Tree, mtime: (u64, u32), entries: &[Item], link_target: &mut dyn FnMut(&Item) -> io::Result<Vec<u8>>) -> io::Result<()> {
    tree.nodes.reserve(entries.len() + entries.len() / 8);
    let mut dirs = std::collections::HashMap::<Vec<u8>, u64>::with_capacity(entries.len() / 8);
    let mut prefix = Vec::with_capacity(256);
    for e in entries {
        let mut parent = 1;
        prefix.clear();
        let mut parts = e.path.split(|&c| c == b'/').peekable();
        let mut name: &[u8] = b"";
        while let Some(part) = parts.next() {
            if parts.peek().is_none() {
                name = part;
                break;
            }
            prefix.extend_from_slice(part);
            prefix.push(b'/');
            parent = match dirs.get(&prefix) {
                Some(&i) => i,
                None => {
                    let i = tree.add(parent, part, Node::new(Kind::Dir, 0o755, mtime, parent));
                    dirs.insert(prefix.clone(), i);
                    i
                }
            };
        }
        let node = match e.mode {
            0o160000 => Node::new(Kind::Dir, 0o755, mtime, parent), // submodule: left empty
            0o120000 => {
                let mut n = Node::new(Kind::Symlink, 0o777, mtime, parent);
                n.target = match e.target {
                    Some(t) => t.to_vec(),
                    None => link_target(e)?,
                };
                n.size = n.target.len() as u64;
                n.oid = Some(e.oid);
                n
            }
            m => {
                let mut n = Node::new(Kind::File, (m & 0o777) as u16, mtime, parent);
                n.size = e.size;
                n.oid = Some(e.oid);
                n
            }
        };
        tree.add(parent, name, node);
    }
    Ok(())
}

/// First mount of a workspace index: the namespace only, no file contents.
fn create_index(store: &Path, index: &Path, mnt: &Path) -> io::Result<()> {
    let idx = crate::lazy::read_index(index)?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let mtime = (now.saturating_sub(2), 0);
    fs::create_dir_all(store.join("data"))?;
    fs::write(store.join("checkout-time"), mtime.0.to_string())?;
    let mut tree = Tree::new(mtime);
    let mut sorted: Vec<&crate::lazy::IEntry> = idx.entries.iter().collect();
    sorted.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    let items: Vec<Item> = sorted.iter().map(|e| Item { mode: e.mode, oid: e.oid, size: e.size, path: &e.path, target: e.target.as_deref() }).collect();
    fill_tree(&mut tree, mtime, &items, &mut |_| Err(err("symlink without a target")))?;
    State::new(tree, store.to_path_buf(), true)?;
    let cfg = Config { repo: index.to_path_buf(), index: true, mountpoint: mnt.to_path_buf(), commit: "index".into() };
    fs::write(store.join("config.json"), serde_json::to_vec_pretty(&cfg)?)
}

/// First mount of a revision: build the namespace and a private git directory.
fn create(store: &Path, repo: &Path, mnt: &Path, rev: &str) -> io::Result<()> {
    let commit = git::git_str(repo, &["rev-parse", "--verify", &format!("{rev}^{{commit}}")])?;
    let time: u64 = git::git_str(repo, &["show", "-s", "--format=%ct", &commit])?.parse().unwrap_or(0);
    // git re-reads any file whose mtime is not older than the index ("racy git"),
    // so keep checkout times strictly in the past.
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let time = time.min(now.saturating_sub(2));
    let entries = git::ls_tree(repo, &commit)?;
    fs::create_dir_all(store.join("data"))?;
    let gitdir = store.join("git");
    git::git(store, &["init", "-q", "--bare", "git"])?;
    let mnt_str = mnt.to_str().ok_or_else(|| err("mount point is not valid UTF-8"))?;
    let esc_mnt = mnt_str.replace('\\', "\\\\").replace('"', "\\\"");
    let cfg_text = format!(
        "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = false\n\tworktree = \"{esc_mnt}\"\n\tcheckStat = minimal\n\ttrustctime = false\n\tlogAllRefUpdates = true\n"
    );
    fs::write(gitdir.join("config"), cfg_text)?;
    let absolute = |what: &str| -> io::Result<PathBuf> {
        let p = git::git_str(repo, &["rev-parse", "--git-path", what])?;
        Ok(repo.join(p))
    };
    fs::write(gitdir.join("objects/info/alternates"), format!("{}\n", absolute("objects")?.canonicalize()?.display()))?;
    if let Ok(shallow) = fs::read(absolute("shallow")?) {
        fs::write(gitdir.join("shallow"), shallow)?;
    }
    fs::write(gitdir.join("HEAD"), format!("{commit}\n"))?;
    git::write_index(&gitdir.join("index"), &entries, time as u32)?;

    let mtime = (time, 0);
    let mut tree = Tree::new(mtime);
    let mut blobs = git::BlobReader::new(repo.to_path_buf(), PathBuf::new());
    let items: Vec<Item> = entries.iter().map(|e| Item { mode: e.mode, oid: e.oid, size: e.size, path: &e.path, target: None }).collect();
    fill_tree(&mut tree, mtime, &items, &mut |it| blobs.fetch_bytes(&it.oid))?;
    // The `.git` file that makes git work inside the mount.
    let pointer = format!("gitdir: {}\n", gitdir.display());
    let mut n = Node::new(Kind::File, 0o644, mtime, 1);
    n.size = pointer.len() as u64;
    n.local = true;
    let ino = tree.add(1, b".git", n);
    fs::write(store.join("data").join(ino.to_string()), pointer)?;

    State::new(tree, store.to_path_buf(), true)?;
    let cfg = Config { repo: repo.to_path_buf(), index: false, mountpoint: mnt.to_path_buf(), commit };
    fs::write(store.join("config.json"), serde_json::to_vec_pretty(&cfg)?)
}

/// File data is written straight to `data/<ino>`, so after a kill it can be newer
/// than `meta.bin` + `journal`. Scan `data/` directly (O(materialized files), not O(all files)).
fn reconcile(tree: &mut Tree, data: &Path) -> io::Result<()> {
    let mut on_disk = std::collections::HashSet::new();
    if let Ok(rd) = fs::read_dir(data) {
        for entry in rd.flatten() {
            let fname = entry.file_name();
            let Some(ino) = fname.to_str().and_then(|s| s.parse::<u64>().ok()) else { continue };
            on_disk.insert(ino);
            let Some(n) = tree.nodes.get_mut(&ino) else { continue };
            if n.kind != Kind::File {
                continue;
            }
            let path = entry.path();
            let Ok(m) = entry.metadata() else { continue };
            n.local = true;
            n.size = m.len();
            if let Some(oid) = n.oid {
                if crate::cache::blob_id_bytes(&fs::read(&path)?) != oid {
                    n.oid = None;
                    n.mtime = (m.mtime() as u64, m.mtime_nsec() as u32);
                }
            }
        }
    }
    for (&ino, n) in &tree.nodes {
        if n.kind == Kind::File && n.local && !on_disk.contains(&ino) {
            return Err(err(format!("store is damaged: {} is missing", data.join(ino.to_string()).display())));
        }
    }
    Ok(())
}

fn serve(store: &Path, mnt: &Path) -> io::Result<i32> {
    let lock = File::create(store.join("lock"))?;
    // The previous server may still be saving just after `umount` returned.
    let locked = (0..150).any(|_| {
        let ok = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
        if !ok {
            std::thread::sleep(Duration::from_millis(100));
        }
        ok
    });
    if !locked {
        return Err(err("this store is already mounted"));
    }
    let cfg: Config = serde_json::from_slice(&fs::read(store.join("config.json"))?)?;
    let saved: Saved = bincode::deserialize(&fs::read(store.join("meta.bin"))?).map_err(io::Error::other)?;
    let mut tree = Tree::from(saved);
    let journal = fs::read(store.join("journal")).unwrap_or_default();
    let had_journal = !journal.is_empty();
    if had_journal {
        crate::fs::replay(&mut tree, &journal);
    }
    reconcile(&mut tree, &store.join("data"))?;
    let mut had_dead = false;
    if had_journal {
        for dead in tree.prune() {
            had_dead = true;
            let _ = fs::remove_file(store.join("data").join(dead.to_string()));
        }
    }
    let state = Arc::new(Mutex::new(State::new(tree, store.to_path_buf(), had_journal || had_dead)?));
    let fsys = SourceFs::new(state.clone(), cfg.repo, store.to_path_buf());
    let opts = [MountOption::FSName("sourcefs".into()), MountOption::DefaultPermissions];
    Session::new(fsys, mnt, &opts)?.run()?;
    state.lock().unwrap_or_else(|p| p.into_inner()).save()?;
    Ok(0)
}

pub fn mount(args: &[OsString]) -> io::Result<i32> {
    let mut pos = Vec::new();
    let (mut rev, mut store, mut fg) = (None, None, false);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.to_str() {
            Some("--rev") => rev = it.next().and_then(|v| v.to_str()).map(String::from),
            Some("--store") => store = it.next().map(PathBuf::from),
            Some("--foreground") => fg = true,
            _ => pos.push(PathBuf::from(a)),
        }
    }
    let [repo, mnt] = &pos[..] else { return Err(err("usage: sourcefs mount <git-repo> <dir> [--rev REV] [--store DIR]")) };
    fs::create_dir_all(mnt)?;
    let mnt = mnt.canonicalize()?;
    if stats_of(&mnt).is_some() {
        return Err(err("already mounted"));
    }
    if fs::read_dir(&mnt)?.next().is_some() {
        return Err(err("mount point is not empty"));
    }
    let repo = repo.canonicalize()?;
    let store = store.unwrap_or_else(|| {
        let id = git::hex(&Sha1::digest(mnt.as_os_str().as_bytes()));
        crate::cache::cache_dir().join("mounts").join(&id[..16])
    });
    fs::create_dir_all(&store)?;
    let store = store.canonicalize()?;
    if store.starts_with(&mnt) {
        return Err(err("the store cannot be inside the mount point"));
    }
    if store.join("config.json").exists() {
        let cfg: Config = serde_json::from_slice(&fs::read(store.join("config.json"))?)?;
        if cfg.mountpoint != mnt || cfg.repo != repo {
            return Err(err(format!("store {} belongs to another mount", store.display())));
        }
        if let (Some(r), false) = (&rev, cfg.index) {
            let want = git::git_str(&repo, &["rev-parse", "--verify", &format!("{r}^{{commit}}")])?;
            if want != cfg.commit {
                return Err(err("this store holds a different revision; use `git checkout` inside the mount, or another --store"));
            }
        }
    } else {
        if repo.is_file() {
            create_index(&store, &repo, &mnt)?;
        } else {
            create(&store, &repo, &mnt, rev.as_deref().unwrap_or("HEAD"))?;
        }
    }
    if fg {
        return serve(&store, &mnt);
    }
    let log = File::create(store.join("mount.log"))?;
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.arg("mount").arg(&repo).arg(&mnt).arg("--store").arg(&store).arg("--foreground");
    cmd.stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = cmd.spawn()?;
    loop {
        if stats_of(&mnt).is_some() {
            println!("mounted {} at {}", repo.display(), mnt.display());
            return Ok(0);
        }
        if let Some(s) = child.try_wait()? {
            return Err(err(format!("mount failed ({s}); see {}", store.join("mount.log").display())));
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}
