//! Recipe sources (hgl-ai#636): pinned archives (`[[source]]`) that steps read offline.
//! Before the first step, the build stages each source a planned step needs, in a
//! fresh run directory:
//! 1. The archive comes from a download child, or from this host's archive cache. The
//!    supervisor reads it through a handle, following no link, and copies it into the
//!    run directory. It checks the SHA-256 on the way. A mismatch stops the build
//!    before anything parses the archive.
//! 2. A list child, the same `tar` without network, lists the archive. The supervisor
//!    refuses it before extraction for entry types other than file, directory, link
//!    and hard link, for names that are absolute or climb with `..`, and when the
//!    archive exceeds [`TREE_ENTRIES`], [`TREE_BYTES`] or [`TREE_DEPTH`]. So extraction
//!    is bounded, and a refused tree stays shallow enough to remove.
//! 3. An extract child unpacks it, without network. The supervisor walks the tree
//!    through handles. It refuses anything but directories, regular files and links,
//!    and a file hard-linked outside the tree. It also refuses a link that does not
//!    resolve to an entry of the tree, following the tree's own links. Every component
//!    must be an entry, byte for byte: a spelling the walk did not see (another case
//!    or Unicode form on APFS) fails closed.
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
//!   a fresh tree into its own directory.
//!
//! On a profiled macOS builder, the children run under the fetch profile with only
//! their run directory, which is also their work root: not the checkout. The
//! download alone has network ([`hgl_ai_seatbelt::source_launch`]).

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command;

use super::fetch::Runs;
use super::{Cancel, StepRun};
use crate::recipe::{Source, source_var};

/// The largest archive staged.
pub(crate) const ARCHIVE_BYTES: u64 = 1 << 30;
/// The most entries, expanded bytes and path components of an extracted tree.
pub(crate) const TREE_ENTRIES: usize = 200_000;
pub(crate) const TREE_BYTES: u64 = 4 << 30;
pub(crate) const TREE_DEPTH: usize = 32;
/// The longest listing read. The runner keeps 64 MiB of a child's output, so a
/// listing it cut short is refused here.
const LISTING_BYTES: u64 = 32 << 20;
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

/// Runs a source child: its command, its log, its run directory and its phase.
pub(crate) type Runner<'a> = dyn FnMut(&Command, &Path, &Path, Phase) -> StepRun + 'a;

/// How the children are made.
pub(crate) struct Tools {
    pub curl: PathBuf,
    pub tar: PathBuf,
    /// Under the fetch profile: the fetch environment ([`hgl_ai_seatbelt::fetch_env::base`])
    /// and its CA bundle, as the other fetch children get.
    pub profiled: bool,
}

impl Tools {
    fn vars(&self, run: &Path) -> Vec<(&'static str, std::ffi::OsString)> {
        let mut v = if self.profiled {
            hgl_ai_seatbelt::fetch_env::base(run)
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
        let mut cmd = hgl_ai_seatbelt::fetch_env::command(&self.curl, run, &vars);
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
                .arg(hgl_ai_seatbelt::fetch_env::ca_bundle());
        }
        cmd.arg("--output").arg(run.join("archive")).arg(&s.url);
        cmd
    }

    pub(crate) fn list(&self, run: &Path) -> Command {
        let mut cmd = hgl_ai_seatbelt::fetch_env::command(&self.tar, run, &self.vars(run));
        cmd.args(["-t", "-v", "-f"]).arg(run.join("archive"));
        cmd
    }

    pub(crate) fn extract(&self, run: &Path) -> Command {
        let mut cmd = hgl_ai_seatbelt::fetch_env::command(&self.tar, run, &self.vars(run));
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
fn open_regular(dir: &Fd, name: &str, limit: u64, what: &str) -> Result<std::fs::File, String> {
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
pub(crate) fn check_listing(text: &str) -> Result<(), String> {
    let mut entries = 0usize;
    let mut bytes = 0u64;
    for (i, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let bad = |why: &str| Err(format!("the archive's listing, line {}: {why}", i + 1));
        let t: Vec<&str> = line.split_whitespace().collect();
        // GNU: mode owner/group size date time name; bsdtar: mode links owner group
        // size month day year-or-time name.
        let (size, name_at) = match t.get(1) {
            Some(owner) if owner.contains('/') => (t.get(2), 5),
            Some(_) => (t.get(4), 8),
            None => return bad("not a listing line"),
        };
        let mode = t[0];
        if mode.len() != 10 || t.len() <= name_at {
            return bad("not a listing line");
        }
        if !matches!(mode.as_bytes()[0], b'-' | b'd' | b'l' | b'h') {
            return bad("an entry that is not a file, directory or link");
        }
        let Some(size) = size.and_then(|s| s.parse::<u64>().ok()) else {
            return bad("no size");
        };
        let name = t[name_at..].join(" ");
        let name = name
            .split_once(" -> ")
            .or_else(|| name.split_once(" link to "))
            .map_or(name.as_str(), |(n, _)| n);
        if name.starts_with('/') || name.split('/').any(|c| c == "..") {
            return bad("a name outside the tree");
        }
        let depth = name
            .split('/')
            .filter(|c| !c.is_empty() && *c != ".")
            .count();
        if depth > TREE_DEPTH {
            return bad(&format!("deeper than {TREE_DEPTH}"));
        }
        entries += 1;
        bytes = bytes.saturating_add(size);
        if entries > TREE_ENTRIES {
            return bad(&format!("more than {TREE_ENTRIES} entries"));
        }
        if bytes > TREE_BYTES {
            return bad(&format!("more than {TREE_BYTES} bytes"));
        }
    }
    Ok(())
}

/// What a tree entry is, by its path relative to the tree.
enum Entry {
    Dir,
    File,
    Link(String),
}

/// Check that the extracted tree `run/tree` stays inside itself (step 3 above). Reads
/// through handles only and follows no link.
fn contained(run: &Path) -> Result<(), String> {
    use rustix::fs::{Mode, openat};
    let dir = open_dir(run)?;
    let tree =
        openat(&dir, "tree", DIR, Mode::empty()).map_err(|e| format!("the extracted tree: {e}"))?;
    let mut walked = Walk::default();
    walk(&tree, &mut Vec::new(), &mut walked)?;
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

fn walk(dir: &Fd, at: &mut Vec<String>, w: &mut Walk) -> Result<(), String> {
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
        if at.len() > TREE_DEPTH {
            return Err(format!("the extracted tree is deeper than {TREE_DEPTH}"));
        }
        if w.entries.len() >= TREE_ENTRIES {
            return Err(format!(
                "the extracted tree has more than {TREE_ENTRIES} entries"
            ));
        }
        let st = statat(dir, n.as_c_str(), AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|e| format!("{path}: {e}"))?;
        match FileType::from_raw_mode(st.st_mode) {
            FileType::Directory => {
                w.entries.insert(path.clone(), Entry::Dir);
                let sub = openat(dir, n.as_c_str(), DIR, Mode::empty())
                    .map_err(|e| format!("{path}: {e}"))?;
                walk(&sub, at, w)?;
            }
            FileType::RegularFile => {
                let seen = w
                    .inodes
                    .entry((st.st_dev as u64, st.st_ino as u64))
                    .or_insert_with(|| (st.st_nlink as u64, 0, path.clone()));
                seen.1 += 1;
                if seen.1 == 1 {
                    w.bytes = w.bytes.saturating_add(st.st_size as u64);
                    if w.bytes > TREE_BYTES {
                        return Err(format!(
                            "the extracted tree has more than {TREE_BYTES} bytes"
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
/// would, through the tree's own links. Every component must be an entry the walk saw,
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
                    Some(_) => {}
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

/// Publish the verified `run/archive` as `name` in `archives`: a copy, then a rename.
fn keep_archive(run: &Path, archives: &Fd, name: &str) -> Result<(), String> {
    use rustix::fs::{Mode, OFlags, openat, renameat};
    let src = open_dir(run)?;
    let mut input = open_regular(&src, "archive", ARCHIVE_BYTES, "the archive")?;
    let partial = format!(".partial-{name}-{}", std::process::id());
    let out = openat(
        archives,
        partial.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )
    .map_err(|e| format!("caching the archive: {e}"))?;
    std::io::copy(&mut input, &mut std::fs::File::from(out))
        .map_err(|e| format!("caching the archive: {e}"))?;
    renameat(archives, partial.as_str(), archives, name)
        .map_err(|e| format!("caching the archive: {e}"))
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
    for s in wanted {
        if cancel.is_cancelled() {
            return Err("stopped".into());
        }
        let log = log_dir.join(download_log(&s.name));
        let staged = if archives_fd.is_none() && is_dir(&dir_fd, &s.sha256)? {
            "cached"
        } else {
            let ex = runs.create()?;
            let result = (|| {
                let how = match &archives_fd {
                    Some(a) => cached_archive(s, a, &ex, &log)?,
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
    let listing = ex.join("listing");
    let r = runner(&tools.list(ex), &listing, ex, Phase::List);
    if let Some(why) = super::fetch::failure(&r, &listing) {
        return Err(format!("listing the archive: {why}"));
    }
    let mut text = String::new();
    open_regular(
        &open_dir(ex)?,
        "listing",
        LISTING_BYTES - 1,
        "the archive's listing",
    )?
    .read_to_string(&mut text)
    .map_err(|e| format!("the archive's listing: {e}"))?;
    check_listing(&text)?;
    let xlog = log_dir.join(extract_log(&s.name));
    let r = runner(&tools.extract(ex), &xlog, ex, Phase::Extract);
    if let Some(why) = super::fetch::failure(&r, &xlog) {
        return Err(format!("extract: {why} (log {})", extract_log(&s.name)));
    }
    contained(ex)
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
            hgl_ai_seatbelt::remove_at(&runs, &name, 0).map_err(|e| e.to_string())
        })();
        if let Err(e) = removed {
            tracing::warn!("removing a source run directory: {e}");
        }
    }
}

/// The unconfined modes' archive cache and run directories under `root`
/// (`sources/archives`, `sources/runs`).
pub(crate) fn plain_dirs(root: &Path) -> Result<(PathBuf, PathBuf), String> {
    let base = root.join("sources");
    let (archives, runs) = (base.join("archives"), base.join("runs"));
    for d in [&archives, &runs] {
        std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
    }
    Ok((archives, runs))
}

/// Make `dir` an empty directory: an earlier build's steps may have changed it. What
/// cannot be removed is moved aside.
pub(crate) fn fresh_dir(dir: &Path) -> Result<(), String> {
    let parent = dir.parent().ok_or("the source directory has no parent")?;
    let name = dir
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("the source directory has no name")?;
    std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    let pfd = open_dir(parent)?;
    if kind(&pfd, name)?.is_some() {
        let c = std::ffi::CString::new(name).map_err(|e| e.to_string())?;
        if let Err(e) = hgl_ai_seatbelt::remove_at(&pfd, &c, 0) {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default();
            let aside = format!("{name}.old-{nanos}");
            tracing::warn!("removing {}: {e}; moved aside as {aside}", dir.display());
            rustix::fs::renameat(&pfd, name, &pfd, aside.as_str())
                .map_err(|e| format!("{}: {e}", dir.display()))?;
        }
    }
    std::fs::create_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))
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
        let (archives, runs) = plain_dirs(dir.path()).unwrap();
        let shared = dir.path().join("shared");
        let logs = dir.path().join("logs");
        for d in [&shared, &logs] {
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
        move |_, log, run, phase| {
            seen.borrow_mut().push(phase);
            match phase {
                Phase::Download => fs::write(run.join("archive"), bytes).unwrap(),
                Phase::List => {
                    assert_eq!(fs::read(run.join("archive")).unwrap(), bytes);
                    fs::write(log, LISTING).unwrap();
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

    /// A per-build stage into a fresh `out`.
    fn per_build(
        f: &Fixture,
        out: &str,
        runner: &mut Script<'_>,
    ) -> Result<Vec<(String, String)>, String> {
        let out = f.dir.path().join(out);
        fresh_dir(&out).unwrap();
        stage(
            &[date()],
            &Store::PerBuild {
                archives: &f.archives,
                out: &out,
            },
            &tools(false),
            &mut PlainRuns(f.runs.clone()),
            &f.logs,
            &Cancel::default(),
            runner,
        )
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
        let a = per_build(&f, "build-a", &mut scripted(ARCHIVE, &seen)).unwrap();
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
        let b = per_build(&f, "build-b", &mut scripted(ARCHIVE, &seen)).unwrap();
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
        // The same build directory again: its earlier tree is replaced.
        let seen = RefCell::new(Vec::new());
        let again = per_build(&f, "build-a", &mut scripted(ARCHIVE, &seen)).unwrap();
        assert_eq!(
            fs::read_to_string(PathBuf::from(&again[0].1).join("date-3.0.4/CMakeLists.txt"))
                .unwrap(),
            "project(date)\n"
        );
        assert!(entries(&f.runs).is_empty());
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
        let e = shared(&f, &mut |_, log, run, phase| {
            match phase {
                Phase::Download => fs::write(run.join("archive"), ARCHIVE).unwrap(),
                Phase::List => fs::write(log, LISTING).unwrap(),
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
        shared(f, &mut |_, log, run, phase| {
            match phase {
                Phase::Download => fs::write(run.join("archive"), ARCHIVE).unwrap(),
                Phase::List => fs::write(log, LISTING).unwrap(),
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
        let ok_trees: [&dyn Fn(&Path); 5] = [
            &|top| symlink("sub/file", top.join("rel")).unwrap(),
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
        let bad: [(Make<'_>, &str); 10] = [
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
                    for _ in 0..TREE_DEPTH {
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
        check_listing(gnu).unwrap();
        check_listing(LISTING).unwrap();
        let bsd = |mode: &str, size: u64, name: &str| {
            format!("{mode}  0 root   root   {size} May 28  2025 {name}\n")
        };
        let deep = format!("d/{}", "x/".repeat(TREE_DEPTH));
        let bad = [
            (
                bsd("prw-r--r--", 0, "fifo"),
                "not a file, directory or link",
            ),
            (bsd("crw-r--r--", 0, "dev"), "not a file, directory or link"),
            (bsd("-rw-r--r--", 1, "/etc/x"), "outside the tree"),
            (bsd("-rw-r--r--", 1, "a/../../x"), "outside the tree"),
            (bsd("-rw-r--r--", TREE_BYTES + 1, "big"), "bytes"),
            (bsd("drwxr-xr-x", 0, &deep), "deeper than"),
            (
                "tar: Error opening archive\n".to_string(),
                "not a listing line",
            ),
        ];
        for (text, want) in bad {
            let e = check_listing(&text).unwrap_err();
            assert!(e.contains(want), "{want}: {e}");
        }
        let many: String = (0..=TREE_ENTRIES)
            .map(|i| bsd("-rw-r--r--", 0, &format!("f{i}")))
            .collect();
        assert!(check_listing(&many).unwrap_err().contains("entries"));

        // A refused listing: nothing is extracted or staged.
        let f = fixture();
        let mut seen = Vec::new();
        let e = shared(&f, &mut |_, log, run, phase| {
            seen.push(phase);
            match phase {
                Phase::Download => fs::write(run.join("archive"), ARCHIVE).unwrap(),
                _ => fs::write(log, bsd("-rw-r--r--", TREE_BYTES + 1, "big")).unwrap(),
            }
            ok()
        })
        .unwrap_err();
        assert!(e.starts_with("source date: the archive's listing"), "{e}");
        assert_eq!(seen, [Phase::Download, Phase::List]);
        assert!(entries(&f.shared).is_empty());
        assert!(entries(&f.runs).is_empty());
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
            for n in [download_log(name), extract_log(name)] {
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

    /// The real tar (bsdtar or GNU tar) lists and extracts an archive made here; the
    /// listing parses, the tree is installed per build, and nothing is left in `runs/`.
    #[cfg(feature = "integration-tests")]
    #[test]
    fn a_real_archive_is_extracted_and_installed() {
        let f = fixture();
        let made = f.dir.path().join("made");
        fs::create_dir_all(made.join("date-3.0.4/include")).unwrap();
        fs::write(made.join("date-3.0.4/include/date.h"), "// date\n").unwrap();
        std::os::unix::fs::symlink("include/date.h", made.join("date-3.0.4/date.h")).unwrap();
        let archive = f.dir.path().join("date.tar.gz");
        let st = Command::new("tar")
            .arg("-czf")
            .arg(&archive)
            .arg("-C")
            .arg(&made)
            .arg("date-3.0.4")
            .status()
            .unwrap();
        assert!(st.success());
        let bytes = fs::read(&archive).unwrap();
        let src = Source {
            sha256: sum(&bytes),
            ..date()
        };
        let tools = Tools {
            curl: "/unused".into(),
            tar: crate::exec::local::find_on_path("tar").unwrap(),
            profiled: false,
        };
        let cancel = Cancel::default();
        let mut runner = |cmd: &Command, log: &Path, run: &Path, phase| match phase {
            Phase::Download => {
                fs::write(run.join("archive"), &bytes).unwrap();
                ok()
            }
            _ => crate::exec::local::run_capped_piped(
                cmd,
                hgl_ai_cap::CapSpec::new(1 << 30).with_time(std::time::Duration::from_secs(60)),
                log,
                &cancel,
            ),
        };
        let out = f.dir.path().join("out");
        fresh_dir(&out).unwrap();
        let env = stage(
            std::slice::from_ref(&src),
            &Store::PerBuild {
                archives: &f.archives,
                out: &out,
            },
            &tools,
            &mut PlainRuns(f.runs.clone()),
            &f.logs,
            &cancel,
            &mut runner,
        )
        .unwrap();
        let tree = PathBuf::from(&env[0].1);
        assert_eq!(
            fs::read_to_string(tree.join("date-3.0.4/date.h")).unwrap(),
            "// date\n"
        );
        assert!(entries(&f.runs).is_empty());
    }
}
