//! A workspace made of many git projects whose files are fetched only when read.
//!
//! An index file lists every path with its mode, blob id and size, and which project
//! (git URL + commit) owns it. A mount built from the index holds no file contents;
//! reading a file fetches that blob (and its neighbours, in one request) from the
//! project's git host, so a machine only stores what a build actually touches.
//!
//! Index format, one record per line, fields separated by tabs:
//!   `SFSIDX\t1`
//!   `P\t<id>\t<url>\t<commit>\t<path of the project in the workspace>`
//!   `F\t<octal mode>\t<blob id>\t<size>\t<project id>\t<path>`
//!   `S\t<blob id>\t<project id>\t<path>\t<link target>`

use crate::git::{self, err, BlobReader};
use sha1::{Digest, Sha1};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io::{self, BufRead, BufWriter, Write};
use std::path::{Path, PathBuf};

#[allow(dead_code)]
pub struct Project {
    pub url: String,
    pub commit: String,
    pub path: String,
}

pub struct IEntry {
    projected: bool,
    pub mode: u32,
    pub oid: [u8; 20],
    pub size: u64,
    pub proj: u32,
    pub path: Vec<u8>,
    /// Link target for symlinks.
    pub target: Option<Vec<u8>>,
}

pub struct Index {
    pub projects: Vec<Project>,
    pub entries: Vec<IEntry>,
}

fn clean(field: &[u8]) -> io::Result<&[u8]> {
    if field.iter().any(|&c| c == b'\t' || c == b'\n') {
        return Err(err(format!("path with a tab or newline is not supported: {}", String::from_utf8_lossy(field))));
    }
    Ok(field)
}

fn valid_path(path: &[u8]) -> bool {
    !path.contains(&0) && !path.contains(&b'\r')
        && path.split(|&c| c == b'/').all(|part| !matches!(part, b"" | b"." | b".." | b".git"))
}

pub fn read_index(p: &Path) -> io::Result<Index> {
    let f = io::BufReader::with_capacity(1 << 20, fs::File::open(p)?);
    parse_index(p, f)
}

fn parse_index(p: &Path, f: impl BufRead) -> io::Result<Index> {
    let mut lines = f.split(b'\n');
    let v2 = match lines.next().transpose()?.as_deref() {
        Some(b"SFSIDX\t1") => false,
        Some(b"SFSIDX\t2") => true,
        _ => return Err(err(format!("{}: expected SFSIDX version 1 or 2", p.display()))),
    };
    let mut projections = Vec::new();
    let mut roots = HashSet::new();
    let (mut projects, mut entries) = (Vec::new(), Vec::new());
    for (n, line) in lines.enumerate() {
        let line = line?;
        let bad = || err(format!("{}: bad record on line {}", p.display(), n + 2));
        let f: Vec<&[u8]> = line.split(|&c| c == b'\t').collect();
        let text = |i: usize| std::str::from_utf8(f.get(i).copied().unwrap_or(b"")).map_err(|_| bad());
        match f.first().copied() {
            Some(b"P") if f.len() == 5 => {
                if text(1)?.parse::<usize>().map_err(|_| bad())? != projects.len() {
                    return Err(bad());
                }
                let path = text(4)?.trim_end_matches('/');
                let url = text(2)?;
                if url.trim().is_empty() || url.starts_with('-') || url.contains(['\0', '\r'])
                    || (path != "." && !valid_path(path.as_bytes())) || !roots.insert(path.to_owned())
                {
                    return Err(bad());
                }
                git::parse_oid(f[3]).map_err(|_| bad())?;
                projects.push(Project { url: url.into(), commit: text(3)?.into(), path: path.into() });
            }
            Some(b"F") if f.len() == 6 => entries.push(IEntry {
                projected: false,
                mode: u32::from_str_radix(text(1)?, 8).map_err(|_| bad())?,
                oid: git::parse_oid(f[2])?,
                size: text(3)?.parse().map_err(|_| bad())?,
                proj: text(4)?.parse().map_err(|_| bad())?,
                path: f[5].to_vec(),
                target: None,
            }),
            Some(b"S") if f.len() == 5 => {
                if f[4].is_empty() || f[4].contains(&0) {
                    return Err(bad());
                }
                let t = f[4].to_vec();
                entries.push(IEntry {
                    projected: false,
                    mode: 0o120000,
                    oid: git::parse_oid(f[1])?,
                    size: t.len() as u64,
                    proj: text(2)?.parse().map_err(|_| bad())?,
                    path: f[3].to_vec(),
                    target: Some(t),
                })
            }
            Some(b"C" | b"L") if v2 && f.len() == 4 => {
                let plain = |path: &[u8]| valid_path(path)
                    && !path.split(|&c| c == b'/').any(|s| s == b".repo")
                    && !path.iter().any(|c| b"*?[]".contains(c));
                if !plain(f[2]) || !plain(f[3]) {
                    return Err(bad());
                }
                projections.push((f[0] == b"C", text(1)?.parse::<u32>().map_err(|_| bad())?, f[2].to_vec(), f[3].to_vec()));
            }
            _ if line.is_empty() => {}
            _ => return Err(bad()),
        }
    }
    if !projections.is_empty() {
        // A project rooted at "." owns the entire workspace.
        if roots.contains(".") {
            return Err(err("projection destination is inside the workspace root project"));
        }
        let originals: BTreeMap<(u32, &[u8]), &IEntry> =
            entries.iter().map(|e| ((e.proj, e.path.as_slice()), e)).collect();
        let mut projected = Vec::with_capacity(projections.len());
        for (copy, proj, src, path) in projections {
            let project = projects.get(proj as usize).ok_or_else(|| err("projection names an unknown project"))?;
            let mut full = Vec::new();
            if project.path != "." {
                full.extend(project.path.as_bytes());
                full.push(b'/');
            }
            full.extend(src);
            // Projections must not silently add untracked files to a different checkout.
            if path.iter().enumerate().any(|(i, &c)| c == b'/' &&
                std::str::from_utf8(&path[..i]).is_ok_and(|s| roots.contains(s))) {
                return Err(err("projection destination is inside a project"));
            }
            let original = originals.get(&(proj, full.as_slice()));
            let (mode, oid, size, target) = if copy {
                let e = original.filter(|e| matches!(e.mode, 0o100644 | 0o100755))
                    .ok_or_else(|| err("copyfile source must be a tracked regular file"))?;
                // Android Repo's copyfile preserves execute bits but clears
                // the write bits on the copied destination.
                (e.mode & !0o222, e.oid, e.size, None)
            } else {
                let prefix = [&full[..], b"/"].concat();
                let directory = originals.range((proj, prefix.as_slice())..).next()
                    .is_some_and(|(&(owner, candidate), _)| owner == proj && candidate.starts_with(&prefix));
                if !original.is_some_and(|e| matches!(e.mode, 0o100644 | 0o100755)) && !directory {
                    return Err(err("linkfile source must be a tracked regular file or directory"));
                }
                let dirs: Vec<_> = path.split(|&c| c == b'/').collect();
                let parent = &dirs[..dirs.len() - 1];
                let source: Vec<_> = full.split(|&c| c == b'/').collect();
                let common = parent.iter().zip(&source).take_while(|(a, b)| a == b).count();
                let mut target = b"../".repeat(parent.len() - common);
                target.extend(source[common..].join(&b'/'));
                if target.is_empty() {
                    target.push(b'.');
                } else if target.ends_with(b"/") {
                    target.pop();
                }
                let mut hash = Sha1::new();
                hash.update(format!("blob {}\0", target.len()));
                hash.update(&target);
                (0o120000, hash.finalize().into(), target.len() as u64, Some(target))
            };
            projected.push(IEntry { projected: true, mode, oid, size, proj, path, target });
        }
        entries.extend(projected);
    }
    let mut names = HashSet::with_capacity(entries.len());
    for e in &entries {
        let project = projects.get(e.proj as usize).ok_or_else(|| err("index names an unknown project"))?;
        let root = project.path.as_bytes();
        let valid_mode = if e.projected {
            matches!(e.mode, 0o100444 | 0o100555 | 0o120000)
        } else {
            matches!(e.mode, 0o100644 | 0o100755 | 0o120000)
        };
        if !valid_mode || !valid_path(&e.path)
            || (!e.projected && root != b"." && !e.path.strip_prefix(root).is_some_and(|s| s.starts_with(b"/")))
            || !names.insert(e.path.as_slice())
        {
            return Err(err(format!("invalid or duplicate index entry: {}", String::from_utf8_lossy(&e.path))));
        }
    }
    // Check all ancestors after insertion: the index need not be sorted.
    for root in &roots {
        if names.contains(root.as_bytes()) {
            return Err(err(format!("index file conflicts with project: {root}")));
        }
    }
    for path in names.iter().copied().chain(roots.iter().map(String::as_bytes)) {
        if path.iter().enumerate().any(|(i, &c)| c == b'/' && names.contains(&path[..i])) {
            return Err(err(format!("index file conflicts with directory: {}", String::from_utf8_lossy(path))));
        }
    }
    Ok(Index { projects, entries })
}

/// `sourcefs index <workspace dir> <projects file> <index file>`
/// The projects file has one `path<TAB>url<TAB>commit` per line. The generator reads
/// each project's objects from `<workspace>/<path>`, which must hold the full data
/// (it runs where the code is already synced, e.g. in CI); clients never need it.
pub fn generate(args: &[OsString]) -> io::Result<i32> {
    let [root, list, out] = args else { return Err(err("usage: sourcefs index <workspace dir> <projects file> <index file>")) };
    let root = Path::new(root).canonicalize()?;
    let out = Path::new(out);
    if out.exists() && out.canonicalize()? == Path::new(list).canonicalize()? {
        return Err(err("output must differ from projects file"));
    }
    let tmp = out.with_file_name(format!(".sourcefs-index-{}.tmp", std::process::id()));
    let file = fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    let result = (|| {
        generate_into(&root, Path::new(list), BufWriter::new(file))?;
        let idx = read_index(&tmp)?;
        fs::rename(&tmp, out)?;
        println!("indexed {} projects, {} files", idx.projects.len(), idx.entries.len());
        Ok(0)
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

fn generate_into(root: &Path, list: &Path, mut w: impl Write) -> io::Result<()> {
    let rows = fs::read_to_string(list)?;
    let rows: Vec<Vec<&str>> = rows.lines().filter(|l| !l.trim().is_empty()).map(|l| l.split('\t').collect()).collect();
    let (directives, projects): (Vec<_>, Vec<_>) = rows.iter().partition(|row| row.len() == 4);
    writeln!(w, "SFSIDX\t{}", if directives.is_empty() { 1 } else { 2 })?;
    let mut ids = HashMap::new();
    for (id, r) in projects.iter().enumerate() {
        let [path, url, commit] = r[..] else { return Err(err(format!("projects file line {}: want path<TAB>url<TAB>commit", id + 1))) };
        let path = path.trim_end_matches('/');
        if path != "." && !valid_path(path.as_bytes()) {
            return Err(err(format!("invalid project path: {path}")));
        }
        ids.insert(path, id);
        let dir = root.join(path).canonicalize()?;
        if !dir.is_dir() || !dir.starts_with(root) || !git::git_str(&dir, &["rev-parse", "--show-prefix"])?.is_empty() {
            return Err(err(format!("not a project root in the workspace: {path}")));
        }
        let commit = git::git_str(&dir, &["rev-parse", "--verify", "--end-of-options", &format!("{commit}^{{commit}}")])?;
        git::parse_oid(commit.as_bytes())?;
        writeln!(w, "P\t{id}\t{url}\t{commit}\t{path}")?;
        let mut blobs = BlobReader::new(dir.clone(), PathBuf::new());
        let prefix = if path == "." { String::new() } else { format!("{}/", path.trim_end_matches('/')) };
        for e in git::ls_tree(&dir, &commit)? {
            let full = [prefix.as_bytes(), &e.path].concat();
            clean(&full)?;
            match e.mode {
                0o160000 => {} // submodule: left out, like an empty directory
                0o120000 => {
                    let t = blobs.fetch_bytes(&e.oid)?;
                    write!(w, "S\t{}\t{id}\t", git::hex(&e.oid))?;
                    w.write_all(&full)?;
                    w.write_all(b"\t")?;
                    w.write_all(clean(&t)?)?;
                    w.write_all(b"\n")?;
                }
                m => {
                    write!(w, "F\t{:o}\t{}\t{}\t{id}\t", m, git::hex(&e.oid), e.size)?;
                    w.write_all(&full)?;
                    w.write_all(b"\n")?;
                }
            }
        }
    }
    for r in directives {
        let [kind @ ("C" | "L"), project, src, dest] = r[..] else {
            return Err(err("invalid projection record"));
        };
        let id = ids.get(project).ok_or_else(|| err("projection names an unknown project"))?;
        writeln!(w, "{kind}\t{id}\t{src}\t{dest}")?;
    }
    w.flush()
}

/// Fetches blobs on demand. Each request is one `git fetch` into a scratch
/// repository whose contents are moved into place, so nothing is stored twice.
pub struct Lazy {
    dir: PathBuf,
    projects: Vec<Project>,
    entries: Vec<IEntry>,
    owner: HashMap<[u8; 20], usize>,
    budget: u64,
    serial: u64,
}

impl Lazy {
    pub fn open(index: &Path, store: &Path) -> io::Result<Lazy> {
        let idx = read_index(index)?;
        let mut entries = idx.entries;
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        let mut owner = HashMap::with_capacity(entries.len());
        for (i, e) in entries.iter().enumerate() {
            if e.mode != 0o120000 {
                owner.entry(e.oid).or_insert(i);
            }
        }
        let dir = store.join("lazy");
        fs::create_dir_all(dir.join("tmp"))?;
        let mb: u64 = std::env::var("SOURCEFS_PREFETCH_MB").ok().and_then(|v| v.parse().ok()).unwrap_or(32);
        Ok(Lazy { dir, projects: idx.projects, entries, owner, budget: mb.saturating_mul(1 << 20), serial: 0 })
    }

    fn cached(&self, oid: &[u8; 20]) -> PathBuf {
        let h = git::hex(oid);
        self.dir.join(&h[..2]).join(&h[2..])
    }

    /// Moves blob `oid` to `dest`, fetching it first if no one has asked for it yet.
    pub fn fetch(&mut self, oid: &[u8; 20], dest: &Path) -> io::Result<()> {
        let cache = self.cached(oid);
        if !cache.exists() {
            self.download(oid)?;
        }
        match fs::rename(&cache, dest) {
            Ok(()) => Ok(()),
            // Two files with the same content: the first took the cached copy.
            Err(_) if !cache.exists() => {
                self.download(oid)?;
                fs::rename(&cache, dest)
            }
            Err(e) => Err(e),
        }
    }

    /// The blob and its neighbours in the same project, up to the prefetch budget.
    fn batch(&self, oid: &[u8; 20]) -> (usize, Vec<[u8; 20]>) {
        self.batch_with(oid, |oid| self.cached(oid).exists())
    }

    fn batch_with(&self, oid: &[u8; 20], is_cached: impl Fn(&[u8; 20]) -> bool) -> (usize, Vec<[u8; 20]>) {
        const MAX_OBJECTS: usize = 4000;
        const MAX_NEIGHBORS: usize = 8192;
        let at = self.owner[oid];
        let proj = self.entries[at].proj;
        let mut want = vec![*oid];
        let mut seen = HashSet::from([*oid]);
        let mut bytes = self.entries[at].size;
        let mut inspected = 0;
        let mut take = |i: usize| -> bool {
            if inspected >= MAX_NEIGHBORS || want.len() >= MAX_OBJECTS {
                return false;
            }
            inspected += 1;
            let e = &self.entries[i];
            if e.proj != proj {
                return false;
            }
            if e.mode == 0o120000 || seen.contains(&e.oid) {
                return true;
            }
            if is_cached(&e.oid) {
                seen.insert(e.oid);
                return true;
            }
            if e.size > self.budget.saturating_sub(bytes) {
                return false;
            }
            bytes += e.size;
            want.push(e.oid);
            seen.insert(e.oid);
            true
        };
        let mut right = at.checked_add(1).filter(|i| *i < self.entries.len());
        let mut left = at.checked_sub(1);
        while left.is_some() || right.is_some() {
            right = right.filter(|&i| take(i))
                .and_then(|i| i.checked_add(1)).filter(|i| *i < self.entries.len());
            left = left.filter(|&i| take(i)).and_then(|i| i.checked_sub(1));
        }
        (at, want)
    }

    fn download(&mut self, oid: &[u8; 20]) -> io::Result<()> {
        if !self.owner.contains_key(oid) {
            return Err(err(format!("object {} is not in the index", git::hex(oid))));
        }
        let (at, want) = self.batch(oid);
        let url = self.projects[self.entries[at].proj as usize].url.clone();
        self.serial += 1;
        let scratch = self.dir.join("tmp").join(format!("{}-{}", std::process::id(), self.serial));
        let _ = fs::remove_dir_all(&scratch);
        let result = (|| -> io::Result<()> {
            git::git(&self.dir.join("tmp"), &["init", "-q", "--bare", scratch.to_str().ok_or_else(|| err("bad path"))?])?;
            let mut args = vec!["-c", "protocol.version=2", "fetch", "-q", "--no-tags", "--no-write-fetch-head", "--no-auto-gc", &url];
            let hexes: Vec<String> = want.iter().map(|o| git::hex(o)).collect();
            args.extend(hexes.iter().map(|s| s.as_str()));
            let mut last = Ok(Vec::new());
            for attempt in 0..3 {
                last = git::git(&scratch, &args);
                if last.is_ok() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(500 << attempt));
            }
            last?;
            let mut reader = BlobReader::new(scratch.clone(), PathBuf::new());
            for o in &want {
                let p = self.cached(o);
                if let Some(d) = p.parent() {
                    fs::create_dir_all(d)?;
                }
                let tmp = p.with_extension("part");
                reader.fetch(o, &tmp)?;
                fs::rename(tmp, p)?;
            }
            Ok(())
        })();
        let _ = fs::remove_dir_all(&scratch);
        result
    }
}


/// `sourcefs attach <mount dir> <project path>`: gives one project of an index mount a
/// working git directory. Only commits and trees are downloaded (file contents stay
/// on the host and arrive when git needs them), and the index is written from the
/// workspace index, so `git status` is instant and `git diff`/`commit` work.
pub fn attach(args: &[OsString]) -> io::Result<i32> {
    let [mnt, path] = args else { return Err(err("usage: sourcefs attach <mount dir> <project path>")) };
    let mnt = Path::new(mnt).canonicalize()?;
    let path = path.to_str().ok_or_else(|| err("bad project path"))?.trim_end_matches('/').to_string();
    let store = crate::mount::store_for(&mnt);
    let cfg: serde_json::Value = serde_json::from_slice(&fs::read(store.join("config.json"))?)?;
    if cfg["index"] != true || cfg["mountpoint"].as_str() != mnt.to_str() {
        return Err(err("this is not an index mount"));
    }
    let index = PathBuf::from(cfg["repo"].as_str().ok_or_else(|| err("this is not an index mount"))?);
    let idx = read_index(&index)?;
    let (id, proj) = idx.projects.iter().enumerate().find(|(_, p)| p.path == path).ok_or_else(|| err(format!("no project at {path}")))?;
    let time: u32 = fs::read_to_string(store.join("checkout-time")).ok().and_then(|t| t.trim().parse().ok()).unwrap_or(0);
    let gitdir = store.join("git").join(id.to_string());
    let work = mnt.join(&path);
    if work.canonicalize()? != work || !work.is_dir() {
        return Err(err("invalid project directory"));
    }
    match fs::symlink_metadata(work.join(".git")) {
        Ok(_) => return Err(err("project already has a .git checkout")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    fs::create_dir_all(store.join("git"))?;
    git::git(&store, &["init", "-q", "--bare", gitdir.to_str().ok_or_else(|| err("bad path"))?])?;
    let esc = work.to_str().ok_or_else(|| err("bad path"))?.replace('\\', "\\\\").replace('"', "\\\"");
    fs::write(
        gitdir.join("config"),
        format!(
            "[core]\n\trepositoryformatversion = 1\n\tfilemode = true\n\tbare = false\n\tworktree = \"{esc}\"\n\tcheckStat = minimal\n\ttrustctime = false\n[extensions]\n\tpartialClone = origin\n[remote \"origin\"]\n\turl = \"{}\"\n\tpromisor = true\n\tpartialclonefilter = blob:none\n",
            proj.url.replace('\\', "\\\\").replace('"', "\\\"")
        ),
    )?;
    git::git(&gitdir, &["-c", "protocol.version=2", "fetch", "-q", "--no-tags", "--depth=1", "--filter=blob:none", "origin", &proj.commit])?;
    fs::write(gitdir.join("HEAD"), format!("{}\n", proj.commit))?;
    let prefix = if path == "." { String::new() } else { format!("{path}/") };
    let entries: Vec<git::Entry> = idx
        .entries
        .iter()
        .filter(|e| !e.projected && e.proj as usize == id)
        .filter_map(|e| Some(git::Entry { mode: e.mode, oid: e.oid, size: e.size, path: e.path.strip_prefix(prefix.as_bytes())?.to_vec() }))
        .collect();
    git::write_index(&gitdir.join("index"), &entries, time)?;
    let mut marker = fs::OpenOptions::new().write(true).create_new(true).open(work.join(".git"))?;
    writeln!(marker, "gitdir: {}", gitdir.display())?;
    println!("attached {path}: {} files, commit {}", entries.len(), &proj.commit[..proj.commit.len().min(12)]);
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prefetch_fixture(spec: &[(u32, u32, u64, u32)], anchor: u32, budget: u64) -> Lazy {
        let entries: Vec<_> = spec.iter().map(|&(id, proj, size, mode)| IEntry {
            projected: false,
            mode, oid: prefetch_oid(id), size, proj, path: Vec::new(), target: None,
        }).collect();
        let at = entries.iter().position(|e| e.oid == prefetch_oid(anchor)).unwrap();
        Lazy {
            dir: PathBuf::new(), projects: Vec::new(), entries,
            owner: HashMap::from([(prefetch_oid(anchor), at)]), budget, serial: 0,
        }
    }

    fn prefetch_oid(id: u32) -> [u8; 20] {
        let mut oid = [0; 20];
        oid[..4].copy_from_slice(&id.to_be_bytes());
        oid
    }

    #[test]
    fn prefetch_respects_project_byte_and_object_budgets() {
        let file = 0o100644;
        let lazy = prefetch_fixture(&[
            (1, 0, 1, file), (2, 1, 2, file), (3, 1, 5, file), (3, 1, 5, file),
            (2, 1, 2, file), (4, 1, 10, 0o120000), (5, 1, 4, file), (6, 1, 1, file),
        ], 3, 8);
        assert_eq!(lazy.batch_with(&prefetch_oid(3), |_| false),
                   (2, vec![prefetch_oid(3), prefetch_oid(2)]));
        let lazy = prefetch_fixture(&[(1, 0, 1, file), (2, 1, 5, file), (3, 2, 1, file)], 2, 1);
        assert_eq!(lazy.batch_with(&prefetch_oid(2), |_| false).1, vec![prefetch_oid(2)]);
        let spec: Vec<_> = (1..5000).map(|id| (id, 0, 1, file)).collect();
        let lazy = prefetch_fixture(&spec, 1, u64::MAX);
        assert_eq!(lazy.batch_with(&prefetch_oid(1), |_| false).1.len(), 4000);
    }

    #[test]
    fn prefetch_stops_after_bounded_cached_neighbors() {
        let file = 0o100644;
        let spec: Vec<_> = (1..10000).map(|id| (id, 0, 1, file)).collect();
        let lazy = prefetch_fixture(&spec, 1, u64::MAX);
        let inspected = std::cell::Cell::new(0);
        let (_, want) = lazy.batch_with(&prefetch_oid(1), |oid| {
            inspected.set(inspected.get() + 1);
            oid != &prefetch_oid(9999)
        });
        assert_eq!(inspected.get(), 8192);
        assert_eq!(want, vec![prefetch_oid(1)]);
    }

    const ID: &str = "1111111111111111111111111111111111111111";

    fn parse(text: &str) -> io::Result<Index> {
        parse_index(Path::new("test.idx"), text.as_bytes())
    }

    #[test]
    fn projects_resolve_copy_and_link_without_touching_host_paths() {
        let base = format!("SFSIDX\t2\nP\t0\tlocal\t{ID}\tapp\nF\t100755\t{ID}\t12\t0\tapp/bin/tool\nS\t{ID}\t0\tapp/unsafe-link\toutside\n");
        let parsed = parse(&format!("{base}C\t0\tbin/tool\ttool\nL\t0\tbin\texports/bin\n")).unwrap();
        let copy = &parsed.entries[2];
        assert!(copy.projected);
        assert_eq!((copy.mode, copy.oid, copy.size), (0o100555, git::parse_oid(ID.as_bytes()).unwrap(), 12));
        assert_eq!(parsed.entries[3].target.as_deref(), Some(b"../app/bin".as_slice()));
        for bad in [
            "C\t0\tunsafe-link\tout\n", "L\t0\tunsafe-link\tout\n", "L\t0\tbin\t../out\n",
            "L\t0\tmissing\tout\n", "C\t0\tbin/tool\tapp/new\n", "L\t0\tbin\tapp\n",
            "L\t0\tbin\t.repo/out\n", "C\t0\tbin/*\ttool\n",
        ] {
            assert!(parse(&format!("{base}{bad}")).is_err(), "{bad}");
        }
    }

    #[test]
    fn rejects_projections_into_any_workspace_with_a_root_project() {
        let base = format!("SFSIDX\t2\nP\t0\tlocal\t{ID}\t.\nP\t1\tlocal\t{ID}\tapp\nF\t100755\t{ID}\t12\t0\ttop\nF\t100755\t{ID}\t12\t1\tapp/tool\n");
        assert!(parse(&base).is_ok());
        assert!(parse(&format!("{base}C\t0\ttop\tcopy\n")).is_err());
        assert!(parse(&format!("{base}L\t1\ttool\tlink\n")).is_err());
    }

    #[test]
    fn version_and_project_metadata_are_required() {
        for header in ["", "SFSIDX\t3\n", "SFSIDX\t1\textra\n"] {
            assert!(parse(header).is_err());
        }
        let valid = format!("SFSIDX\t1\nP\t0\tlocal\t{ID}\t.\nF\t100755\t{ID}\t12\t0\tbin/tool\n");
        assert_eq!(parse(&valid).unwrap().entries.len(), 1);
        assert!(parse(&valid.replacen(ID, "HEAD", 1)).is_err());
        assert!(parse(&valid.replace("100755", "040000")).is_err());
        assert!(parse(&valid.replace("\t0\tbin", "\t1\tbin")).is_err());
        assert!(parse(&valid.replace("local", "")).is_err());
    }

    #[test]
    fn project_paths_are_relative_and_unambiguous() {
        let base = format!("SFSIDX\t1\nP\t0\tlocal\t{ID}\tapp\n");
        let entry = format!("F\t100644\t{ID}\t12\t0\tapp/src/lib.rs\n");
        let valid = format!("{base}{entry}");
        assert!(parse(&valid).is_ok());
        for path in ["app", "other/x", "app//x", "app/../x", "app/.git/x", "/app/x", "app/x\0"] {
            assert!(parse(&valid.replace("app/src/lib.rs", path)).is_err(), "{path}");
        }
        assert!(parse(&format!("{valid}{entry}")).is_err());
        assert!(parse(&format!("{valid}P\t1\tlocal\t{ID}\tapp/\n")).is_err());
        let link = format!("S\t{ID}\t0\tapp/src\tlib\n");
        assert!(parse(&format!("{base}{link}")).is_ok());
        assert!(parse(&format!("{valid}{link}")).is_err());
        assert!(parse(&format!("{base}{link}{entry}")).is_err());
    }
}
