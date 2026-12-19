//! The lazy filesystem. The namespace lives in memory (and is saved to
//! `meta.bin`); file contents start as git object ids and are copied into
//! `data/<ino>` the first time they are opened or changed.

use crate::git::{self, BlobReader};
use fuser::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const TTL: Duration = Duration::from_secs(60);
pub const XATTR_OID: &str = "user.sourcefs.oid";
pub const XATTR_STATS: &str = "user.sourcefs.stats";

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Dir,
    File,
    Symlink,
    /// Named pipes and sockets are only names here: the kernel serves them itself.
    Fifo,
    Socket,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Node {
    pub kind: Kind,
    pub perm: u16,
    pub size: u64,
    pub mtime: (u64, u32),
    /// Set while the content is still exactly this git blob.
    pub oid: Option<[u8; 20]>,
    /// True once `data/<ino>` holds the content.
    pub local: bool,
    pub target: Vec<u8>,
    /// Directory entries, keyed by raw file name.
    pub children: BTreeMap<Vec<u8>, u64>,
    pub parent: u64,
    pub nlink: u32,
}

impl Node {
    pub fn new(kind: Kind, perm: u16, mtime: (u64, u32), parent: u64) -> Node {
        Node {
            kind,
            perm,
            size: 0,
            mtime,
            oid: None,
            local: false,
            target: Vec::new(),
            children: BTreeMap::new(),
            parent,
            nlink: if kind == Kind::Dir { 2 } else { 1 },
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct Tree {
    pub nodes: HashMap<u64, Node>,
    pub next: u64,
}

impl Tree {
    pub fn new(mtime: (u64, u32)) -> Tree {
        let mut nodes = HashMap::new();
        nodes.insert(1, Node::new(Kind::Dir, 0o755, mtime, 1));
        Tree { nodes, next: 2 }
    }

    pub fn add(&mut self, parent: u64, name: &[u8], node: Node) -> u64 {
        let ino = self.next;
        self.next += 1;
        if node.kind == Kind::Dir {
            self.nodes.get_mut(&parent).unwrap().nlink += 1;
        }
        self.nodes.get_mut(&parent).unwrap().children.insert(name.to_vec(), ino);
        self.nodes.insert(ino, node);
        ino
    }

    /// Drops nodes no longer reachable from the root (deleted before a restart).
    pub fn prune(&mut self) -> Vec<u64> {
        let mut seen = std::collections::HashSet::new();
        let mut todo = vec![1u64];
        while let Some(i) = todo.pop() {
            if seen.insert(i) {
                todo.extend(self.nodes[&i].children.values());
            }
        }
        let dead: Vec<u64> = self.nodes.keys().filter(|k| !seen.contains(k)).copied().collect();
        for d in &dead {
            self.nodes.remove(d);
        }
        dead
    }
}

/// One namespace change. Each is an absolute assignment, so replaying a journal
/// over a snapshot that already contains some of it gives the same result.
#[derive(Serialize, Deserialize)]
enum Op {
    Put(u64, Node),
    Link(u64, Vec<u8>, u64),
    Unlink(u64, Vec<u8>),
    // Keep this variant last: bincode encodes the old variants by index.
    Batch(Vec<Op>),
}

/// Folded into `meta.bin` once it reaches this size.
const JOURNAL_LIMIT: u64 = 16 << 20;

pub struct State {
    pub tree: Tree,
    pub store: PathBuf,
    journal: File,
    journal_len: u64,
}

impl State {
    /// Snapshots `tree` and starts an empty journal.
    pub fn new(tree: Tree, store: PathBuf, save_now: bool) -> io::Result<State> {
        let journal = OpenOptions::new().append(true).create(true).open(store.join("journal"))?;
        let journal_len = journal.metadata().map(|m| m.len()).unwrap_or(0);
        let mut s = State { tree, store, journal, journal_len };
        if save_now {
            s.save()?;
        }
        Ok(s)
    }

    pub fn save(&mut self) -> io::Result<()> {
        let tmp = self.store.join("meta.bin.tmp");
        let f = File::create(&tmp)?;
        let mut w = io::BufWriter::with_capacity(256 * 1024, f);
        // Compact binary: this file is most of a fresh mount's disk use.
        bincode::serialize_into(&mut w, &Saved::from(&self.tree)).map_err(io::Error::other)?;
        let f = w.into_inner().map_err(|e| e.into_error())?;
        f.sync_all()?;
        fs::rename(tmp, self.store.join("meta.bin"))?;
        self.journal.set_len(0)?;
        self.journal_len = 0;
        Ok(())
    }

    pub fn sync(&mut self) -> io::Result<()> {
        self.journal.sync_data()
    }

    fn encode_op(buf: &mut Vec<u8>, op: &Op) {
        if let Ok(payload) = bincode::serialize(op) {
            buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            buf.extend_from_slice(&payload);
        }
    }

    fn write_journal_buf(&mut self, buf: &[u8]) {
        self.journal_len += buf.len() as u64;
        let r = self.journal.write_all(buf);
        let r = r.and_then(|_| if self.journal_len > JOURNAL_LIMIT { self.save() } else { Ok(()) });
        if let Err(e) = r {
            eprintln!("sourcefs: cannot save metadata: {e}");
        }
    }

    /// Length-prefixed binary frame written straight to the kernel, so it survives
    /// this process being killed without JSON overhead.
    fn log(&mut self, op: Op) {
        let mut frame = Vec::with_capacity(128);
        Self::encode_op(&mut frame, &op);
        if !frame.is_empty() {
            self.write_journal_buf(&frame);
        }
    }

    fn log_ops(&mut self, ops: Vec<Op>) {
        self.log(Op::Batch(ops));
    }

    /// Records a node's attributes (not its directory entries).
    fn put(&mut self, ino: u64) {
        if let Some(n) = self.tree.nodes.get(&ino) {
            let node = Node { children: BTreeMap::new(), target: n.target.clone(), oid: n.oid, ..*n };
            self.log(Op::Put(ino, node));
        }
    }

    fn link(&mut self, parent: u64, name: &[u8], ino: u64) {
        self.tree.nodes.get_mut(&parent).unwrap().children.insert(name.to_vec(), ino);
        self.log(Op::Link(parent, name.to_vec(), ino));
    }

    fn unlink(&mut self, parent: u64, name: &[u8]) {
        self.tree.nodes.get_mut(&parent).unwrap().children.remove(name);
        self.log(Op::Unlink(parent, name.to_vec()));
    }
}

/// Applies the binary journal left by the previous mount. A torn last frame is dropped.
pub fn replay(tree: &mut Tree, journal: &[u8]) {
    let mut pos = 0;
    while pos + 4 <= journal.len() {
        let len = u32::from_le_bytes(journal[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 4;
        if pos + len > journal.len() {
            break;
        }
        let slice = &journal[pos..pos + len];
        pos += len;
        match bincode::deserialize::<Op>(slice) {
            Ok(op) => apply_op(tree, op),
            Err(_) => break,
        }
    }
    // A crash can separate a link from the node it names.
    let known: std::collections::HashSet<u64> = tree.nodes.keys().copied().collect();
    for n in tree.nodes.values_mut() {
        n.children.retain(|_, i| known.contains(i));
    }
}

fn apply_op(tree: &mut Tree, op: Op) {
    match op {
        Op::Put(ino, mut node) => {
            if let Some(old) = tree.nodes.remove(&ino) {
                node.children = old.children;
            }
            tree.nodes.insert(ino, node);
            tree.next = tree.next.max(ino + 1);
        }
        Op::Link(parent, name, ino) => {
            if let Some(p) = tree.nodes.get_mut(&parent) {
                p.children.insert(name, ino);
            }
        }
        Op::Unlink(parent, name) => {
            if let Some(p) = tree.nodes.get_mut(&parent) {
                p.children.remove(&name);
            }
        }
        Op::Batch(ops) => {
            for op in ops {
                apply_op(tree, op);
            }
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct Saved {
    next: u64,
    default_mtime: (u64, u32),
    nodes: Vec<(u32, SavedNode)>,
}

#[derive(Serialize, Deserialize)]
enum SavedNode {
    File {
        perm: u16,
        size: u64,
        mtime: Option<(u64, u32)>,
        oid: Option<[u8; 20]>,
        local: bool,
        parent: u32,
        nlink: u32,
    },
    Dir {
        perm: u16,
        mtime: Option<(u64, u32)>,
        parent: u32,
        nlink: u32,
        entries: Vec<(Vec<u8>, u32)>,
    },
    Symlink {
        perm: u16,
        mtime: Option<(u64, u32)>,
        oid: Option<[u8; 20]>,
        target: Vec<u8>,
        parent: u32,
        nlink: u32,
    },
    Special {
        fifo: bool,
        perm: u16,
        mtime: Option<(u64, u32)>,
        parent: u32,
        nlink: u32,
    },
}

impl From<&Tree> for Saved {
    fn from(t: &Tree) -> Saved {
        let default_mtime = t.nodes.get(&1).map(|n| n.mtime).unwrap_or((0, 0));
        let mut nodes = Vec::with_capacity(t.nodes.len());
        for (&i, n) in &t.nodes {
            let mtime = (n.mtime != default_mtime).then_some(n.mtime);
            let sn = match n.kind {
                Kind::File => SavedNode::File {
                    perm: n.perm,
                    size: n.size,
                    mtime,
                    oid: n.oid,
                    local: n.local,
                    parent: n.parent as u32,
                    nlink: n.nlink,
                },
                Kind::Dir => SavedNode::Dir {
                    perm: n.perm,
                    mtime,
                    parent: n.parent as u32,
                    nlink: n.nlink,
                    entries: n.children.iter().map(|(k, &v)| (k.clone(), v as u32)).collect(),
                },
                Kind::Symlink => SavedNode::Symlink {
                    perm: n.perm,
                    mtime,
                    oid: n.oid,
                    target: n.target.clone(),
                    parent: n.parent as u32,
                    nlink: n.nlink,
                },
                Kind::Fifo | Kind::Socket => SavedNode::Special {
                    fifo: n.kind == Kind::Fifo,
                    perm: n.perm,
                    mtime,
                    parent: n.parent as u32,
                    nlink: n.nlink,
                },
            };
            nodes.push((i as u32, sn));
        }
        Saved { next: t.next, default_mtime, nodes }
    }
}

impl From<Saved> for Tree {
    fn from(s: Saved) -> Tree {
        let mut nodes = HashMap::with_capacity(s.nodes.len());
        let dm = s.default_mtime;
        for (i, sn) in s.nodes {
            let node = match sn {
                SavedNode::File { perm, size, mtime, oid, local, parent, nlink } => Node {
                    kind: Kind::File,
                    perm,
                    size,
                    mtime: mtime.unwrap_or(dm),
                    oid,
                    local,
                    target: Vec::new(),
                    children: BTreeMap::new(),
                    parent: parent as u64,
                    nlink,
                },
                SavedNode::Dir { perm, mtime, parent, nlink, entries } => Node {
                    kind: Kind::Dir,
                    perm,
                    size: 0,
                    mtime: mtime.unwrap_or(dm),
                    oid: None,
                    local: false,
                    target: Vec::new(),
                    children: entries.into_iter().map(|(k, v)| (k, v as u64)).collect(),
                    parent: parent as u64,
                    nlink,
                },
                SavedNode::Symlink { perm, mtime, oid, target, parent, nlink } => Node {
                    kind: Kind::Symlink,
                    perm,
                    size: target.len() as u64,
                    mtime: mtime.unwrap_or(dm),
                    oid,
                    local: false,
                    target,
                    children: BTreeMap::new(),
                    parent: parent as u64,
                    nlink,
                },
                SavedNode::Special { fifo, perm, mtime, parent, nlink } => Node {
                    kind: if fifo { Kind::Fifo } else { Kind::Socket },
                    perm,
                    size: 0,
                    mtime: mtime.unwrap_or(dm),
                    oid: None,
                    local: false,
                    target: Vec::new(),
                    children: BTreeMap::new(),
                    parent: parent as u64,
                    nlink,
                },
            };
            nodes.insert(i as u64, node);
        }
        Tree { nodes, next: s.next }
    }
}

type Res<T> = Result<T, i32>;

fn errno(e: io::Error) -> i32 {
    e.raw_os_error().unwrap_or(libc::EIO)
}

fn now() -> (u64, u32) {
    let d = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    (d.as_secs(), d.subsec_nanos())
}

type Listing = Vec<(u64, Kind, OsString)>;

pub struct SourceFs {
    pub state: Arc<Mutex<State>>,
    blobs: BlobReader,
    handles: HashMap<u64, File>,
    dirs: HashMap<u64, Listing>,
    read_buf: Vec<u8>,
    next_fh: u64,
    uid: u32,
    gid: u32,
}

impl SourceFs {
    pub fn new(state: Arc<Mutex<State>>, repo: PathBuf, store: PathBuf) -> SourceFs {
        SourceFs {
            state,
            blobs: BlobReader::new(repo, store),
            handles: HashMap::new(),
            dirs: HashMap::new(),
            read_buf: Vec::new(),
            next_fh: 1,
            uid: unsafe { libc::getuid() },
            gid: unsafe { libc::getgid() },
        }
    }

    fn lock(state: &Arc<Mutex<State>>) -> MutexGuard<'_, State> {
        state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn attr_of(&self, ino: u64, n: &Node) -> FileAttr {
        let t = UNIX_EPOCH + Duration::new(n.mtime.0, n.mtime.1);
        let size = if n.kind == Kind::Dir { 4096 } else { n.size };
        FileAttr {
            ino,
            size,
            blocks: size.div_ceil(512),
            atime: t,
            mtime: t,
            ctime: t,
            crtime: t,
            kind: ftype(n.kind),
            perm: n.perm,
            nlink: n.nlink,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    fn attr(&self, ino: u64) -> Res<FileAttr> {
        let s = Self::lock(&self.state);
        s.tree.nodes.get(&ino).map(|n| self.attr_of(ino, n)).ok_or(libc::ENOENT)
    }

    fn child(&self, parent: u64, name: &OsStr) -> Res<u64> {
        let s = Self::lock(&self.state);
        let p = s.tree.nodes.get(&parent).ok_or(libc::ENOENT)?;
        if p.kind != Kind::Dir {
            return Err(libc::ENOTDIR);
        }
        p.children.get(name.as_bytes()).copied().ok_or(libc::ENOENT)
    }

    fn data_path(s: &State, ino: u64) -> PathBuf {
        s.store.join("data").join(ino.to_string())
    }

    /// Makes `data/<ino>` exist. `truncate` skips fetching content about to be discarded.
    fn materialize(&mut self, ino: u64, truncate: bool) -> Res<PathBuf> {
        let mut s = Self::lock(&self.state);
        let path = Self::data_path(&s, ino);
        let n = s.tree.nodes.get(&ino).ok_or(libc::ENOENT)?;
        if n.local {
            return Ok(path);
        }
        let tmp = path.with_extension("tmp");
        match (&n.oid, truncate) {
            (Some(oid), false) => self.blobs.fetch(oid, &tmp).map_err(|e| {
                eprintln!("sourcefs: {e}");
                libc::EIO
            })?,
            _ => drop(File::create(&tmp).map_err(errno)?),
        }
        fs::rename(&tmp, &path).map_err(errno)?;
        let n = s.tree.nodes.get_mut(&ino).unwrap();
        n.local = true;
        if truncate {
            n.oid = None;
            n.size = 0;
            s.put(ino);
        }
        Ok(path)
    }

    fn open_file(&mut self, ino: u64, flags: i32) -> Res<u64> {
        let trunc = flags & libc::O_TRUNC != 0;
        let path = self.materialize(ino, trunc)?;
        let write = flags & libc::O_ACCMODE != libc::O_RDONLY || trunc;
        // O_APPEND is not passed down: the kernel already sends absolute offsets.
        let f = OpenOptions::new().read(true).write(write).truncate(trunc).open(path).map_err(errno)?;
        if trunc {
            self.modified(ino, Some(0), true);
        }
        let fh = self.next_fh;
        self.next_fh += 1;
        self.handles.insert(fh, f);
        Ok(fh)
    }

    fn modified(&self, ino: u64, size: Option<u64>, force_log: bool) {
        let mut s = Self::lock(&self.state);
        if let Some(n) = s.tree.nodes.get_mut(&ino) {
            let was_clean = n.oid.is_some();
            n.oid = None;
            n.mtime = now();
            if let Some(sz) = size {
                n.size = sz;
            }
            if force_log || was_clean {
                s.put(ino);
            }
        }
    }

    fn make(&mut self, parent: u64, name: &OsStr, node: Node) -> Res<u64> {
        self.make_inner(parent, name, node, false).map(|(ino, _)| ino)
    }

    fn make_inner(&mut self, parent: u64, name: &OsStr, mut node: Node, keep_handle: bool) -> Res<(u64, Option<File>)> {
        if name.len() > 255 {
            return Err(libc::ENAMETOOLONG);
        }
        let mut s = Self::lock(&self.state);
        let p = s.tree.nodes.get(&parent).ok_or(libc::ENOENT)?;
        if p.kind != Kind::Dir {
            return Err(libc::ENOTDIR);
        }
        if p.children.contains_key(name.as_bytes()) {
            return Err(libc::EEXIST);
        }
        node.parent = parent;
        let is_file = node.kind == Kind::File;
        let ino = s.tree.next;
        let handle = if is_file {
            // A stale file from an earlier crash must not become this file's content.
            let f = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(Self::data_path(&s, ino))
                .map_err(errno)?;
            keep_handle.then_some(f)
        } else {
            None
        };
        let node_for_log = Node { children: BTreeMap::new(), target: node.target.clone(), oid: node.oid, ..node };
        s.tree.add(parent, name.as_bytes(), node);
        if let Some(p) = s.tree.nodes.get_mut(&parent) {
            p.mtime = now();
        }
        let p_for_log = s.tree.nodes.get(&parent).map(|p| Node {
            children: BTreeMap::new(),
            target: p.target.clone(),
            oid: p.oid,
            ..*p
        });
        let mut ops = Vec::with_capacity(3);
        ops.push(Op::Put(ino, node_for_log));
        ops.push(Op::Link(parent, name.as_bytes().to_vec(), ino));
        if let Some(pn) = p_for_log {
            ops.push(Op::Put(parent, pn));
        }
        s.log_ops(ops);
        Ok((ino, handle))
    }

    fn remove(&mut self, parent: u64, name: &OsStr, dir: bool) -> Res<()> {
        let ino = self.child(parent, name)?;
        let mut s = Self::lock(&self.state);
        let n = &s.tree.nodes[&ino];
        match (dir, n.kind == Kind::Dir) {
            (true, false) => return Err(libc::ENOTDIR),
            (false, true) => return Err(libc::EISDIR),
            (true, true) if !n.children.is_empty() => return Err(libc::ENOTEMPTY),
            _ => {}
        }
        unlink_node(&mut s, parent, name.as_bytes(), ino);
        Ok(())
    }

    fn do_rename(&mut self, parent: u64, name: &OsStr, np: u64, nn: &OsStr, flags: u32) -> Res<()> {
        if flags & !libc::RENAME_NOREPLACE != 0 {
            return Err(libc::EINVAL);
        }
        if nn.len() > 255 {
            return Err(libc::ENAMETOOLONG);
        }
        let ino = self.child(parent, name)?;
        let mut s = Self::lock(&self.state);
        if s.tree.nodes.get(&np).ok_or(libc::ENOENT)?.kind != Kind::Dir {
            return Err(libc::ENOTDIR);
        }
        let is_dir = s.tree.nodes[&ino].kind == Kind::Dir;
        // A directory cannot move inside itself.
        let mut up = np;
        while is_dir && up != 1 {
            if up == ino {
                return Err(libc::EINVAL);
            }
            up = s.tree.nodes[&up].parent;
        }
        if let Some(&old) = s.tree.nodes[&np].children.get(nn.as_bytes()) {
            if flags & libc::RENAME_NOREPLACE != 0 {
                return Err(libc::EEXIST);
            }
            if old == ino {
                return Ok(());
            }
            let o = &s.tree.nodes[&old];
            match (is_dir, o.kind == Kind::Dir) {
                (true, false) => return Err(libc::ENOTDIR),
                (false, true) => return Err(libc::EISDIR),
                (true, true) if !o.children.is_empty() => return Err(libc::ENOTEMPTY),
                _ => {}
            }
            let old = s.tree.nodes.get_mut(&old).unwrap();
            if old.kind == Kind::Dir {
                old.nlink = 0;
                s.tree.nodes.get_mut(&np).unwrap().nlink -= 1;
            } else {
                old.nlink -= 1;
            }
        }
        let old = s.tree.nodes.get_mut(&np).unwrap().children.insert(nn.as_bytes().to_vec(), ino);
        s.tree.nodes.get_mut(&parent).unwrap().children.remove(name.as_bytes());
        s.tree.nodes.get_mut(&ino).unwrap().parent = np;
        if is_dir {
            s.tree.nodes.get_mut(&parent).unwrap().nlink -= 1;
            s.tree.nodes.get_mut(&np).unwrap().nlink += 1;
        }
        let mtime = now();
        s.tree.nodes.get_mut(&parent).unwrap().mtime = mtime;
        s.tree.nodes.get_mut(&np).unwrap().mtime = mtime;
        let mut ops = vec![
            Op::Link(np, nn.as_bytes().to_vec(), ino),
            Op::Unlink(parent, name.as_bytes().to_vec()),
        ];
        for i in [Some(ino), old, Some(parent), (parent != np).then_some(np)].into_iter().flatten() {
            let old = &s.tree.nodes[&i];
            let n = Node { children: BTreeMap::new(), target: old.target.clone(), ..*old };
            ops.push(Op::Put(i, n));
        }
        s.log_ops(ops);
        Ok(())
    }

    fn stats(s: &State) -> String {
        let (mut files, mut lazy, mut local, mut bytes, mut local_bytes) = (0u64, 0u64, 0u64, 0u64, 0u64);
        for n in s.tree.nodes.values().filter(|n| n.kind == Kind::File && n.nlink > 0) {
            files += 1;
            bytes += n.size;
            if n.local {
                local += 1;
                local_bytes += n.size;
            } else {
                lazy += 1;
            }
        }
        format!("files {files}\nnot fetched {lazy}\non disk {local}\ntotal bytes {bytes}\nbytes on disk {local_bytes}\n")
    }
}

fn ftype(k: Kind) -> FileType {
    match k {
        Kind::Dir => FileType::Directory,
        Kind::File => FileType::RegularFile,
        Kind::Symlink => FileType::Symlink,
        Kind::Fifo => FileType::NamedPipe,
        Kind::Socket => FileType::Socket,
    }
}

fn touch(s: &mut State, ino: u64) {
    if let Some(n) = s.tree.nodes.get_mut(&ino) {
        n.mtime = now();
    }
    s.put(ino);
}

/// Removes a directory entry. The node stays in memory (open handles may still
/// ask about it) and is pruned at the next mount.
fn unlink_node(s: &mut State, parent: u64, name: &[u8], ino: u64) {
    s.unlink(parent, name);
    let n = s.tree.nodes.get_mut(&ino).unwrap();
    if n.kind == Kind::Dir {
        n.nlink = 0;
        s.tree.nodes.get_mut(&parent).unwrap().nlink -= 1;
    } else {
        n.nlink -= 1;
    }
    s.put(ino);
    touch(s, parent);
}

macro_rules! entry {
    ($self:ident, $r:expr, $reply:ident) => {
        match $r.and_then(|i| $self.attr(i)) {
            Ok(a) => $reply.entry(&TTL, &a, 0),
            Err(e) => $reply.error(e),
        }
    };
}

macro_rules! empty {
    ($r:expr, $reply:ident) => {
        match $r {
            Ok(_) => $reply.ok(),
            Err(e) => $reply.error(e),
        }
    };
}

impl Filesystem for SourceFs {
    fn init(&mut self, _r: &Request<'_>, config: &mut KernelConfig) -> Result<(), libc::c_int> {
        let _ = config.add_capabilities(
            fuser::consts::FUSE_ATOMIC_O_TRUNC
                | fuser::consts::FUSE_ASYNC_READ
                | fuser::consts::FUSE_BIG_WRITES
                | fuser::consts::FUSE_PARALLEL_DIROPS
                | fuser::consts::FUSE_DO_READDIRPLUS
                | fuser::consts::FUSE_READDIRPLUS_AUTO,
        );
        let _ = config.set_max_write(1024 * 1024);
        Ok(())
    }

    fn destroy(&mut self) {
        let _ = Self::lock(&self.state).save();
    }

    fn lookup(&mut self, _r: &Request, parent: u64, name: &OsStr, reply: ReplyEntry) {
        entry!(self, self.child(parent, name), reply)
    }

    fn getattr(&mut self, _r: &Request, ino: u64, _fh: Option<u64>, reply: ReplyAttr) {
        match self.attr(ino) {
            Ok(a) => reply.attr(&TTL, &a),
            Err(e) => reply.error(e),
        }
    }

    fn setattr(
        &mut self,
        _r: &Request,
        ino: u64,
        mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        fh: Option<u64>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<u32>,
        reply: ReplyAttr,
    ) {
        let r = (|| -> Res<FileAttr> {
            if let Some(sz) = size {
                let path = self.materialize(ino, sz == 0)?;
                match fh.and_then(|h| self.handles.get(&h)) {
                    Some(f) if f.set_len(sz).is_ok() => {}
                    _ => OpenOptions::new().write(true).open(path).and_then(|f| f.set_len(sz)).map_err(errno)?,
                }
                self.modified(ino, Some(sz), true);
            }
            {
                let mut s = Self::lock(&self.state);
                let n = s.tree.nodes.get_mut(&ino).ok_or(libc::ENOENT)?;
                if let Some(m) = mode {
                    n.perm = (m & 0o7777) as u16;
                }
                match mtime {
                    Some(TimeOrNow::Now) => n.mtime = now(),
                    Some(TimeOrNow::SpecificTime(t)) => {
                        let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
                        n.mtime = (d.as_secs(), d.subsec_nanos());
                    }
                    None => {}
                }
                s.put(ino);
            }
            self.attr(ino)
        })();
        match r {
            Ok(a) => reply.attr(&TTL, &a),
            Err(e) => reply.error(e),
        }
    }

    fn readlink(&mut self, _r: &Request, ino: u64, reply: ReplyData) {
        match Self::lock(&self.state).tree.nodes.get(&ino) {
            Some(n) if n.kind == Kind::Symlink => reply.data(&n.target),
            _ => reply.error(libc::EINVAL),
        }
    }

    fn mknod(&mut self, _r: &Request, parent: u64, name: &OsStr, mode: u32, umask: u32, _rdev: u32, reply: ReplyEntry) {
        let kind = match mode & libc::S_IFMT {
            libc::S_IFREG => Kind::File,
            libc::S_IFIFO => Kind::Fifo,
            libc::S_IFSOCK => Kind::Socket,
            _ => return reply.error(libc::EPERM),
        };
        let mut n = Node::new(kind, (mode & !umask & 0o7777) as u16, now(), parent);
        n.local = kind == Kind::File;
        entry!(self, self.make(parent, name, n), reply)
    }

    fn mkdir(&mut self, _r: &Request, parent: u64, name: &OsStr, mode: u32, umask: u32, reply: ReplyEntry) {
        let n = Node::new(Kind::Dir, (mode & !umask & 0o7777) as u16, now(), parent);
        entry!(self, self.make(parent, name, n), reply)
    }

    fn symlink(&mut self, _r: &Request, parent: u64, name: &OsStr, target: &Path, reply: ReplyEntry) {
        let mut n = Node::new(Kind::Symlink, 0o777, now(), parent);
        n.target = target.as_os_str().as_bytes().to_vec();
        n.size = n.target.len() as u64;
        entry!(self, self.make(parent, name, n), reply)
    }

    fn link(&mut self, _r: &Request, ino: u64, np: u64, nn: &OsStr, reply: ReplyEntry) {
        let r = (|| -> Res<u64> {
            let mut s = Self::lock(&self.state);
            if s.tree.nodes.get(&ino).map(|n| n.kind) != Some(Kind::File) {
                return Err(libc::EPERM);
            }
            let p = s.tree.nodes.get_mut(&np).ok_or(libc::ENOENT)?;
            if p.children.contains_key(nn.as_bytes()) {
                return Err(libc::EEXIST);
            }
            s.tree.nodes.get_mut(&ino).unwrap().nlink += 1;
            s.put(ino);
            s.link(np, nn.as_bytes(), ino);
            touch(&mut s, np);
            Ok(ino)
        })();
        entry!(self, r, reply)
    }

    fn unlink(&mut self, _r: &Request, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        empty!(self.remove(parent, name, false), reply)
    }

    fn rmdir(&mut self, _r: &Request, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        empty!(self.remove(parent, name, true), reply)
    }

    fn rename(&mut self, _r: &Request, parent: u64, name: &OsStr, np: u64, nn: &OsStr, flags: u32, reply: ReplyEmpty) {
        empty!(self.do_rename(parent, name, np, nn, flags), reply)
    }

    fn open(&mut self, _r: &Request, ino: u64, flags: i32, reply: ReplyOpen) {
        match self.open_file(ino, flags) {
            Ok(fh) => reply.opened(fh, fuser::consts::FOPEN_KEEP_CACHE),
            Err(e) => reply.error(e),
        }
    }

    fn create(&mut self, _r: &Request, parent: u64, name: &OsStr, mode: u32, umask: u32, _flags: i32, reply: ReplyCreate) {
        let mut n = Node::new(Kind::File, (mode & !umask & 0o7777) as u16, now(), parent);
        n.local = true;
        let r = self.make_inner(parent, name, n, true).and_then(|(ino, f)| {
            let fh = self.next_fh;
            self.next_fh += 1;
            self.handles.insert(fh, f.ok_or(libc::EIO)?);
            Ok((self.attr(ino)?, fh))
        });
        match r {
            Ok((a, fh)) => reply.created(&TTL, &a, 0, fh, fuser::consts::FOPEN_KEEP_CACHE),
            Err(e) => reply.error(e),
        }
    }

    fn read(&mut self, _r: &Request, _ino: u64, fh: u64, offset: i64, size: u32, _fl: i32, _lock: Option<u64>, reply: ReplyData) {
        let Some(f) = self.handles.get(&fh) else { return reply.error(libc::EBADF) };
        let need = size as usize;
        if self.read_buf.len() < need {
            self.read_buf.resize(need, 0);
        }
        let buf = &mut self.read_buf[..need];
        let mut got = 0;
        while got < buf.len() {
            match f.read_at(&mut buf[got..], offset as u64 + got as u64) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(e) => return reply.error(errno(e)),
            }
        }
        reply.data(&buf[..got])
    }

    fn write(
        &mut self,
        _r: &Request,
        ino: u64,
        fh: u64,
        offset: i64,
        data: &[u8],
        _wf: u32,
        _flags: i32,
        _lock: Option<u64>,
        reply: ReplyWrite,
    ) {
        let Some(f) = self.handles.get(&fh) else { return reply.error(libc::EBADF) };
        if let Err(e) = f.write_all_at(data, offset as u64) {
            return reply.error(errno(e));
        }
        let end = offset as u64 + data.len() as u64;
        {
            let mut s = Self::lock(&self.state);
            if let Some(n) = s.tree.nodes.get_mut(&ino) {
                let was_clean = n.oid.is_some();
                n.oid = None;
                n.mtime = now();
                if end > n.size {
                    n.size = end;
                }
                if was_clean {
                    s.put(ino);
                }
            }
        }
        reply.written(data.len() as u32)
    }

    fn flush(&mut self, _r: &Request, _ino: u64, _fh: u64, _lock: u64, reply: ReplyEmpty) {
        reply.ok()
    }

    fn fsync(&mut self, _r: &Request, _ino: u64, fh: u64, _datasync: bool, reply: ReplyEmpty) {
        let r = match self.handles.get(&fh) {
            Some(f) => f.sync_all().and_then(|_| Self::lock(&self.state).sync()).map_err(errno),
            None => Err(libc::EBADF),
        };
        empty!(r, reply)
    }

    fn release(&mut self, _r: &Request, _ino: u64, fh: u64, _fl: i32, _lock: Option<u64>, _flush: bool, reply: ReplyEmpty) {
        self.handles.remove(&fh);
        reply.ok()
    }

    fn opendir(&mut self, _r: &Request, ino: u64, _flags: i32, reply: ReplyOpen) {
        // Snapshot, so entries deleted while listing (rm -rf) do not shift offsets.
        let s = Self::lock(&self.state);
        let Some(n) = s.tree.nodes.get(&ino) else { return reply.error(libc::ENOENT) };
        let mut list: Listing = Vec::with_capacity(n.children.len() + 2);
        list.push((ino, Kind::Dir, ".".into()));
        list.push((n.parent, Kind::Dir, "..".into()));
        list.extend(n.children.iter().map(|(name, &i)| (i, s.tree.nodes[&i].kind, OsString::from_vec(name.clone()))));
        drop(s);
        let fh = self.next_fh;
        self.next_fh += 1;
        self.dirs.insert(fh, list);
        reply.opened(fh, fuser::consts::FOPEN_KEEP_CACHE | fuser::consts::FOPEN_CACHE_DIR)
    }

    fn readdir(&mut self, _r: &Request, _ino: u64, fh: u64, offset: i64, mut reply: ReplyDirectory) {
        let Some(list) = self.dirs.get(&fh) else { return reply.error(libc::EBADF) };
        for (i, (child, kind, name)) in list.iter().enumerate().skip(offset as usize) {
            if reply.add(*child, i as i64 + 1, ftype(*kind), name) {
                break;
            }
        }
        reply.ok()
    }

    fn readdirplus(&mut self, _r: &Request, _ino: u64, fh: u64, offset: i64, mut reply: ReplyDirectoryPlus) {
        let Some(list) = self.dirs.get(&fh) else { return reply.error(libc::EBADF) };
        let s = Self::lock(&self.state);
        for (i, (child, _kind, name)) in list.iter().enumerate().skip(offset as usize) {
            let Some(n) = s.tree.nodes.get(child) else { continue };
            let attr = self.attr_of(*child, n);
            if reply.add(*child, i as i64 + 1, name, &TTL, &attr, 0) {
                break;
            }
        }
        reply.ok()
    }

    fn releasedir(&mut self, _r: &Request, _ino: u64, fh: u64, _flags: i32, reply: ReplyEmpty) {
        self.dirs.remove(&fh);
        reply.ok()
    }

    fn statfs(&mut self, _r: &Request, _ino: u64, reply: ReplyStatfs) {
        let s = Self::lock(&self.state);
        let c = std::ffi::CString::new(s.store.as_os_str().as_bytes()).unwrap_or_default();
        let mut v: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c.as_ptr(), &mut v) } != 0 {
            return reply.error(libc::EIO);
        }
        reply.statfs(v.f_blocks, v.f_bfree, v.f_bavail, v.f_files, v.f_ffree, v.f_bsize as u32, 255, v.f_frsize as u32)
    }

    fn getxattr(&mut self, _r: &Request, ino: u64, name: &OsStr, size: u32, reply: ReplyXattr) {
        let s = Self::lock(&self.state);
        let val = if name == XATTR_OID {
            s.tree.nodes.get(&ino).and_then(|n| n.oid.map(|o| git::hex(&o)))
        } else if name == XATTR_STATS && ino == 1 {
            Some(Self::stats(&s))
        } else {
            None
        };
        match val {
            None => reply.error(libc::ENODATA),
            Some(v) if size == 0 => reply.size(v.len() as u32),
            Some(v) if v.len() > size as usize => reply.error(libc::ERANGE),
            Some(v) => reply.data(v.as_bytes()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn complete_rename_frame_replaces_directory_and_torn_frame_preserves_original() {
        fn tree() -> Tree {
            let mut tree = Tree::new((0, 0));
            let a = tree.add(1, b"a", Node::new(Kind::Dir, 0o755, (0, 0), 1));
            let b = tree.add(1, b"b", Node::new(Kind::Dir, 0o755, (0, 0), 1));
            tree.add(a, b"src", Node::new(Kind::Dir, 0o755, (0, 0), a));
            tree.add(b, b"dst", Node::new(Kind::Dir, 0o755, (0, 0), b));
            tree
        }
        let tmp = std::env::temp_dir().join(format!("sourcefs-rename-{}-{:?}", std::process::id(), now()));
        fs::create_dir(&tmp).unwrap();
        let state = Arc::new(Mutex::new(State::new(tree(), tmp.clone(), false).unwrap()));
        let mut source = SourceFs::new(state, tmp.clone(), tmp.clone());
        source.do_rename(2, OsStr::new("src"), 3, OsStr::new("dst"), 0).unwrap();
        let journal = fs::read(tmp.join("journal")).unwrap();
        drop(source);
        fs::remove_dir_all(tmp).unwrap();

        let mut after = tree();
        replay(&mut after, &journal);
        assert_eq!(after.nodes[&2].children.get(&b"src"[..]), None);
        assert_eq!(after.nodes[&3].children.get(&b"dst"[..]), Some(&4));
        assert_eq!(after.nodes[&4].parent, 3);
        assert_eq!(after.nodes[&2].nlink, 2);
        assert_eq!(after.nodes[&3].nlink, 3);
        assert_eq!(after.nodes[&5].nlink, 0);

        for cut in 0..journal.len() {
            let mut before = tree();
            replay(&mut before, &journal[..cut]);
            assert_eq!(before.nodes[&2].children.get(&b"src"[..]), Some(&4));
            assert_eq!(before.nodes[&3].children.get(&b"dst"[..]), Some(&5));
            assert_eq!(before.nodes[&4].parent, 2);
            assert_eq!(before.nodes[&5].nlink, 2);
        }
    }
}
