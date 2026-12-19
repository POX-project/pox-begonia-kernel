//! `SOURCEFS_FAST=1`: record a C compile from the compiler's own dependency file
//! instead of tracing it, so a first build runs at almost native speed.
//!
//! What a dependency file cannot say is which headers were *looked for and not
//! found*. Those are rebuilt from the `-I` path: for every header used, the same
//! name earlier on the search path (or beside the source) must still be absent.
//! Not covered, unlike tracing: `__has_include` of a missing header, a new header
//! appearing beside another header that includes it with quotes, and search
//! directories built into the compiler. That is why this is opt-in.

use std::collections::{BTreeSet, HashMap};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

pub struct Compile {
    pub compiler: PathBuf,
    pub source: PathBuf,
    pub object: PathBuf,
    pub depfile: PathBuf,
    /// `-I`, `-iquote`, `-isystem` and `-idirafter` directories, in search order.
    pub dirs: Vec<PathBuf>,
}

/// `None` for anything but a plain `cc -c x.c -o x.o` with a dependency file;
/// Commands with user-only dependencies (-MMD) are traced as usual.
pub fn parse(argv: &[OsString], cwd: &Path) -> Option<Compile> {
    let name = Path::new(argv.first()?).file_name()?.to_str()?;
    let stem = name.trim_end_matches(|c: char| c.is_ascii_digit() || c == '-' || c == '.');
    if !["gcc", "clang", "cc"].iter().any(|c| stem == *c || stem.ends_with(&format!("-{c}"))) {
        return None;
    }
    let abs = |p: &OsStr| crate::tracer::clean(&cwd.join(p));
    let (mut source, mut object, mut depfile, mut compile, mut deps) = (None, None, None, false, false);
    let mut dirs: [Vec<PathBuf>; 4] = Default::default();
    let mut it = argv[1..].iter();
    while let Some(a) = it.next() {
        let b = a.as_bytes();
        // Extra outputs or hidden inputs.
        let unsafe_prefix: [&[u8]; 9] =
            [b"@", b"-gsplit-dwarf", b"-fprofile", b"-ftest-coverage", b"--coverage", b"-save-temps", b"-fdump", b"-fplugin", b"-specs"];
        if unsafe_prefix.iter().any(|p| b.starts_with(p)) || b == b"-E" || b == b"-S" || b == b"-" {
            return None;
        }
        if b == b"-c" {
            compile = true;
        } else if b == b"-o" {
            object = it.next().map(|v| abs(v));
        } else if b == b"-MF" {
            depfile = it.next().map(|v| abs(v));
        } else if b == b"-MMD" || b.starts_with(b"-Wp,-MMD") {
            // A user-only dependency file silently omits system headers.
            return None;
        } else if b == b"-MD" {
            deps = true;
        } else if let Some(f) = b.strip_prefix(b"-Wp,-MD,") {
            deps = true;
            depfile = Some(abs(OsStr::from_bytes(f)));
        } else if b == b"-include" || b == b"-x" || b == b"-MT" || b == b"-MQ" {
            it.next();
        } else if let Some((slot, flag)) = [&b"-iquote"[..], b"-I", b"-isystem", b"-idirafter"]
            .iter()
            .enumerate()
            .find(|(_, f)| b.starts_with(f))
        {
            let rest = &b[flag.len()..];
            let dir = if rest.is_empty() { it.next().cloned()? } else { OsString::from_vec(rest.to_vec()) };
            dirs[slot].push(abs(&dir));
        } else if !b.starts_with(b"-") && b.ends_with(b".c") && source.replace(abs(a)).is_some() {
            return None;
        }
    }
    if !compile || !deps {
        return None;
    }
    let program = Path::new(&argv[0]);
    let compiler = if argv[0].as_bytes().contains(&b'/') {
        cwd.join(program)
    } else {
        std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(program)).find(|p| p.is_file())?
    };
    Some(Compile { compiler, source: source?, object: object?, depfile: depfile?, dirs: dirs.concat() })
}

/// The prerequisites of the first rule in a make-style dependency file.
pub fn dependencies(text: &[u8], cwd: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut word = Vec::new();
    let mut in_rule = false;
    let mut i = 0;
    while i <= text.len() {
        let c = text.get(i).copied().unwrap_or(b'\n');
        let next = text.get(i + 1).copied();
        match c {
            b'\\' if next == Some(b'\n') => i += 1,
            b'\\' if matches!(next, Some(b' ' | b'#')) => {
                word.push(next.unwrap_or_default());
                i += 1;
            }
            b'$' if next == Some(b'$') => {
                word.push(b'$');
                i += 1;
            }
            b':' if !in_rule && matches!(next, None | Some(b' ' | b'\n' | b'\\')) => {
                word.clear();
                in_rule = true;
            }
            b' ' | b'\t' | b'\n' => {
                if in_rule && !word.is_empty() {
                    out.push(crate::tracer::clean(&cwd.join(OsStr::from_bytes(&word))));
                }
                word.clear();
                if c == b'\n' && in_rule {
                    break;
                }
            }
            _ => word.push(c),
        }
        i += 1;
    }
    out
}

/// A prefix guard explicitly records ENOENT, not any metadata error.
pub fn still_enoent(path: &Path) -> bool {
    fs::symlink_metadata(path).is_err_and(|e| e.raw_os_error() == Some(libc::ENOENT))
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Prefix {
    Directory,
    Missing(PathBuf),
    /// A symlink, non-directory, or a failure other than ENOENT.
    Stop,
}

fn first_missing(
    p: &Path, memo: &mut HashMap<PathBuf, Prefix>, probe: &impl Fn(&Path) -> Prefix,
) -> Prefix {
    if let Some(x) = memo.get(p) {
        return x.clone();
    }
    let state = match p.parent().map(|dir| first_missing(dir, memo, probe)) {
        Some(x @ (Prefix::Stop | Prefix::Missing(_))) => x,
        Some(Prefix::Directory) | None => probe(p),
    };
    memo.insert(p.to_owned(), state.clone());
    state
}

/// Paths that must not exist for the same headers to be picked again.
/// In compact mode, a verified missing ancestor suffices to guard all its
/// descendants. Suspicious or inaccessible ancestors keep the original checks.
pub fn absent(job: &Compile, deps: &[PathBuf], compact: bool) -> (BTreeSet<PathBuf>, BTreeSet<PathBuf>) {
    let mut beside = vec![job.source.parent().unwrap_or(Path::new("/")).to_path_buf()];
    beside.extend(job.dirs.iter().cloned());
    let mut exact = BTreeSet::new();
    let mut prefixes = BTreeSet::new();
    let mut memo = HashMap::new();
    let probe = |path: &Path| match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Prefix::Directory,
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => Prefix::Missing(path.to_owned()),
        _ => Prefix::Stop,
    };
    for d in deps {
        for (k, dir) in job.dirs.iter().enumerate() {
            let Ok(name) = d.strip_prefix(dir) else { continue };
            for earlier in beside.iter().take(k + 1) {
                let candidate = earlier.join(name);
                if candidate == *d {
                    continue;
                }
                if compact {
                    match first_missing(&candidate, &mut memo, &probe) {
                        Prefix::Missing(p) => {
                            prefixes.insert(p);
                            continue;
                        }
                        Prefix::Directory => continue,
                        Prefix::Stop => (),
                    }
                }
                if !candidate.exists() {
                    exact.insert(candidate);
                }
            }
        }
    }
    (exact, prefixes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_guards_stop_at_verified_missing_or_barriers() {
        let mut memo = HashMap::new();
        let probe = |p: &Path| match p.to_str().unwrap() {
            "/" | "/include" => Prefix::Directory,
            "/include/not-there" => Prefix::Missing(p.to_owned()),
            "/include/denied" | "/include/link" | "/include/file" => Prefix::Stop,
            _ => panic!("classifier probed below a barrier"),
        };
        for p in ["h.h", "sys/nested.h"] {
            assert_eq!(first_missing(&Path::new("/include/not-there").join(p), &mut memo, &probe),
                       Prefix::Missing(PathBuf::from("/include/not-there")));
        }
        for p in ["denied/x.h", "link/x.h", "file/x.h"] {
            assert_eq!(first_missing(&Path::new("/include").join(p), &mut memo, &probe),
                       Prefix::Stop);
        }
    }

    #[test]
    fn only_depfiles_with_system_headers_can_use_fast_mode() {
        for (args, eligible) in [
            (&["-MD", "-MF", "a.d"][..], true),
            (&["-Wp,-MD,a.d"][..], true),
            (&["-MMD", "-MF", "a.d"][..], false),
            (&["-Wp,-MMD,a.d"][..], false),
            (&["-MD", "-MF", "a.d", "-MMD"][..], false),
        ] {
            let argv = ["/usr/bin/gcc", "-c", "a.c", "-o", "a.o"]
                .into_iter().chain(args.iter().copied()).map(OsString::from).collect::<Vec<_>>();
            assert_eq!(parse(&argv, Path::new("/project")).is_some(), eligible, "{args:?}");
        }
    }
}
