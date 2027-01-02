//! Recipe sources (hgl-ai#636): pinned archives (`[[source]]`) that steps read offline.
//! Before the first step, the build stages each source a planned step needs, in a
//! fresh run directory:
//! 1. The archive comes from a download child, or from this host's archive cache. The
//!    supervisor reads it through a handle, following no link, and copies it into the
//!    run directory. It checks the SHA-256 on the way. A mismatch stops the build
//!    before anything parses the archive.
//! 2. A list child, the same `tar` without network, lists the archive. Its stdout alone
//!    is the listing: cap writes messages of its own to stderr. The supervisor refuses it before extraction for entry types other than file, directory, link
//!    and hard link, for names that are absolute or climb with `..`, for a link line
//!    whose name and target cannot be told apart, and when the archive exceeds
//!    [`LIMITS`]. Entries count the parent directories tar creates for a name the
//!    archive does not list. So extraction is bounded.
//! 3. An extract child unpacks it, without network. The supervisor walks the tree
//!    through handles. It refuses anything but directories, regular files and links,
//!    and a file hard-linked outside the tree. It also refuses a link that does not
//!    resolve to an entry of the tree, following the tree's own links, with a file
//!    where a directory is needed. Every component must be an entry, byte for byte: a
//!    spelling the walk did not see (another case or Unicode form on APFS) fails
//!    closed. A refused tree of any depth is removed with its run directory.
//! 4. The supervisor moves the tree through directory handles into its store.
//!
//! Two stores:
//! - [`Store::Shared`], a profiled macOS builder's fetch cache `sources/`. Only that
//!   move writes it, and steps read it read-only under their profile. An entry there
//!   is complete and checked, and later builds use it without fetching. A race keeps
//!   the first tree.
//! - [`Store::PerBuild`], this host's unconfined modes. A step can write anything the
//!   builder can, so no extracted tree is shared. The verified archive is cached and
//!   checked again on every use (a modified one is fetched again). Each build extracts
//!   a fresh tree into a directory it [claims](claim) in its build directory, with its
//!   run directories, so the move stays on one filesystem. Its name follows from the
//!   digest, as a compiler cache keys on the path. The claim lasts as long as the
//!   build; a later build removes the directories of builds that ended.
//!
//! On a profiled macOS builder, the children run under the fetch profile with only
//! their run directory, which is also their work root: not the checkout. The
//! download alone has network ([`crate::cache::source_launch`]).

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command;

use super::fetch::Runs;
use super::{Cancel, StepRun};
use crate::recipe::{Source, source_var};

/// The largest archive staged.
pub(crate) const ARCHIVE_BYTES: u64 = 1 << 30;
/// The bounds of an extracted tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Limits {
    /// Entries, the parent directories tar creates included.
    pub entries: usize,
    /// Expanded bytes.
    pub bytes: u64,
    /// Path components.
    pub depth: usize,
}

/// The bounds of every staged tree.
pub(crate) const LIMITS: Limits = Limits {
    entries: 200_000,
    bytes: 4 << 30,
    depth: 32,
};
/// The longest listing read. The runner keeps 64 MiB of a child's output, so a
/// listing it cut short is refused here.
const LISTING_BYTES: u64 = 32 << 20;
/// The file in the run directory that takes the list child's stdout, and nothing else.
const LISTING_FILE: &str = "listing";
/// The most bytes of a refused listing line that the error quotes.
const QUOTED_BYTES: usize = 160;
/// The most links followed resolving one link's target, as the kernel's limit.
const LINK_HOPS: usize = 40;

/// The children of a source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    /// With network: writes the run directory's `archive`.
    Download,
    /// Without network: lists `archive`.
    List,
    /// Without network: unpacks `archive` into the run directory's `tree/`.
    Extract,
}

/// Runs a source child, as [`run_child`] does: its command, its log, its run directory and
/// its phase.
pub(crate) type Runner<'a> = dyn FnMut(&Command, &Path, &Path, Phase) -> StepRun + 'a;

/// Run a source child. The log gets all that it and cap write, but for the stdout of
/// [`Phase::List`], which goes to the run directory's [`LISTING_FILE`].
pub(super) fn run_child(
    launch: super::launch::Launch,
    cmd: &Command,
    spec: crate::cap::CapSpec,
    (log, run): (&Path, &Path),
    phase: Phase,
    cancel: &Cancel,
) -> StepRun {
    match phase {
        Phase::List => launch.run_split(cmd, spec, &run.join(LISTING_FILE), log, cancel),
        Phase::Download | Phase::Extract => launch.run_piped(cmd, spec, log, cancel),
    }
}

/// How the children are made, and the bounds of what they extract.
pub(crate) struct Tools {
    pub curl: PathBuf,
    pub tar: PathBuf,
    /// Under the fetch profile: the fetch environment ([`crate::cache::fetch_env::base`])
    /// and its CA bundle, as the other fetch children get.
    pub profiled: bool,
    /// [`LIMITS`], or smaller in tests.
    pub limits: Limits,
}

impl Tools {
    fn vars(&self, run: &Path) -> Vec<(&'static str, std::ffi::OsString)> {
        let mut v = if self.profiled {
            crate::cache::fetch_env::base(run)
        } else {
            vec![
                ("HOME", run.join("home").into_os_string()),
                ("TMPDIR", run.as_os_str().to_owned()),
            ]
        };
        // The listing's format is parsed: no locale changes it.
        v.push(("LC_ALL", "C".into()));
        v
    }

    pub(crate) fn download(&self, s: &Source, run: &Path) -> Command {
        let mut vars = self.vars(run);
        if self.profiled {
            // LibreSSL, which reads the granted bundle, not Secure Transport's trust daemon.
            vars.push(("CURL_SSL_BACKEND", "openssl".into()));
        }
        let mut cmd = crate::cache::fetch_env::command(&self.curl, run, &vars);
        // -q first: no .curlrc. Redirects stay on https:.
        cmd.args([
            "-q",
            "--fail",
            "--silent",
            "--show-error",
            "--location",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--tlsv1.2",
            "--retry",
            "2",
            "--connect-timeout",
            "30",
            "--max-filesize",
            &ARCHIVE_BYTES.to_string(),
        ]);
        if self.profiled {
            cmd.arg("--cacert")
                .arg(crate::cache::fetch_env::ca_bundle());
        }
        cmd.arg("--output").arg(run.join("archive")).arg(&s.url);
        cmd
    }

    pub(crate) fn list(&self, run: &Path) -> Command {
        let mut cmd = crate::cache::fetch_env::command(&self.tar, run, &self.vars(run));
        cmd.args(["-t", "-v", "-f"]).arg(run.join("archive"));
        cmd
    }

    pub(crate) fn extract(&self, run: &Path) -> Command {
        let mut cmd = crate::cache::fetch_env::command(&self.tar, run, &self.vars(run));
        cmd.args(["-x", "--no-same-owner", "-f"])
            .arg(run.join("archive"))
            .arg("-C")
            .arg(run.join("tree"));
        cmd
    }
}

/// Where staged sources live.
pub(crate) enum Store<'a> {
    /// Extracted trees no step can write, shared by every build (`sources/<sha256>`).
    Shared(&'a Path),
    /// Verified archives in `archives` (each checked again on use), and this build's own
    /// extraction directory `out`, which the caller made empty.
    PerBuild { archives: &'a Path, out: &'a Path },
}

type Fd = std::os::fd::OwnedFd;

const DIR: rustix::fs::OFlags = rustix::fs::OFlags::DIRECTORY
    .union(rustix::fs::OFlags::NOFOLLOW)
    .union(rustix::fs::OFlags::CLOEXEC);

fn open_dir(path: &Path) -> Result<Fd, String> {
    rustix::fs::openat(rustix::fs::CWD, path, DIR, rustix::fs::Mode::empty())
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// Open the legacy doubled archive cache (`<sources>/sources/archives`) beside
/// `archives` (`<sources>/archives`), if present as real directories, without
/// following links or creating anything (hgl-ai#1963).
fn open_legacy_archives(archives: &Path) -> Option<Fd> {
    if archives.file_name() != Some(std::ffi::OsStr::new("archives")) {
        return None;
    }
    let sources = open_dir(archives.parent()?).ok()?;
    let nested = rustix::fs::openat(&sources, "sources", DIR, rustix::fs::Mode::empty()).ok()?;
    rustix::fs::openat(&nested, "archives", DIR, rustix::fs::Mode::empty()).ok()
}

/// The file type of `name` in `dir`, not following a link; `None` when absent.
fn kind(dir: &Fd, name: &str) -> Result<Option<rustix::fs::FileType>, String> {
    use rustix::fs::{AtFlags, FileType, statat};
    match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => Ok(Some(FileType::from_raw_mode(st.st_mode))),
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(e) => Err(format!("{name}: {e}")),
    }
}

fn is_dir(dir: &Fd, name: &str) -> Result<bool, String> {
    Ok(kind(dir, name)? == Some(rustix::fs::FileType::Directory))
}

/// Open `name` in `dir` for reading: a regular file, no link, at most `limit` bytes.
pub(super) fn open_regular(
    dir: &Fd,
    name: &str,
    limit: u64,
    what: &str,
) -> Result<std::fs::File, String> {
    use rustix::fs::{FileType, Mode, OFlags, fstat, openat};
    let fd = openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| format!("{what}: {e}"))?;
    let st = fstat(&fd).map_err(|e| format!("{what}: {e}"))?;
    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
        return Err(format!("{what} is not a regular file"));
    }
    if st.st_size as u64 > limit {
        return Err(format!("{what} is larger than {limit} bytes"));
    }
    Ok(std::fs::File::from(fd))
}

/// Copy `name` in `from` to `to/archive` (fresh, before its child starts), and check
/// that its SHA-256 is `want`. Opens no link and reads no more than [`ARCHIVE_BYTES`].
fn copy_checked(from: &Fd, name: &str, to: &Path, want: &str, what: &str) -> Result<(), String> {
    use rustix::fs::{Mode, OFlags, openat};
    use sha2::Digest as _;
    let input = open_regular(from, name, ARCHIVE_BYTES, what)?;
    let dst_dir = open_dir(to)?;
    let out = openat(
        &dst_dir,
        "archive",
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )
    .map_err(|e| format!("copying {what}: {e}"))?;
    let mut input = input.take(ARCHIVE_BYTES + 1);
    let mut output = std::fs::File::from(out);
    let mut hash = sha2::Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    let mut total = 0u64;
    loop {
        let n = input
            .read(&mut buf)
            .map_err(|e| format!("reading {what}: {e}"))?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > ARCHIVE_BYTES {
            return Err(format!("{what} is larger than {ARCHIVE_BYTES} bytes"));
        }
        hash.update(&buf[..n]);
        output
            .write_all(&buf[..n])
            .map_err(|e| format!("copying {what}: {e}"))?;
    }
    let got = hex::encode(hash.finalize());
    if got != want {
        return Err(format!(
            "sha256 {got} of {what} does not match the recipe's {want}"
        ));
    }
    Ok(())
}

/// Check `tar -tv` output (bsdtar's or GNU tar's columns) before extraction.
pub(crate) fn check_listing(text: &str, limits: &Limits) -> Result<(), String> {
    // Every path extraction creates: the names and their parents.
    let mut paths = std::collections::HashSet::new();
    let mut bytes = 0u64;
    for (i, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let bad = |why: &str| {
            Err(format!(
                "the archive's listing, line {}: {why}: \"{}\"",
                i + 1,
                crate::redact::single_line(line, QUOTED_BYTES)
            ))
        };
        let spans = leading_fields(line, 8);
        let t: Vec<&str> = spans.iter().map(|&(a, b)| &line[a..b]).collect();
        // GNU: mode owner/group size date time name; bsdtar: mode links owner group
        // size month day year-or-time name.
        let (size, name_at) = match t.get(1) {
            Some(owner) if owner.contains('/') => (t.get(2), 5),
            Some(_) => (t.get(4), 8),
            None => return bad("not a listing line"),
        };
        let mode = t[0];
        if mode.len() != 10 || t.len() < name_at {
            return bad("not a listing line");
        }
        if !matches!(mode.as_bytes()[0], b'-' | b'd' | b'l' | b'h') {
            return bad("an entry that is not a file, directory or link");
        }
        let Some(size) = size.and_then(|s| s.parse::<u64>().ok()) else {
            return bad("no size");
        };
        // Both tars print one space after the time, then the name exactly (escaped,
        // in the C locale): no whitespace in it is collapsed (hgl-ai#863 review 5914).
        let text = match line[spans[name_at - 1].1..].strip_prefix(' ') {
            Some(text) if !text.is_empty() => text,
            _ => return bad("not a listing line"),
        };
        // Only a link's line shows a target, after its one separator. A second one
        // leaves the name ambiguous; an ordinary name is taken whole.
        let sep = match mode.as_bytes()[0] {
            b'l' => Some(" -> "),
            b'h' => Some(" link to "),
            _ => None,
        };
        let name = match sep.map(|sep| (sep, text.split_once(sep))) {
            None => text,
            Some((sep, Some((name, target)))) if !target.contains(sep) => name,
            Some((sep, _)) => {
                return bad(&format!("a link line without exactly one {:?}", sep.trim()));
            }
        };
        if name.starts_with('/') || name.split('/').any(|c| c == "..") {
            return bad("a name outside the tree");
        }
        let parts: Vec<&str> = name
            .split('/')
            .filter(|c| !c.is_empty() && *c != ".")
            .collect();
        if parts.len() > limits.depth {
            return bad(&format!("deeper than {}", limits.depth));
        }
        // The entry, and each parent tar creates for it when the archive lists none.
        for k in 1..=parts.len() {
            if paths.insert(parts[..k].join("/")) && paths.len() > limits.entries {
                return bad(&format!(
                    "more than {} entries, with the parents tar creates",
                    limits.entries
                ));
            }
        }
        bytes = bytes.saturating_add(size);
        if bytes > limits.bytes {
            return bad(&format!("more than {} bytes", limits.bytes));
        }
    }
    Ok(())
}

/// The byte spans of the first `n` whitespace-separated fields of `line`.
fn leading_fields(line: &str, n: usize) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut start = None;
    for (i, c) in line.char_indices() {
        match (c.is_ascii_whitespace(), start) {
            (false, None) => start = Some(i),
            (true, Some(s)) => {
                spans.push((s, i));
                start = None;
                if spans.len() == n {
                    return spans;
                }
            }
            _ => {}
        }
    }
    if let Some(s) = start {
        spans.push((s, line.len()));
    }
    spans.truncate(n);
    spans
}

/// What a tree entry is, by its path relative to the tree.
enum Entry {
    Dir,
    File,
    Link(String),
}

/// Check that the extracted tree `run/tree` stays inside itself (step 3 above). Reads
/// through handles only and follows no link.
fn contained(run: &Path, limits: &Limits) -> Result<(), String> {
    use rustix::fs::{Mode, openat};
    let dir = open_dir(run)?;
    let tree =
        openat(&dir, "tree", DIR, Mode::empty()).map_err(|e| format!("the extracted tree: {e}"))?;
    let mut walked = Walk::default();
    walk(&tree, &mut Vec::new(), &mut walked, limits)?;
    if let Some(path) = walked
        .inodes
        .values()
        .find(|(nlink, seen, _)| nlink > seen)
        .map(|(_, _, path)| path)
    {
        return Err(format!(
            "the extracted {path} has a hard link outside the tree"
        ));
    }
    for (path, entry) in &walked.entries {
        if let Entry::Link(target) = entry {
            let mut at: Vec<String> = path.split('/').map(String::from).collect();
            at.pop();
            resolve(&walked.entries, at, target)
                .map_err(|why| format!("the extracted link {path} {why}"))?;
        }
    }
    Ok(())
}

#[derive(Default)]
struct Walk {
    entries: std::collections::BTreeMap<String, Entry>,
    /// (device, inode) to (link count, links seen, first path).
    inodes: std::collections::BTreeMap<(u64, u64), (u64, u64, String)>,
    bytes: u64,
}

fn walk(dir: &Fd, at: &mut Vec<String>, w: &mut Walk, limits: &Limits) -> Result<(), String> {
    use rustix::fs::{AtFlags, FileType, Mode, openat, readlinkat, statat};
    let mut names = Vec::new();
    for e in rustix::fs::Dir::read_from(dir).map_err(|e| format!("reading the tree: {e}"))? {
        let e = e.map_err(|e| format!("reading the tree: {e}"))?;
        let n = e.file_name();
        if n != c"." && n != c".." {
            names.push(n.to_owned());
        }
    }
    for n in names {
        let name = n
            .to_str()
            .map_err(|_| "the extracted tree has a name that is not UTF-8".to_string())?
            .to_owned();
        at.push(name);
        let path = at.join("/");
        if at.len() > limits.depth {
            return Err(format!(
                "the extracted tree is deeper than {}",
                limits.depth
            ));
        }
        if w.entries.len() >= limits.entries {
            return Err(format!(
                "the extracted tree has more than {} entries",
                limits.entries
            ));
        }
        let st = statat(dir, n.as_c_str(), AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|e| format!("{path}: {e}"))?;
        match FileType::from_raw_mode(st.st_mode) {
            FileType::Directory => {
                w.entries.insert(path.clone(), Entry::Dir);
                let sub = openat(dir, n.as_c_str(), DIR, Mode::empty())
                    .map_err(|e| format!("{path}: {e}"))?;
                walk(&sub, at, w, limits)?;
            }
            FileType::RegularFile => {
                let seen = w
                    .inodes
                    .entry((st.st_dev as u64, st.st_ino as u64))
                    .or_insert_with(|| (st.st_nlink as u64, 0, path.clone()));
                seen.1 += 1;
                if seen.1 == 1 {
                    w.bytes = w.bytes.saturating_add(st.st_size as u64);
                    if w.bytes > limits.bytes {
                        return Err(format!(
                            "the extracted tree has more than {} bytes",
                            limits.bytes
                        ));
                    }
                }
                w.entries.insert(path, Entry::File);
            }
            FileType::Symlink => {
                let target = readlinkat(dir, n.as_c_str(), Vec::new())
                    .map_err(|e| format!("{path}: {e}"))?;
                let target = target
                    .to_str()
                    .map_err(|_| format!("the extracted link {path} is not UTF-8"))?
                    .to_owned();
                w.entries.insert(path, Entry::Link(target));
            }
            _ => {
                return Err(format!(
                    "the extracted {path} is not a file, directory or link"
                ));
            }
        }
        at.pop();
    }
    Ok(())
}

/// Resolve link `target` from directory `at` (relative to the tree) as the kernel
/// would, through the tree's own links. Only the last component may be a file, and not
/// before a trailing `/`. Every component must be an entry the walk saw,
/// byte for byte: the walk's map, not the filesystem's lookup, decides, so a spelling
/// the volume would match (case, Unicode form) but the map does not fails closed.
fn resolve(
    entries: &std::collections::BTreeMap<String, Entry>,
    mut at: Vec<String>,
    target: &str,
) -> Result<(), String> {
    if target.starts_with('/') {
        return Err("is absolute".into());
    }
    let mut rest: std::collections::VecDeque<String> =
        target.split('/').map(String::from).collect();
    let mut hops = 0;
    while let Some(c) = rest.pop_front() {
        match c.as_str() {
            "" | "." => {}
            ".." => {
                if at.pop().is_none() {
                    return Err("leaves the tree".into());
                }
            }
            _ => {
                at.push(c);
                match entries.get(&at.join("/")) {
                    Some(Entry::Link(t)) => {
                        hops += 1;
                        if hops > LINK_HOPS {
                            return Err("loops".into());
                        }
                        if t.starts_with('/') {
                            return Err("leads to an absolute link".into());
                        }
                        at.pop();
                        for part in t.split('/').rev() {
                            rest.push_front(part.to_owned());
                        }
                    }
                    Some(Entry::Dir) => {}
                    // A file ends the path: lookup through it (`file/x`, `file/.`,
                    // `file/`) fails with ENOTDIR.
                    Some(Entry::File) if rest.is_empty() => {}
                    Some(Entry::File) => {
                        return Err(format!(
                            "names {:?} as a directory, which is a file",
                            at.join("/")
                        ));
                    }
                    None => {
                        return Err(format!(
                            "names {:?}, which is not an entry of the tree (missing, or \
                             spelled differently)",
                            at.join("/")
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

/// Move `run/tree` (the extract child has exited) to `name` in `store` through handles.
/// When another build moved its tree there first, that one stays.
fn install(run: &Path, store: &Fd, name: &str) -> Result<(), String> {
    use rustix::io::Errno;
    let dir = open_dir(run)?;
    if !is_dir(&dir, "tree")? {
        return Err("the extracted tree is not a directory".into());
    }
    match rustix::fs::renameat(&dir, "tree", store, name) {
        Ok(()) => Ok(()),
        Err(Errno::EXIST | Errno::NOTEMPTY) if is_dir(store, name)? => Ok(()),
        Err(e) => Err(format!("installing the extracted tree: {e}")),
    }
}

/// A new file in `archives` that only this caller writes, for publishing `name`.
fn partial_archive(archives: &Fd, name: &str) -> Result<(String, std::fs::File), String> {
    use rustix::fs::{Mode, OFlags, openat};
    use std::sync::atomic::{AtomicU64, Ordering};
    // Unique within this process, as the process ID is across processes. EXCL refuses
    // any name already taken, a crashed publisher's included.
    static NEXT: AtomicU64 = AtomicU64::new(0);
    loop {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let partial = format!(".partial-{name}-{}-{n}", std::process::id());
        match openat(
            archives,
            partial.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        ) {
            Ok(fd) => return Ok((partial, std::fs::File::from(fd))),
            Err(rustix::io::Errno::EXIST) => continue,
            Err(e) => return Err(format!("caching the archive: {e}")),
        }
    }
}

/// Whether [`partial_archive`] makes such a name: `.partial-<sha256>-<pid>-<n>`.
fn is_partial(name: &str) -> bool {
    // As they are printed: no sign and no leading zero.
    let pid = |s: &str| s.parse::<u32>().is_ok_and(|n| n.to_string() == s);
    let count = |s: &str| s.parse::<u64>().is_ok_and(|n| n.to_string() == s);
    let digest =
        |s: &str| s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    let Some(rest) = name.strip_prefix(".partial-") else {
        return false;
    };
    let parts: Vec<_> = rest.split('-').collect();
    matches!(parts[..], [sum, p, n] if digest(sum) && pid(p) && count(n))
}

/// Remove what [`partial_archive`] made and a killed builder left in `archives`. Its
/// caller knows that no publisher is alive.
pub(super) fn drop_partials(archives: &Path) -> Result<(), String> {
    if !archives.try_exists().map_err(|e| e.to_string())? {
        return Ok(());
    }
    let dir = open_dir(archives)?;
    let entries = rustix::fs::Dir::read_from(&dir).map_err(|e| e.to_string())?;
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let Ok(name) = entry.file_name().to_str() else {
            continue;
        };
        if is_partial(name) && kind(&dir, name)? == Some(rustix::fs::FileType::RegularFile) {
            rustix::fs::unlinkat(&dir, name, rustix::fs::AtFlags::empty())
                .map_err(|e| format!("{name}: {e}"))?;
        }
    }
    Ok(())
}

/// Publish the verified `run/archive` as `name` in `archives`: a copy into a file of
/// its own, then a rename. Concurrent publishers of one pin each rename their own
/// copy of the same bytes.
fn keep_archive(run: &Path, archives: &Fd, name: &str) -> Result<(), String> {
    let src = open_dir(run)?;
    let mut input = open_regular(&src, "archive", ARCHIVE_BYTES, "the archive")?;
    let (partial, mut out) = partial_archive(archives, name)?;
    let kept = std::io::copy(&mut input, &mut out)
        .map(drop)
        .and_then(|()| {
            rustix::fs::renameat(archives, partial.as_str(), archives, name).map_err(Into::into)
        })
        .map_err(|e| format!("caching the archive: {e}"));
    if kept.is_err() {
        let _ = rustix::fs::unlinkat(archives, partial.as_str(), rustix::fs::AtFlags::empty());
    }
    kept
}

fn note(log: &Path, line: &str) {
    let written = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .and_then(|mut f| writeln!(f, "{line}"));
    if let Err(e) = written {
        tracing::warn!("writing {}: {e}", log.display());
    }
}

/// The download log of source `name` in a build's log directory.
pub(crate) fn download_log(name: &str) -> String {
    format!("fetch-download-{name}.log")
}

/// The log of the listing of source `name`, without the listing.
pub(crate) fn list_log(name: &str) -> String {
    format!("fetch-list-{name}.log")
}

/// The extraction log of source `name` in a build's log directory.
pub(crate) fn extract_log(name: &str) -> String {
    format!("fetch-extract-{name}.log")
}

/// Stage `wanted` in `store`, each in fresh run directories from `runs`. Returns each
/// source's variable and directory, for every step. Stops at the first source that
/// does not stage.
pub(crate) fn stage(
    wanted: &[Source],
    store: &Store<'_>,
    tools: &Tools,
    runs: &mut dyn Runs,
    log_dir: &Path,
    cancel: &Cancel,
    runner: &mut Runner<'_>,
) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    if wanted.is_empty() {
        return Ok(out);
    }
    let (dir, archives) = match store {
        Store::Shared(dir) => (*dir, None),
        Store::PerBuild { archives, out } => (*out, Some(*archives)),
    };
    let dir_fd = open_dir(dir).map_err(|e| format!("the source store: {e}"))?;
    let archives_fd = archives
        .map(open_dir)
        .transpose()
        .map_err(|e| format!("the archive cache: {e}"))?;
    let legacy_archives_fd = archives.and_then(open_legacy_archives);
    for s in wanted {
        if cancel.is_cancelled() {
            return Err("stopped".into());
        }
        let log = log_dir.join(download_log(&s.name));
        let staged = if archives_fd.is_none() && is_dir(&dir_fd, &s.sha256)? {
            if tools.limits != LIMITS {
                let tree = open_dir(&dir.join(&s.sha256))?;
                walk(&tree, &mut Vec::new(), &mut Walk::default(), &tools.limits)
                    .map_err(|why| format!("source {}: {why}", s.name))?;
            }
            "cached"
        } else {
            let ex = runs.create()?;
            let result = (|| {
                let how = match &archives_fd {
                    Some(a) => match cached_archive(s, a, &ex, &log)? {
                        Some(how) => Some(how),
                        None => match &legacy_archives_fd {
                            Some(legacy) => {
                                let hit = cached_archive(s, legacy, &ex, &log)?;
                                if hit.is_some() {
                                    keep_archive(&ex, a, &s.sha256)?;
                                }
                                hit
                            }
                            None => None,
                        },
                    },
                    None => None,
                };
                let how = match how {
                    Some(how) => how,
                    None => {
                        fetch(s, &ex, tools, runs, &log, runner)?;
                        if let Some(a) = &archives_fd {
                            keep_archive(&ex, a, &s.sha256)?;
                        }
                        "fetched and staged"
                    }
                };
                unpack(s, &ex, tools, log_dir, runner)?;
                install(&ex, &dir_fd, &s.sha256)?;
                Ok::<_, String>(how)
            })();
            runs.remove(&ex);
            result.map_err(|e| format!("source {}: {e}", s.name))?
        };
        note(&log, &format!("{}: {staged}, sha256 {}", s.name, s.sha256));
        out.push((
            source_var(&s.name),
            dir.join(&s.sha256).display().to_string(),
        ));
    }
    Ok(out)
}

/// Each source's variable and directory, from `stage_one` for the first of each digest.
/// Sources that pin one archive share its tree, and the log of each later one names the
/// first.
pub(crate) fn per_digest(
    sources: &[Source],
    log_dir: &Path,
    mut stage_one: impl FnMut(&Source) -> Result<Vec<(String, String)>, String>,
) -> Result<Vec<(String, String)>, String> {
    let mut trees = std::collections::BTreeMap::new();
    let mut out = Vec::new();
    for s in sources {
        if let Some((first, tree)) = trees.get(&s.sha256) {
            note(
                &log_dir.join(download_log(&s.name)),
                &format!(
                    "{}: shares the tree of {first}, sha256 {}",
                    s.name, s.sha256
                ),
            );
            out.push((source_var(&s.name), String::clone(tree)));
            continue;
        }
        let staged = stage_one(s)?;
        let tree = staged.first().map(|(_, tree)| tree.clone());
        trees.extend(tree.map(|tree| (&s.sha256, (&s.name, tree))));
        out.extend(staged);
    }
    Ok(out)
}

/// The cached archive of `s`, copied into `ex` and checked; `None` (and the cached copy
/// removed) when it is absent or does not match.
fn cached_archive(
    s: &Source,
    archives: &Fd,
    ex: &Path,
    log: &Path,
) -> Result<Option<&'static str>, String> {
    if kind(archives, &s.sha256)?.is_none() {
        return Ok(None);
    }
    match copy_checked(archives, &s.sha256, ex, &s.sha256, "the cached archive") {
        Ok(()) => Ok(Some("cached archive, extracted for this build")),
        Err(why) => {
            note(log, &format!("{}: {why}; fetching again", s.name));
            let _ = rustix::fs::unlinkat(archives, s.sha256.as_str(), rustix::fs::AtFlags::empty());
            let ex_fd = open_dir(ex)?;
            let _ = rustix::fs::unlinkat(&ex_fd, "archive", rustix::fs::AtFlags::empty());
            Ok(None)
        }
    }
}

/// Download `s` in a fresh run directory, and copy it into `ex`, checked.
fn fetch(
    s: &Source,
    ex: &Path,
    tools: &Tools,
    runs: &mut dyn Runs,
    log: &Path,
    runner: &mut Runner<'_>,
) -> Result<(), String> {
    let dl = runs.create()?;
    let got = (|| {
        std::fs::create_dir(dl.join("home")).map_err(|e| format!("the run directory: {e}"))?;
        let r = runner(&tools.download(s, &dl), log, &dl, Phase::Download);
        if let Some(why) = super::fetch::failure(&r, log) {
            return Err(format!("download: {why} (log {})", download_log(&s.name)));
        }
        copy_checked(&open_dir(&dl)?, "archive", ex, &s.sha256, "the download")
    })();
    runs.remove(&dl);
    got
}

/// List, check, extract and walk `ex/archive` into `ex/tree`.
fn unpack(
    s: &Source,
    ex: &Path,
    tools: &Tools,
    log_dir: &Path,
    runner: &mut Runner<'_>,
) -> Result<(), String> {
    for d in ["home", "tree"] {
        std::fs::create_dir(ex.join(d)).map_err(|e| format!("the run directory: {e}"))?;
    }
    let log = log_dir.join(list_log(&s.name));
    let r = runner(&tools.list(ex), &log, ex, Phase::List);
    if let Some(why) = super::fetch::failure(&r, &log) {
        return Err(format!(
            "listing the archive: {why} (log {})",
            list_log(&s.name)
        ));
    }
    let mut text = String::new();
    open_regular(
        &open_dir(ex)?,
        LISTING_FILE,
        LISTING_BYTES - 1,
        "the archive's listing",
    )?
    .read_to_string(&mut text)
    .map_err(|e| format!("the archive's listing: {e}"))?;
    check_listing(&text, &tools.limits)?;
    let xlog = log_dir.join(extract_log(&s.name));
    let r = runner(&tools.extract(ex), &xlog, ex, Phase::Extract);
    if let Some(why) = super::fetch::failure(&r, &xlog) {
        return Err(format!("extract: {why} (log {})", extract_log(&s.name)));
    }
    contained(ex, &tools.limits)
}

/// Run directories for this host's unconfined modes: `runs/<random>/`, removed through
/// the handle of `runs/`.
pub(crate) struct PlainRuns(pub PathBuf);

impl Runs for PlainRuns {
    fn create(&mut self) -> Result<PathBuf, String> {
        tempfile::Builder::new()
            .prefix("run-")
            .tempdir_in(&self.0)
            .map(|d| d.keep())
            .map_err(|e| format!("a run directory: {e}"))
    }
    fn remove(&mut self, run: &Path) {
        let removed = (|| {
            let name = run
                .strip_prefix(&self.0)
                .ok()
                .and_then(|n| n.to_str())
                .filter(|n| !n.is_empty() && !n.contains('/'))
                .ok_or_else(|| "not a run directory".to_string())?;
            let runs = open_dir(&self.0)?;
            let name = std::ffi::CString::new(name).map_err(|e| e.to_string())?;
            crate::cache::remove_at(&runs, &name).map_err(|e| e.to_string())
        })();
        if let Err(e) = removed {
            tracing::warn!("removing a source run directory: {e}");
        }
    }
}

/// The unconfined modes' archive cache under `sources` (`<sources>/archives`).
pub(crate) fn archive_dir(sources: &Path) -> Result<PathBuf, String> {
    let archives = sources.join("archives");
    std::fs::create_dir_all(&archives).map_err(|e| format!("{}: {e}", archives.display()))?;
    Ok(archives)
}

/// One build's own directory for one source, `<base>/b-<digest prefix>-<n>/`: its tree,
/// and under `runs/` its run directories, on the tree's filesystem. A lock on `hold`
/// marks it live; drop `hold` when the build's steps have finished.
pub(crate) struct Claim {
    pub dir: PathBuf,
    pub runs: PathBuf,
    pub hold: Hold,
}

/// The lock on a claimed directory. Dropping it unlocks with `LOCK_UN`, which
/// releases the open file description's lock even while a forked child still has a
/// copy of the descriptor (hgl-ai#863 review 5945), as [`crate::lock::FileLock`] does.
pub(crate) struct Hold(Fd);

impl Drop for Hold {
    fn drop(&mut self) {
        let _ = rustix::fs::flock(&self.0, rustix::fs::FlockOperation::Unlock);
    }
}

/// Claim a directory in `base` for the source `sha256`, first removing those no live
/// build holds (builds that ended, an earlier layout). Two builds sharing `base` never
/// share or remove each other's. The name is the same in each build that has `base` to
/// itself (hgl-ai#7522): `n` is 0 unless a live claim of the same source has it.
pub(crate) fn claim(base: &Path, sha256: &str, cancel: &Cancel) -> Result<Claim, String> {
    claim_with(base, sha256, cancel, &mut || {})
}

/// [`claim`], running `created` between making a directory and opening it: the
/// window another build's prune can remove it in.
fn claim_with(
    base: &Path,
    sha256: &str,
    cancel: &Cancel,
    created: &mut dyn FnMut(),
) -> Result<Claim, String> {
    use rustix::fs::{AtFlags, FlockOperation, Mode, flock, fstat, openat, statat};
    std::fs::create_dir_all(base).map_err(|e| format!("{}: {e}", base.display()))?;
    // One claim at a time in `base`. Another claim's prune would otherwise hold or remove
    // this one's new directory, and which name a build gets would depend on that.
    let base_lock = lock_dir(open_dir(base)?, true, cancel)?;
    let bfd = &base_lock.0;
    prune(bfd);
    let prefix = &sha256[..sha256.len().min(12)];
    let mut n = 0;
    // A builder from before the lock on `base` can still prune at any time.
    for _ in 0..64 {
        let name = format!("b-{prefix}-{n}");
        let dir = base.join(&name);
        match rustix::fs::mkdirat(bfd, name.as_str(), Mode::RWXU) {
            Ok(()) => {}
            // A live claim, or a directory that could not be removed.
            Err(rustix::io::Errno::EXIST) => {
                n += 1;
                continue;
            }
            Err(e) => return Err(format!("a source directory {}: {e}", dir.display())),
        }
        created();
        let hold = match openat(bfd, name.as_str(), DIR, Mode::empty()) {
            Ok(hold) => hold,
            // Another build's prune removed it before it was locked (hgl-ai#863
            // review 5914): make another.
            Err(rustix::io::Errno::NOENT) => continue,
            Err(e) => return Err(format!("{}: {e}", dir.display())),
        };
        match flock(&hold, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {}
            // A build pruning `base` holds it, to remove it.
            Err(rustix::io::Errno::WOULDBLOCK) => continue,
            Err(e) => return Err(format!("locking {}: {e}", dir.display())),
        }
        // A build that pruned it before the lock removed it: the handle is not `name`.
        let st = fstat(&hold).map_err(|e| format!("{}: {e}", dir.display()))?;
        let same = statat(bfd, name.as_str(), AtFlags::SYMLINK_NOFOLLOW)
            .is_ok_and(|now| (now.st_dev, now.st_ino) == (st.st_dev, st.st_ino));
        if !same {
            continue;
        }
        let runs = dir.join("runs");
        std::fs::create_dir(&runs).map_err(|e| format!("{}: {e}", runs.display()))?;
        return Ok(Claim {
            dir,
            runs,
            hold: Hold(hold),
        });
    }
    Err(format!(
        "{}: no source directory could be claimed",
        base.display()
    ))
}

fn lock_dir(fd: Fd, exclusive: bool, cancel: &Cancel) -> Result<Hold, String> {
    use rustix::fs::{FlockOperation, flock};
    let op = if exclusive {
        FlockOperation::NonBlockingLockExclusive
    } else {
        FlockOperation::NonBlockingLockShared
    };
    super::ResourceWait::unbounded("source cache", cancel).until(
        || match rustix::io::retry_on_intr(|| flock(&fd, op)) {
            Ok(()) => Ok(Some(())),
            Err(rustix::io::Errno::WOULDBLOCK) => Ok(None),
            Err(e) => Err(e.into()),
        },
    )?;
    Ok(Hold(fd))
}

// Serialize entry on the parent, releasing it as soon as the store is
// locked. A waiting trimmer closes entry to new stagers while earlier
// ones finish. Reader locks are independent and never wait on this gate.
pub(crate) fn store_lock(path: &Path, exclusive: bool, cancel: &Cancel) -> Result<Hold, String> {
    use rustix::fs::{Mode, openat};
    let dir = open_dir(path)?;
    let gate = openat(&dir, "..", DIR, Mode::empty()).map_err(|e| e.to_string())?;
    let _gate = lock_dir(gate, true, cancel)?;
    lock_dir(dir, exclusive, cancel)
}

pub(super) fn staging(path: &Path, cancel: &Cancel) -> Result<Hold, String> {
    store_lock(path, false, cancel)
}

pub(super) fn readers(
    path: &Path,
    sources: &[Source],
    cancel: &Cancel,
) -> Result<Vec<Hold>, String> {
    sources
        .iter()
        .map(|s| lock_dir(open_dir(&path.join(&s.sha256))?, false, cancel))
        .collect()
}

pub(super) fn trim(path: &Path, budget: u64, cancel: &Cancel) -> Result<(), String> {
    let store = store_lock(path, true, cancel)?;
    let legacy = open_legacy_archives(path);
    trim_locked(&store, legacy.as_ref(), budget, |dir| {
        crate::cache::remove_at(dir, c".evicting").map_err(|e| e.to_string())
    })
}

fn trim_locked(
    store: &Hold,
    legacy: Option<&Fd>,
    budget: u64,
    clear: impl Fn(&Fd) -> Result<(), String>,
) -> Result<(), String> {
    use rustix::fs::{AtFlags, FileType, FlockOperation, Mode, flock, openat, statat};
    let mut entries = Vec::new();
    let mut total = 0u128;
    // Evict legacy copies first, including the duplicate after promotion.
    let dirs = [legacy, Some(&store.0)];
    for (index, dir) in dirs.iter().copied().enumerate() {
        let Some(dir) = dir else { continue };
        if kind(dir, ".evicting")?.is_some() {
            clear(dir)?;
        }
        let items = rustix::fs::Dir::read_from(dir).map_err(|e| e.to_string())?;
        for item in items {
            let item = item.map_err(|e| e.to_string())?;
            let name = item.file_name();
            let bytes = name.to_bytes();
            if bytes.len() != 64 || !bytes.iter().all(u8::is_ascii_hexdigit) {
                continue;
            }
            let st = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW).map_err(|e| e.to_string())?;
            let kind = FileType::from_raw_mode(st.st_mode);
            let size = match kind {
                FileType::RegularFile => st.st_size as u64,
                FileType::Directory => {
                    let tree = openat(dir, name, DIR, Mode::empty()).map_err(|e| e.to_string())?;
                    let mut measured = Walk::default();
                    walk(&tree, &mut Vec::new(), &mut measured, &LIMITS)?;
                    // Charge a stat record per entry, including the tree root.
                    let metadata = (measured.entries.len() + 1) * std::mem::size_of_val(&st);
                    measured.bytes + metadata as u64
                }
                _ => continue,
            };
            total += u128::from(size);
            entries.push((
                index,
                st.st_mtime,
                name.to_owned(),
                size,
                kind == FileType::Directory,
            ));
        }
    }
    entries.sort_unstable();
    for (index, _, name, size, tree) in entries {
        if total <= u128::from(budget) {
            break;
        }
        let dir = dirs[index].expect("listed store");
        if tree {
            let fd = openat(dir, name.as_c_str(), DIR, Mode::empty()).map_err(|e| e.to_string())?;
            match flock(&fd, FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => (),
                Err(rustix::io::Errno::WOULDBLOCK) => continue,
                Err(e) => return Err(e.to_string()),
            }
            let _held = Hold(fd);
            // One eviction at a time under the store lock. An interrupted
            // removal leaves only this unpublished name.
            rustix::fs::renameat(dir, name.as_c_str(), dir, c".evicting")
                .map_err(|e| e.to_string())?;
            clear(dir)?;
        } else {
            rustix::fs::unlinkat(dir, name.as_c_str(), AtFlags::empty())
                .map_err(|e| e.to_string())?;
        }
        total -= u128::from(size);
    }
    Ok(())
}

/// Remove each directory in `base` whose lock is free: its build has ended.
fn prune(base: &Fd) {
    use rustix::fs::{FileType, FlockOperation, Mode, flock, openat};
    let Ok(dir) = rustix::fs::Dir::read_from(base) else {
        return;
    };
    let names: Vec<_> = dir
        .filter_map(Result::ok)
        .filter(|e| e.file_type() == FileType::Directory || e.file_type() == FileType::Unknown)
        .map(|e| e.file_name().to_owned())
        .filter(|n| n.as_c_str() != c"." && n.as_c_str() != c"..")
        .collect();
    for n in names {
        let Ok(fd) = openat(base, n.as_c_str(), DIR, Mode::empty()) else {
            continue;
        };
        if flock(&fd, FlockOperation::NonBlockingLockExclusive).is_err() {
            continue;
        }
        if let Err(e) = crate::cache::remove_at(base, &n) {
            tracing::warn!("removing an ended build's sources {n:?}: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::fs;

    const ARCHIVE: &[u8] = b"pretend archive";
    /// bsdtar's `tar -tv` of the scripted extraction.
    const LISTING: &str = "drwxr-xr-x  0 root   root        0 May 28  2025 date-3.0.4/\n\
                           -rw-r--r--  0 root   root       14 May 28  2025 date-3.0.4/CMakeLists.txt\n";

    fn sum(bytes: &[u8]) -> String {
        use sha2::Digest as _;
        hex::encode(sha2::Sha256::digest(bytes))
    }

    struct Fixture {
        dir: tempfile::TempDir,
        shared: PathBuf,
        archives: PathBuf,
        runs: PathBuf,
        logs: PathBuf,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let archives = archive_dir(&dir.path().join("sources")).unwrap();
        let runs = dir.path().join("runs");
        let shared = dir.path().join("shared");
        let logs = dir.path().join("logs");
        for d in [&runs, &shared, &logs] {
            fs::create_dir_all(d).unwrap();
        }
        Fixture {
            dir,
            shared,
            archives,
            runs,
            logs,
        }
    }

    fn date() -> Source {
        Source {
            name: "date".into(),
            url: "https://example.invalid/date-3.0.4.tar.gz".into(),
            sha256: sum(ARCHIVE),
        }
    }

    fn tools(profiled: bool) -> Tools {
        Tools {
            curl: "/fixture/bin/curl".into(),
            tar: "/fixture/bin/tar".into(),
            profiled,
            limits: LIMITS,
        }
    }

    fn ok() -> StepRun {
        StepRun {
            exit: Some(0),
            ..StepRun::default()
        }
    }

    fn exit(code: i32) -> StepRun {
        StepRun {
            exit: Some(code),
            ..StepRun::default()
        }
    }

    type Script<'a> = dyn FnMut(&Command, &Path, &Path, Phase) -> StepRun + 'a;

    /// A scripted download of `bytes`, its listing, and an extraction into
    /// `tree/date-3.0.4/`.
    fn scripted<'a>(
        bytes: &'a [u8],
        seen: &'a RefCell<Vec<Phase>>,
    ) -> impl FnMut(&Command, &Path, &Path, Phase) -> StepRun + 'a {
        move |_, _, run, phase| {
            seen.borrow_mut().push(phase);
            match phase {
                Phase::Download => fs::write(run.join("archive"), bytes).unwrap(),
                Phase::List => {
                    assert_eq!(fs::read(run.join("archive")).unwrap(), bytes);
                    fs::write(run.join(LISTING_FILE), LISTING).unwrap();
                }
                Phase::Extract => {
                    let top = run.join("tree/date-3.0.4");
                    fs::create_dir_all(&top).unwrap();
                    fs::write(top.join("CMakeLists.txt"), "project(date)\n").unwrap();
                }
            }
            ok()
        }
    }

    fn shared(f: &Fixture, runner: &mut Script<'_>) -> Result<Vec<(String, String)>, String> {
        stage(
            &[date()],
            &Store::Shared(&f.shared),
            &tools(false),
            &mut PlainRuns(f.runs.clone()),
            &f.logs,
            &Cancel::default(),
            runner,
        )
    }

    /// A per-build stage, as the local executor runs it, in build directory `build`:
    /// the staged variables and the build's claim, which the caller holds.
    fn per_build(
        f: &Fixture,
        build: &str,
        runner: &mut Script<'_>,
    ) -> Result<(Vec<(String, String)>, Claim), String> {
        let c = claim(
            &f.dir.path().join(build).join("hgl-ai-sources"),
            &sum(ARCHIVE),
            &Cancel::default(),
        )?;
        let env = stage(
            &[date()],
            &Store::PerBuild {
                archives: &f.archives,
                out: &c.dir,
            },
            &tools(false),
            &mut PlainRuns(c.runs.clone()),
            &f.logs,
            &Cancel::default(),
            runner,
        )?;
        assert!(entries(&c.runs).is_empty(), "{:?}", entries(&c.runs));
        Ok((env, c))
    }

    fn entries(dir: &Path) -> Vec<String> {
        let mut v: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    fn log(f: &Fixture) -> String {
        fs::read_to_string(f.logs.join("fetch-download-date.log")).unwrap_or_default()
    }

    #[test]
    fn interrupted_eviction_cannot_leave_a_cache_hit() {
        let f = fixture();
        let seen = RefCell::new(Vec::new());
        shared(&f, &mut scripted(ARCHIVE, &seen)).unwrap();
        let tree = f.shared.join(date().sha256);
        let retired = f.shared.join(".evicting");
        let locked = store_lock(&f.shared, true, &Cancel::default()).unwrap();
        let result = trim_locked(&locked, None, 0, |_| {
            assert!(!tree.exists());
            fs::remove_file(retired.join("date-3.0.4/CMakeLists.txt")).unwrap();
            Err("interrupted".into())
        });
        assert_eq!(result.unwrap_err(), "interrupted");
        drop(locked);
        seen.borrow_mut().clear();
        shared(&f, &mut scripted(ARCHIVE, &seen)).unwrap();
        assert_eq!(
            *seen.borrow(),
            [Phase::Download, Phase::List, Phase::Extract]
        );
        trim(&f.shared, u64::MAX, &Cancel::default()).unwrap();
        assert!(!retired.exists());
        assert!(tree.join("date-3.0.4/CMakeLists.txt").is_file());
    }

    #[test]
    fn zero_length_entries_still_cost_space() {
        let f = fixture();
        let tree = f.shared.join(date().sha256);
        fs::create_dir_all(tree.join("empty")).unwrap();
        fs::write(tree.join("file"), []).unwrap();
        trim(&f.shared, 0, &Cancel::default()).unwrap();
        assert!(!tree.exists());
    }

    #[test]
    fn a_source_budget_reclaims_only_idle_digests() {
        let f = fixture();
        let seen = RefCell::new(Vec::new());
        shared(&f, &mut scripted(ARCHIVE, &seen)).unwrap();
        let tree = f.shared.join(date().sha256);
        let first = readers(&f.shared, &[date()], &Cancel::default()).unwrap();
        let last = readers(&f.shared, &[date()], &Cancel::default()).unwrap();
        drop(first);
        trim(&f.shared, 0, &Cancel::default()).unwrap();
        assert!(tree.exists());
        drop(last);
        trim(&f.shared, 0, &Cancel::default()).unwrap();
        assert!(!tree.exists());

        let _build = per_build(&f, "build", &mut scripted(ARCHIVE, &seen)).unwrap();
        let archive = f.archives.join(date().sha256);
        let stale = f.archives.join(sum(b"stale"));
        fs::write(&stale, b"stale").unwrap();
        let first = staging(&f.archives, &Cancel::default()).unwrap();
        let last = staging(&f.archives, &Cancel::default()).unwrap();
        drop(first);
        assert!(archive.exists() && stale.exists());
        drop(last);
        trim(&f.archives, ARCHIVE.len() as u64, &Cancel::default()).unwrap();
        assert!(!(archive.exists() && stale.exists()));
        trim(&f.archives, 0, &Cancel::default()).unwrap();
        assert!(!archive.exists() && !stale.exists());
    }

    /// The shared store: the first build downloads, lists, extracts and publishes; the
    /// next uses the published tree and starts no child.
    #[test]
    fn a_shared_source_is_staged_once_then_reused() {
        let f = fixture();
        let seen = RefCell::new(Vec::new());
        let env = shared(&f, &mut scripted(ARCHIVE, &seen)).unwrap();
        let tree = f.shared.join(sum(ARCHIVE));
        assert_eq!(
            env,
            [("HGL_AI_SOURCE_DATE".to_string(), tree.display().to_string())]
        );
        assert!(tree.join("date-3.0.4/CMakeLists.txt").is_file());
        assert_eq!(
            *seen.borrow(),
            [Phase::Download, Phase::List, Phase::Extract]
        );
        assert!(entries(&f.runs).is_empty(), "{:?}", entries(&f.runs));
        assert!(log(&f).contains("date: fetched and staged"), "{}", log(&f));

        let seen = RefCell::new(Vec::new());
        let again = shared(&f, &mut scripted(ARCHIVE, &seen)).unwrap();
        assert_eq!(again, env);
        assert!(seen.borrow().is_empty());
        assert!(log(&f).contains("date: cached"), "{}", log(&f));
    }

    /// hgl-ai#863 review: where a step can write what the builder can, no tree is
    /// shared. Build A changes its copy; build B extracts its own from the cached
    /// archive, checked again, and sees the pinned bytes. A changed cached archive is
    /// discarded and downloaded again.
    #[test]
    fn a_per_build_source_is_extracted_fresh_from_a_checked_archive() {
        let f = fixture();
        let seen = RefCell::new(Vec::new());
        let (a, _a) = per_build(&f, "build-a", &mut scripted(ARCHIVE, &seen)).unwrap();
        assert_eq!(
            *seen.borrow(),
            [Phase::Download, Phase::List, Phase::Extract]
        );
        let a_tree = PathBuf::from(&a[0].1);
        assert!(a_tree.starts_with(f.dir.path().join("build-a")));
        assert_eq!(entries(&f.archives), [sum(ARCHIVE)]);
        // A step of build A changes its source.
        fs::write(a_tree.join("date-3.0.4/CMakeLists.txt"), "changed\n").unwrap();

        let seen = RefCell::new(Vec::new());
        let (b, _b) = per_build(&f, "build-b", &mut scripted(ARCHIVE, &seen)).unwrap();
        assert_eq!(*seen.borrow(), [Phase::List, Phase::Extract]);
        let b_tree = PathBuf::from(&b[0].1);
        assert_eq!(
            fs::read_to_string(b_tree.join("date-3.0.4/CMakeLists.txt")).unwrap(),
            "project(date)\n"
        );
        assert!(log(&f).contains("date: cached archive"), "{}", log(&f));

        // A step changes the cached archive itself.
        fs::write(f.archives.join(sum(ARCHIVE)), b"changed archive").unwrap();
        let seen = RefCell::new(Vec::new());
        per_build(&f, "build-c", &mut scripted(ARCHIVE, &seen)).unwrap();
        assert_eq!(
            *seen.borrow(),
            [Phase::Download, Phase::List, Phase::Extract]
        );
        assert!(
            log(&f).contains("does not match the recipe's"),
            "{}",
            log(&f)
        );
        assert_eq!(fs::read(f.archives.join(sum(ARCHIVE))).unwrap(), ARCHIVE);
    }

    /// hgl-ai#1963: upgrading from the doubled `<sources>/sources/archives` cache reuses
    /// and verifies existing archives offline, promotes them into `<sources>/archives`,
    /// rejects tampered copies, and refuses symlinks along the legacy path.
    #[test]
    fn a_legacy_doubled_archive_cache_is_verified_and_promoted_offline() {
        let f = fixture();
        let legacy = f.dir.path().join("sources/sources/archives");
        fs::create_dir_all(&legacy).unwrap();
        let digest = sum(ARCHIVE);
        fs::write(legacy.join(&digest), ARCHIVE).unwrap();

        let seen = RefCell::new(Vec::new());
        let mut offline = |cmd: &Command, log: &Path, run: &Path, phase: Phase| match phase {
            Phase::Download => {
                seen.borrow_mut().push(phase);
                fs::write(log, "offline\n").unwrap();
                StepRun {
                    exit: Some(22),
                    ..StepRun::default()
                }
            }
            _ => scripted(ARCHIVE, &seen)(cmd, log, run, phase),
        };
        let (env, _claim) = per_build(&f, "upgrade-ok", &mut offline).unwrap();
        assert_eq!(*seen.borrow(), [Phase::List, Phase::Extract]);
        assert_eq!(
            fs::read_to_string(Path::new(&env[0].1).join("date-3.0.4/CMakeLists.txt")).unwrap(),
            "project(date)\n"
        );
        assert_eq!(fs::read(f.archives.join(&digest)).unwrap(), ARCHIVE);

        trim(&f.archives, ARCHIVE.len() as u64, &Cancel::default()).unwrap();
        assert!(f.archives.join(&digest).exists());
        assert!(!legacy.join(&digest).exists());
        fs::write(legacy.join(sum(b"older")), b"older").unwrap();
        trim(&f.archives, 0, &Cancel::default()).unwrap();
        assert!(entries(&legacy).is_empty() && entries(&f.archives).is_empty());

        // Tampered legacy archive is rejected, removed, and never promoted.
        fs::write(legacy.join(&digest), b"tampered").unwrap();
        seen.borrow_mut().clear();
        let err = per_build(&f, "upgrade-bad", &mut offline)
            .err()
            .expect("tampered legacy archive must fail offline");
        assert!(err.contains("download:"), "{err}");
        assert_eq!(*seen.borrow(), [Phase::Download]);
        assert!(!f.archives.join(&digest).exists());
        assert!(!legacy.join(&digest).exists());

        // A symlinked legacy `sources` directory is never followed.
        let outside = f.dir.path().join("outside/archives");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join(&digest), ARCHIVE).unwrap();
        fs::remove_dir_all(f.dir.path().join("sources/sources")).unwrap();
        std::os::unix::fs::symlink(
            f.dir.path().join("outside"),
            f.dir.path().join("sources/sources"),
        )
        .unwrap();
        seen.borrow_mut().clear();
        let err = per_build(&f, "upgrade-link", &mut offline)
            .err()
            .expect("symlinked legacy cache must be ignored");
        assert!(err.contains("download:"), "{err}");
        assert_eq!(*seen.borrow(), [Phase::Download]);
        assert!(!f.archives.join(&digest).exists());
    }

    /// hgl-ai#863 review 5853: two live builds share one build directory (foreground
    /// builds default to the task's). The second stages its own tree and leaves the
    /// first's in place; once a build has ended, the next one removes its directory,
    /// and a directory of the earlier layout.
    #[test]
    fn builds_sharing_a_build_directory_keep_their_own_sources() {
        let f = fixture();
        let base = f.dir.path().join("build/hgl-ai-sources");
        fs::create_dir_all(base.join(sum(ARCHIVE)).join("date-3.0.4")).unwrap();
        let seen = RefCell::new(Vec::new());
        let (a, a_claim) = per_build(&f, "build", &mut scripted(ARCHIVE, &seen)).unwrap();
        let a_tree = PathBuf::from(&a[0].1);
        // The earlier layout's unheld tree is gone.
        assert!(!base.join(sum(ARCHIVE)).exists());
        fs::write(a_tree.join("date-3.0.4/CMakeLists.txt"), "a's\n").unwrap();

        let seen = RefCell::new(Vec::new());
        let (b, b_claim) = per_build(&f, "build", &mut scripted(ARCHIVE, &seen)).unwrap();
        let b_tree = PathBuf::from(&b[0].1);
        assert_ne!(a_tree, b_tree);
        assert_eq!(
            fs::read_to_string(a_tree.join("date-3.0.4/CMakeLists.txt")).unwrap(),
            "a's\n"
        );
        assert_eq!(
            fs::read_to_string(b_tree.join("date-3.0.4/CMakeLists.txt")).unwrap(),
            "project(date)\n"
        );

        // A has ended: the next build removes its directory, not B's, and gets its name.
        drop(a_claim);
        let seen = RefCell::new(Vec::new());
        let (c, c_claim) = per_build(&f, "build", &mut scripted(ARCHIVE, &seen)).unwrap();
        assert_eq!(Path::new(&c[0].1), a_tree);
        assert_eq!(
            fs::read_to_string(a_tree.join("date-3.0.4/CMakeLists.txt")).unwrap(),
            "project(date)\n"
        );
        assert!(b_tree.join("date-3.0.4/CMakeLists.txt").is_file());
        let mut live = vec![b_claim.dir.clone(), c_claim.dir.clone()];
        live.sort();
        let mut found: Vec<_> = entries(&base).iter().map(|n| base.join(n)).collect();
        found.sort();
        assert_eq!(found, live);
    }

    /// hgl-ai#7522: a compiler cache keys on the path of an unpacked source. It is the same
    /// below each build directory, whatever else a build stages and in whatever order.
    #[test]
    fn a_source_has_one_path_below_every_build_directory() {
        let dir = tempfile::tempdir().unwrap();
        let (one, two) = ("1".repeat(64), "2".repeat(64));
        let names = |build: &str, order: [&str; 2]| {
            let base = dir.path().join(build).join("hgl-ai-sources");
            let claims = order.map(|sha| {
                (
                    sha.to_owned(),
                    claim(&base, sha, &Cancel::default()).unwrap(),
                )
            });
            let mut names = claims
                .iter()
                .map(|(sha, c)| (sha.clone(), c.dir.strip_prefix(&base).unwrap().to_owned()))
                .collect::<Vec<_>>();
            names.sort();
            names
        };
        let first = names("task-1/build", [&one, &two]);
        assert_ne!(first[0].1, first[1].1);
        assert_eq!(names("another-task/build", [&two, &one]), first);
        // The next build in the same place.
        assert_eq!(names("task-1/build", [&two, &one]), first);
    }

    /// Two names of one archive have one tree, whichever of them a build selects, and in
    /// whatever order.
    #[test]
    fn names_that_pin_one_archive_share_its_tree() {
        let dir = tempfile::tempdir().unwrap();
        let named = |name: &str, digit: &str| Source {
            name: name.into(),
            sha256: digit.repeat(64),
            ..date()
        };
        let (date, alias, other) = (named("date", "1"), named("alias", "1"), named("other", "2"));
        let stage = |build: &str, sources: &[Source]| {
            let base = dir.path().join(build);
            let mut claims = Vec::new();
            let staged = per_digest(sources, dir.path(), |s| {
                let c = claim(&base, &s.sha256, &Cancel::default())?;
                let tree = c.dir.strip_prefix(&base).unwrap().display().to_string();
                claims.push(c);
                Ok(vec![(source_var(&s.name), tree)])
            })
            .unwrap();
            assert!(claims.len() <= 2);
            staged
        };
        let both = stage("a", &[date.clone(), other.clone(), alias.clone()]);
        let names: Vec<_> = both.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            [
                "HGL_AI_SOURCE_DATE",
                "HGL_AI_SOURCE_OTHER",
                "HGL_AI_SOURCE_ALIAS"
            ]
        );
        assert_eq!(both[0].1, both[2].1);
        let log = fs::read_to_string(dir.path().join(download_log("alias"))).unwrap();
        assert!(
            log.contains("alias: shares the tree of date, sha256 1111"),
            "{log}"
        );
        assert_ne!(both[0].1, both[1].1);
        assert_eq!(stage("b", &[alias.clone(), date])[1], both[0]);
        assert_eq!(stage("c", &[alias])[0], both[2]);
    }

    /// hgl-ai#863 review 5914: the prune of a builder without the lock on the base runs
    /// between this claim making its directory and opening it. That prune removes the
    /// unlocked new directory; this claim makes it again and holds it.
    #[test]
    fn a_claim_survives_a_prune_before_it_locks() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("hgl-ai-sources");
        let mut attempts = 0;
        let mine = claim_with(&base, &sum(ARCHIVE), &Cancel::default(), &mut || {
            attempts += 1;
            if attempts == 1 {
                prune(&open_dir(&base).unwrap());
                assert!(entries(&base).is_empty());
            }
        })
        .unwrap();
        assert_eq!(attempts, 2);
        prune(&open_dir(&base).unwrap());
        assert!(mine.runs.is_dir());
        assert_eq!(
            entries(&base),
            [mine.dir.file_name().unwrap().to_str().unwrap()]
        );
    }

    /// hgl-ai#863 review 5914: an ended build's tree with read-only directories (a
    /// mode-0555 directory with a README, a 0000 one) is removed by the next claim.
    #[test]
    fn an_ended_builds_read_only_tree_is_reclaimed() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("hgl-ai-sources");
        let ended = claim(&base, &sum(ARCHIVE), &Cancel::default()).unwrap();
        let ro = ended.dir.join("tree/docs");
        fs::create_dir_all(&ro).unwrap();
        fs::write(ro.join("README"), "").unwrap();
        fs::set_permissions(&ro, fs::Permissions::from_mode(0o555)).unwrap();
        fs::set_permissions(ended.dir.join("tree"), fs::Permissions::from_mode(0o555)).unwrap();
        drop(ended);
        let next = claim(&base, &sum(ARCHIVE), &Cancel::default()).unwrap();
        assert_eq!(entries(&next.dir), ["runs"]);
        assert_eq!(
            entries(&base),
            [next.dir.file_name().unwrap().to_str().unwrap()]
        );
    }

    /// hgl-ai#863 review 5945: a child forked while a build held its claim keeps a
    /// copy of the descriptor. Releasing the claim still unlocks it, so the next claim
    /// reclaims the ended build's directory.
    #[test]
    fn a_released_claim_is_unlocked_despite_a_copied_descriptor() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("hgl-ai-sources");
        let ended = claim(&base, &sum(ARCHIVE), &Cancel::default()).unwrap();
        let copy = rustix::io::dup(&ended.hold.0).unwrap();
        fs::write(ended.dir.join("left"), "").unwrap();
        drop(ended);
        let next = claim(&base, &sum(ARCHIVE), &Cancel::default()).unwrap();
        assert_eq!(entries(&next.dir), ["runs"]);
        assert_eq!(
            entries(&base),
            [next.dir.file_name().unwrap().to_str().unwrap()]
        );
        drop(copy);
    }

    /// hgl-ai#863 review 5853: two publishers of one pin in one process write separate
    /// files, so neither truncates the other's nor loses its rename. Two cold-cache
    /// builds in one process then both stage it.
    #[test]
    fn cold_cache_publishers_in_one_process_do_not_collide() {
        let f = fixture();
        let archives = open_dir(&f.archives).unwrap();
        let (p1, _) = partial_archive(&archives, &sum(ARCHIVE)).unwrap();
        let (p2, _) = partial_archive(&archives, &sum(ARCHIVE)).unwrap();
        assert_ne!(p1, p2);
        for p in [p1, p2] {
            rustix::fs::unlinkat(&archives, p.as_str(), rustix::fs::AtFlags::empty()).unwrap();
        }

        let both = std::sync::Barrier::new(2);
        std::thread::scope(|s| {
            let builds: Vec<_> = (0..2)
                .map(|_| {
                    s.spawn(|| {
                        let seen = RefCell::new(Vec::new());
                        let mut script = scripted(ARCHIVE, &seen);
                        let r = per_build(&f, "build", &mut |cmd, log, run, phase| {
                            let r = script(cmd, log, run, phase);
                            if phase == Phase::Download {
                                both.wait();
                            }
                            r
                        });
                        assert_eq!(
                            *seen.borrow(),
                            [Phase::Download, Phase::List, Phase::Extract]
                        );
                        r.map(drop)
                    })
                })
                .collect();
            for b in builds {
                b.join().unwrap().unwrap();
            }
        });
        assert_eq!(entries(&f.archives), [sum(ARCHIVE)]);
    }

    /// A download that does not match the recipe's digest is never listed, extracted
    /// or staged.
    #[test]
    fn a_mismatched_download_is_never_unpacked() {
        let f = fixture();
        let seen = RefCell::new(Vec::new());
        let e = shared(&f, &mut scripted(b"tampered", &seen)).unwrap_err();
        assert!(e.starts_with("source date: sha256 "), "{e}");
        assert!(
            e.contains("of the download does not match the recipe's"),
            "{e}"
        );
        assert_eq!(*seen.borrow(), [Phase::Download]);
        assert!(entries(&f.shared).is_empty());
        assert!(entries(&f.runs).is_empty());
    }

    /// The supervisor reads the download without following a link: a child cannot
    /// make it read (or copy) a file outside its run directory.
    #[test]
    fn a_linked_download_is_refused() {
        let f = fixture();
        let outside = f.dir.path().join("outside");
        fs::write(&outside, ARCHIVE).unwrap();
        let mut seen = Vec::new();
        let e = shared(&f, &mut |_, _, run, phase| {
            seen.push(phase);
            std::os::unix::fs::symlink(&outside, run.join("archive")).unwrap();
            ok()
        })
        .unwrap_err();
        assert!(e.starts_with("source date: the download"), "{e}");
        assert_eq!(seen, [Phase::Download]);
        assert!(entries(&f.shared).is_empty());
    }

    /// An extracted tree replaced by a link is not installed: the store never holds a
    /// link a step would follow.
    #[test]
    fn a_linked_tree_is_not_installed() {
        let f = fixture();
        let elsewhere = f.dir.path().join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        let e = shared(&f, &mut |_, _, run, phase| {
            match phase {
                Phase::Download => fs::write(run.join("archive"), ARCHIVE).unwrap(),
                Phase::List => fs::write(run.join(LISTING_FILE), LISTING).unwrap(),
                Phase::Extract => {
                    fs::remove_dir(run.join("tree")).unwrap();
                    std::os::unix::fs::symlink(&elsewhere, run.join("tree")).unwrap();
                }
            }
            ok()
        })
        .unwrap_err();
        assert!(e.starts_with("source date: the extracted tree: "), "{e}");
        assert!(entries(&f.shared).is_empty());
        assert!(entries(&f.runs).is_empty());
    }

    /// Stage an archive whose extraction `make` lays out under `tree/`.
    fn extracted(f: &Fixture, make: &dyn Fn(&Path)) -> Result<Vec<(String, String)>, String> {
        shared(f, &mut |_, _, run, phase| {
            match phase {
                Phase::Download => fs::write(run.join("archive"), ARCHIVE).unwrap(),
                Phase::List => fs::write(run.join(LISTING_FILE), LISTING).unwrap(),
                Phase::Extract => {
                    fs::create_dir_all(run.join("tree/top/sub")).unwrap();
                    fs::write(run.join("tree/top/sub/file"), "x").unwrap();
                    make(&run.join("tree/top"));
                }
            }
            ok()
        })
    }

    /// The controller's #636 condition and the #863 review: extracted paths and links
    /// stay inside the tree. Links resolve through the tree's own links as the kernel
    /// would. Every component must be an entry the walk saw, byte for byte: a name
    /// APFS would match in another case or Unicode form (`DOT` for the link `dot`) fails
    /// closed. Nothing refused is staged.
    #[test]
    fn an_extracted_tree_stays_inside_itself() {
        use std::os::unix::fs::symlink;
        let ok_trees: [&dyn Fn(&Path); 6] = [
            &|top| symlink("sub/file", top.join("rel")).unwrap(),
            &|top| symlink("sub/", top.join("slash")).unwrap(),
            &|top| symlink("../top/sub", top.join("up-and-back")).unwrap(),
            &|top| symlink(".", top.join("here")).unwrap(),
            &|top| {
                symlink("sub", top.join("dir")).unwrap();
                symlink("dir/file", top.join("through")).unwrap();
            },
            &|top| fs::hard_link(top.join("sub/file"), top.join("again")).unwrap(),
        ];
        for make in ok_trees {
            let f = fixture();
            extracted(&f, make).unwrap();
            assert_eq!(entries(&f.shared).len(), 1);
        }
        let outside = tempfile::tempdir().unwrap();
        let outside_file = outside.path().join("secret");
        fs::write(&outside_file, "s").unwrap();
        type Make<'a> = &'a dyn Fn(&Path);
        let bad: [(Make<'_>, &str); 13] = [
            // #863 review 5853: lookup through a file fails (ENOTDIR).
            (
                &|top| symlink("sub/file/.", top.join("dotted")).unwrap(),
                "top/dotted names \"top/sub/file\" as a directory, which is a file",
            ),
            (
                &|top| symlink("sub/file/", top.join("slashed")).unwrap(),
                "as a directory, which is a file",
            ),
            (
                &|top| {
                    symlink("sub/file", top.join("f")).unwrap();
                    symlink("f/x", top.join("g")).unwrap();
                },
                "top/g names \"top/sub/file\" as a directory",
            ),
            (
                &|top| symlink("/etc/hosts", top.join("abs")).unwrap(),
                "top/abs is absolute",
            ),
            (
                &|top| symlink("../../x", top.join("up")).unwrap(),
                "top/up leaves the tree",
            ),
            (
                &|top| {
                    // `dot` is the tree root, so `dot/..` is above it.
                    symlink("..", top.join("dot")).unwrap();
                    symlink("dot/../x", top.join("via")).unwrap();
                },
                "top/via leaves the tree",
            ),
            (
                &|top| {
                    // The same, spelled as a case-insensitive volume resolves it.
                    symlink("..", top.join("dot")).unwrap();
                    symlink("DOT/../x", top.join("via")).unwrap();
                },
                "top/via names \"top/DOT\", which is not an entry",
            ),
            (
                &|top| symlink("missing/../sub", top.join("dangling")).unwrap(),
                "names \"top/missing\"",
            ),
            (
                &|top| {
                    symlink("b", top.join("a")).unwrap();
                    symlink("a", top.join("b")).unwrap();
                },
                "loops",
            ),
            (
                &|top| {
                    symlink("/", top.join("root")).unwrap();
                    symlink("root/etc", top.join("hop")).unwrap();
                },
                "absolute",
            ),
            (
                &|top| {
                    use std::os::unix::ffi::OsStrExt as _;
                    let path =
                        std::ffi::CString::new(top.join("fifo").as_os_str().as_bytes()).unwrap();
                    // SAFETY: a NUL-terminated path; mkfifo reads it only.
                    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
                },
                "top/fifo is not a file, directory or link",
            ),
            (
                &|top| fs::hard_link(&outside_file, top.join("linked")).unwrap(),
                "has a hard link outside the tree",
            ),
            (
                &|top| {
                    let mut d = top.to_path_buf();
                    // Deeper than the remover holds open (tar can extract through
                    // the tree's links): refused, then removed all the same.
                    for _ in 0..200 {
                        d.push("d");
                    }
                    fs::create_dir_all(d).unwrap();
                },
                "deeper than",
            ),
        ];
        for (make, want) in bad {
            let f = fixture();
            let e = extracted(&f, make).unwrap_err();
            assert!(e.starts_with("source date: the extracted "), "{e}");
            assert!(e.contains(want), "{want}: {e}");
            assert!(entries(&f.shared).is_empty());
            // A refused tree is removed with its run directory.
            assert!(
                entries(&f.runs).is_empty(),
                "{want}: {:?}",
                entries(&f.runs)
            );
        }
    }

    /// hgl-ai#863 review: the listing bounds the extraction before it starts. Both
    /// tars' columns parse; an entry type, name, count, size or depth out of bounds
    /// refuses the archive.
    #[test]
    fn the_listing_bounds_the_extraction() {
        let gnu = "drwxr-xr-x root/root         0 2025-05-28 12:00 date-3.0.4/\n\
                   -rw-r--r-- root/root      3066 2025-05-28 12:00 date-3.0.4/a b.txt\n\
                   lrwxrwxrwx root/root         0 2025-05-28 12:00 date-3.0.4/l -> a b.txt\n\
                   hrw-r--r-- root/root         0 2025-05-28 12:00 date-3.0.4/h link to date-3.0.4/a b.txt\n";
        check_listing(gnu, &LIMITS).unwrap();
        check_listing(LISTING, &LIMITS).unwrap();
        let bsd = |mode: &str, size: u64, name: &str| {
            format!("{mode}  0 root   root   {size} May 28  2025 {name}\n")
        };
        let deep = format!("d/{}", "x/".repeat(LIMITS.depth));
        let bad = [
            (
                bsd("prw-r--r--", 0, "fifo"),
                "not a file, directory or link",
            ),
            (bsd("crw-r--r--", 0, "dev"), "not a file, directory or link"),
            (bsd("-rw-r--r--", 1, "/etc/x"), "outside the tree"),
            (bsd("-rw-r--r--", 1, "a/../../x"), "outside the tree"),
            (bsd("-rw-r--r--", LIMITS.bytes + 1, "big"), "bytes"),
            (bsd("drwxr-xr-x", 0, &deep), "deeper than"),
            (
                "tar: Error opening archive\n".to_string(),
                "not a listing line",
            ),
        ];
        for (text, want) in bad {
            let e = check_listing(&text, &LIMITS).unwrap_err();
            assert!(e.contains(want), "{want}: {e}");
        }
        let many: String = (0..=LIMITS.entries)
            .map(|i| bsd("-rw-r--r--", 0, &format!("f{i}")))
            .collect();
        assert!(
            check_listing(&many, &LIMITS)
                .unwrap_err()
                .contains("entries")
        );

        // #863 review 5853, with small limits: the parents tar creates for an unlisted
        // directory count as entries.
        let small = Limits {
            entries: 3,
            bytes: 100,
            depth: 2,
        };
        let three = Limits { depth: 8, ..small };
        check_listing(&bsd("-rw-r--r--", 1, "a/b/f"), &three).unwrap();
        let e = check_listing(&bsd("-rw-r--r--", 1, "a/b/c/f"), &three).unwrap_err();
        assert!(e.contains("more than 3 entries, with the parents"), "{e}");
        // Listed parents count once.
        let listed = [
            bsd("drwxr-xr-x", 0, "a/"),
            bsd("drwxr-xr-x", 0, "a/b/"),
            bsd("-rw-r--r--", 1, "a/b/f"),
        ]
        .concat();
        check_listing(&listed, &three).unwrap();
        // #863 review 5914: names are exact. Two that differ only in their spaces are
        // two entries, and a leading space is part of the name.
        let gnu_file = |name: &str| format!("-rw-r--r-- root/root 1 2025-05-28 12:00 {name}\n");
        let spaced = [gnu_file("a b"), gnu_file("a  b"), gnu_file(" a b")].concat();
        let two = Limits {
            entries: 2,
            ..three
        };
        let e = check_listing(&spaced, &two).unwrap_err();
        assert!(e.contains("line 3: more than 2 entries"), "{e}");
        check_listing(&spaced, &three).unwrap();
        let e = check_listing(
            &[bsd("-rw-r--r--", 1, "a b"), bsd("-rw-r--r--", 1, "a   b")].concat(),
            &Limits {
                entries: 1,
                ..three
            },
        )
        .unwrap_err();
        assert!(e.contains("line 2: more than 1 entries"), "{e}");
        assert!(
            check_listing("-rw-r--r-- root/root 1 2025-05-28 12:00\n", &LIMITS)
                .unwrap_err()
                .contains("not a listing line")
        );
        // An ordinary name is taken whole: a separator in it does not shorten it.
        let e = check_listing(&bsd("-rw-r--r--", 1, "x -> y/z/w"), &small).unwrap_err();
        assert!(e.contains("deeper than 2"), "{e}");
        check_listing(&bsd("-rw-r--r--", 1, "x link to y"), &small).unwrap();
        // A link line names one target after one separator.
        check_listing(&bsd("lrwxr-xr-x", 0, "a -> ../b/c/d"), &small).unwrap();
        for (line, sep) in [
            (bsd("lrwxr-xr-x", 0, "a/b -> c -> d"), "->"),
            (bsd("lrwxr-xr-x", 0, "a"), "->"),
            (bsd("hrw-r--r--", 0, "a link to b link to c"), "link to"),
            (bsd("hrw-r--r--", 0, "a -> b"), "link to"),
        ] {
            let e = check_listing(&line, &small).unwrap_err();
            assert!(
                e.contains(&format!("a link line without exactly one {sep:?}")),
                "{line}: {e}"
            );
        }

        // A refused listing: nothing is extracted or staged.
        let f = fixture();
        let mut seen = Vec::new();
        let e = shared(&f, &mut |_, _, run, phase| {
            seen.push(phase);
            match phase {
                Phase::Download => fs::write(run.join("archive"), ARCHIVE).unwrap(),
                _ => fs::write(
                    run.join(LISTING_FILE),
                    bsd("-rw-r--r--", LIMITS.bytes + 1, "big"),
                )
                .unwrap(),
            }
            ok()
        })
        .unwrap_err();
        assert!(e.starts_with("source date: the archive's listing"), "{e}");
        assert_eq!(seen, [Phase::Download, Phase::List]);
        assert!(entries(&f.shared).is_empty());
        assert!(entries(&f.runs).is_empty());
    }

    /// hgl-ai#8164: what cap says beside a good listing refuses nothing. In the listing
    /// itself it does, and the error shows the line.
    #[test]
    fn a_line_of_cap_is_no_part_of_the_listing() {
        const SAID: &str = "hgl-ai cap: \u{1b}the group is not empty";
        let staged = |in_listing: bool| {
            let f = fixture();
            let seen = RefCell::new(Vec::new());
            let mut script = scripted(ARCHIVE, &seen);
            let got = shared(&f, &mut |cmd, log, run, phase| {
                let r = script(cmd, log, run, phase);
                if phase == Phase::List {
                    if in_listing {
                        let text = format!("{LISTING}{SAID}\n");
                        fs::write(run.join(LISTING_FILE), text).unwrap();
                    } else {
                        fs::write(log, format!("{SAID}\n")).unwrap();
                    }
                }
                r
            });
            drop(script);
            (got.map(drop), entries(&f.shared).len(), seen.into_inner())
        };
        let all = vec![Phase::Download, Phase::List, Phase::Extract];
        assert_eq!(staged(false), (Ok(()), 1, all.clone()));
        let why = "source date: the archive's listing, line 3: not a listing line: \
                   \"hgl-ai cap: \\u{1b}the group is not empty\"";
        assert_eq!(staged(true), (Err(why.into()), 0, all[..2].to_vec()));

        let e = check_listing(&"x".repeat(10_000), &LIMITS).unwrap_err();
        assert!(e.ends_with("x…\"") && e.len() < QUOTED_BYTES + 80, "{e}");
    }

    /// A failed listing names the end of what tar wrote to stderr.
    #[test]
    fn a_failed_listing_says_what_tar_said() {
        let f = fixture();
        let seen = RefCell::new(Vec::new());
        let mut script = scripted(ARCHIVE, &seen);
        let e = shared(&f, &mut |cmd, log, run, phase| {
            let r = script(cmd, log, run, phase);
            if phase == Phase::List {
                fs::write(log, "tar: not an archive\n").unwrap();
                return exit(2);
            }
            r
        })
        .unwrap_err();
        assert_eq!(
            e,
            "source date: listing the archive: exit 2: tar: not an archive (log fetch-list-date.log)"
        );
        let kept = fs::read_to_string(f.logs.join(list_log("date"))).unwrap();
        assert_eq!(kept, "tar: not an archive\n");
    }

    /// Two builds stage one archive at once in the shared store: the first tree moved
    /// into place stays and the second build uses it.
    #[test]
    fn a_concurrent_stage_keeps_the_first_tree() {
        let f = fixture();
        let first = f.shared.join(sum(ARCHIVE));
        let seen = RefCell::new(Vec::new());
        let mut script = scripted(ARCHIVE, &seen);
        let env = shared(&f, &mut |cmd, log, run, phase| {
            let r = script(cmd, log, run, phase);
            if phase == Phase::Extract {
                fs::create_dir_all(first.join("date-3.0.4")).unwrap();
                fs::write(first.join("date-3.0.4/first"), "").unwrap();
            }
            r
        })
        .unwrap();
        assert_eq!(env[0].1, first.display().to_string());
        assert!(first.join("date-3.0.4/first").is_file());
        assert!(!first.join("date-3.0.4/CMakeLists.txt").exists());
        assert!(entries(&f.runs).is_empty());
    }

    /// A failed child stops the build and names the log to read.
    #[test]
    fn a_failed_child_names_its_log() {
        let f = fixture();
        let e = shared(&f, &mut |_, _, _, _| exit(22)).unwrap_err();
        assert!(
            e.starts_with("source date: download: exit 22")
                && e.ends_with("(log fetch-download-date.log)"),
            "{e}"
        );
        let fails = |at: Phase| {
            let f = fixture();
            let seen = RefCell::new(Vec::new());
            let mut script = scripted(ARCHIVE, &seen);
            let e = shared(&f, &mut |cmd, log, run, phase| {
                if phase == at {
                    exit(1)
                } else {
                    script(cmd, log, run, phase)
                }
            })
            .unwrap_err();
            assert!(entries(&f.shared).is_empty());
            assert!(entries(&f.runs).is_empty());
            e
        };
        let e = fails(Phase::List);
        assert!(
            e.starts_with("source date: listing the archive: exit 1"),
            "{e}"
        );
        let e = fails(Phase::Extract);
        assert!(e.starts_with("source date: extract: exit 1"), "{e}");
        assert!(e.ends_with("(log fetch-extract-date.log)"), "{e}");
    }

    fn args(cmd: &Command) -> Vec<String> {
        cmd.get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    /// Every child starts from `env -i` in its run directory, in the C locale. The
    /// download stays on https: through redirects, reads no .curlrc and, under the
    /// profile, uses the granted CA bundle through LibreSSL.
    #[test]
    fn the_children_are_pinned() {
        let run = Path::new("/fetch/runs/run-x");
        for profiled in [false, true] {
            let t = tools(profiled);
            let dl = t.download(&date(), run);
            assert_eq!(dl.get_program(), "/usr/bin/env");
            assert_eq!(dl.get_current_dir(), Some(run));
            let a = args(&dl);
            assert_eq!(a[0], "-i");
            let curl = a.iter().position(|x| x == "/fixture/bin/curl").unwrap();
            assert!(a[1..curl].iter().all(|x| x.contains('=')), "{a:?}");
            assert!(a.contains(&format!("HOME={}", run.join("home").display())));
            assert!(a.contains(&"LC_ALL=C".to_string()));
            assert_eq!(a[curl + 1], "-q");
            for pair in [["--proto", "=https"], ["--proto-redir", "=https"]] {
                assert!(a.windows(2).any(|w| w == pair), "{pair:?}: {a:?}");
            }
            assert_eq!(a.last().unwrap(), &date().url);
            let out = a.iter().position(|x| x == "--output").unwrap();
            assert_eq!(a[out + 1], run.join("archive").display().to_string());
            assert_eq!(a.contains(&"--cacert".to_string()), profiled);
            assert_eq!(
                a.contains(&"CURL_SSL_BACKEND=openssl".to_string()),
                profiled
            );
            let archive = run.join("archive").display().to_string();
            let l = args(&t.list(run));
            assert!(l.contains(&"LC_ALL=C".to_string()));
            let tar = l.iter().position(|v| v == "/fixture/bin/tar").unwrap();
            assert_eq!(l[tar + 1..], ["-t", "-v", "-f", &archive]);
            let x = args(&t.extract(run));
            let tar = x.iter().position(|v| v == "/fixture/bin/tar").unwrap();
            assert_eq!(
                x[tar + 1..],
                [
                    "-x",
                    "--no-same-owner",
                    "-f",
                    &archive,
                    "-C",
                    &run.join("tree").display().to_string()
                ]
            );
        }
    }

    /// hgl-ai#611: `build log` reads every log the staging writes. The #863 review: no
    /// source's download log is another source's extraction log.
    #[test]
    fn source_logs_are_fetch_logs_and_distinct() {
        for name in ["date", "catch2", "a_b-c", "date-extract"] {
            for n in [download_log(name), list_log(name), extract_log(name)] {
                assert!(super::super::fetch::is_fetch_log(&n), "{n}");
            }
        }
        assert_ne!(extract_log("date"), download_log("date-extract"));
        assert_ne!(download_log("extract-date"), extract_log("date"));
        for n in [
            "fetch-download-.log",
            "fetch-extract-../x.log",
            "fetch-download-A.log",
            "fetch-source-date.log",
        ] {
            assert!(!super::super::fetch::is_fetch_log(n), "{n}");
        }
    }

    crate::integration_items!("src_exec_source_tests.rs");
}
