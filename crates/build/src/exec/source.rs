//! Recipe sources (hgl-ai#636): pinned archives (`[[source]]`) that steps read offline.
//! Before the first step, the build stages each source a planned step needs:
//! 1. A download child fetches the archive into a fresh run directory.
//! 2. The supervisor reads it there through a handle, following no link, and copies
//!    it into a second fresh run directory. It checks the SHA-256 on the way. A
//!    mismatch stops the build before anything parses the archive.
//! 3. An extract child unpacks the copy, without network. The supervisor then walks
//!    the tree through handles. It refuses anything but directories, regular files and
//!    links, a link that resolves outside the tree, and a file hard-linked outside it.
//! 4. The supervisor moves the extracted tree through directory handles to
//!    `sources/<sha256>`, as it removes a run directory: it resolves no path in the
//!    tree.
//!
//! Only that move writes `sources/`. A directory there is therefore complete and
//! checked, and a later build uses it without fetching. Two builds staging the same
//! archive race only on the move. The second finds the first's tree and discards its
//! own.
//!
//! On a profiled macOS builder, both children run under the fetch profile with only
//! their run directory writable. `sources/` is the fetch cache's (supervisor-only, read
//! only to steps). This host's other modes run the children unconfined, with
//! `<builder root>/sources/` as the root.

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command;

use super::fetch::Runs;
use super::{Cancel, StepRun};
use crate::recipe::{Source, source_var};

/// The largest archive staged.
pub(crate) const ARCHIVE_BYTES: u64 = 1 << 30;

/// The two children of a source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    /// With network: writes the run directory's `archive`.
    Download,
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
        if self.profiled {
            let mut v = hgl_ai_seatbelt::fetch_env::base(run);
            // LibreSSL, which reads the granted bundle, not Secure Transport's trust daemon.
            v.push(("CURL_SSL_BACKEND", "openssl".into()));
            v
        } else {
            vec![
                ("HOME", run.join("home").into_os_string()),
                ("TMPDIR", run.as_os_str().to_owned()),
            ]
        }
    }

    pub(crate) fn download(&self, s: &Source, run: &Path) -> Command {
        let mut cmd = hgl_ai_seatbelt::fetch_env::command(&self.curl, run, &self.vars(run));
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

    pub(crate) fn extract(&self, run: &Path) -> Command {
        let mut cmd = hgl_ai_seatbelt::fetch_env::command(&self.tar, run, &self.vars(run));
        cmd.args(["-x", "--no-same-owner", "-f"])
            .arg(run.join("archive"))
            .arg("-C")
            .arg(run.join("tree"));
        cmd
    }
}

type Fd = std::os::fd::OwnedFd;

const DIR: rustix::fs::OFlags = rustix::fs::OFlags::DIRECTORY
    .union(rustix::fs::OFlags::NOFOLLOW)
    .union(rustix::fs::OFlags::CLOEXEC);

fn open_dir(path: &Path) -> Result<Fd, String> {
    rustix::fs::openat(rustix::fs::CWD, path, DIR, rustix::fs::Mode::empty())
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// Whether `name` in `dir` is a directory, not following a link.
fn is_dir(dir: &Fd, name: &str) -> Result<bool, String> {
    use rustix::fs::{AtFlags, FileType, statat};
    match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => Ok(FileType::from_raw_mode(st.st_mode) == FileType::Directory),
        Err(rustix::io::Errno::NOENT) => Ok(false),
        Err(e) => Err(format!("{name}: {e}")),
    }
}

/// Copy `from/archive` (a child wrote it) to `to/archive` (fresh, before its child
/// starts), and check that its SHA-256 is `want`. Opens no link and reads no more than
/// [`ARCHIVE_BYTES`].
fn copy_checked(from: &Path, to: &Path, want: &str) -> Result<(), String> {
    use rustix::fs::{FileType, Mode, OFlags, fstat, openat};
    use sha2::Digest as _;
    let src_dir = open_dir(from)?;
    let fd = openat(
        &src_dir,
        "archive",
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| format!("the download: {e}"))?;
    let st = fstat(&fd).map_err(|e| format!("the download: {e}"))?;
    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
        return Err("the download is not a regular file".into());
    }
    if st.st_size as u64 > ARCHIVE_BYTES {
        return Err(format!("the download is larger than {ARCHIVE_BYTES} bytes"));
    }
    let dst_dir = open_dir(to)?;
    let out = openat(
        &dst_dir,
        "archive",
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )
    .map_err(|e| format!("copying the download: {e}"))?;
    let mut input = std::fs::File::from(fd).take(ARCHIVE_BYTES + 1);
    let mut output = std::fs::File::from(out);
    let mut hash = sha2::Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    let mut total = 0u64;
    loop {
        let n = input
            .read(&mut buf)
            .map_err(|e| format!("reading the download: {e}"))?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > ARCHIVE_BYTES {
            return Err(format!("the download is larger than {ARCHIVE_BYTES} bytes"));
        }
        hash.update(&buf[..n]);
        output
            .write_all(&buf[..n])
            .map_err(|e| format!("copying the download: {e}"))?;
    }
    let got = hex::encode(hash.finalize());
    if got != want {
        return Err(format!(
            "sha256 {got} of the download does not match the recipe's {want}"
        ));
    }
    Ok(())
}

/// The most entries, and the deepest directory, an extracted tree may have.
const TREE_ENTRIES: usize = 500_000;
const TREE_DEPTH: usize = 64;
/// The most links followed resolving one link's target, as the kernel's limit.
const LINK_HOPS: usize = 40;

/// What a tree entry is, by its path relative to the tree.
enum Entry {
    Dir,
    File,
    Link(String),
}

/// Check that the extracted tree `run/tree` stays inside itself. Only directories,
/// regular files and links can appear in it. Every link must resolve inside the tree,
/// following the tree's other links as the kernel would. No regular file may have
/// a hard link outside the tree. Reads through handles only and follows no link.
fn contained(run: &Path) -> Result<(), String> {
    use rustix::fs::{Mode, openat};
    let dir = open_dir(run)?;
    let tree =
        openat(&dir, "tree", DIR, Mode::empty()).map_err(|e| format!("the extracted tree: {e}"))?;
    let mut entries = std::collections::BTreeMap::new();
    let mut inodes = std::collections::BTreeMap::new();
    walk(&tree, &mut Vec::new(), &mut entries, &mut inodes)?;
    if let Some(path) = inodes
        .values()
        .find(|(nlink, seen, _)| nlink > seen)
        .map(|(_, _, path)| path)
    {
        return Err(format!(
            "the extracted {path} has a hard link outside the tree"
        ));
    }
    for (path, entry) in &entries {
        if let Entry::Link(target) = entry {
            let mut at: Vec<String> = path.split('/').map(String::from).collect();
            at.pop();
            resolve(&entries, at, target)
                .map_err(|why| format!("the extracted link {path} {why}"))?;
        }
    }
    Ok(())
}

type Inodes = std::collections::BTreeMap<(u64, u64), (u64, u64, String)>;

fn walk(
    dir: &Fd,
    at: &mut Vec<String>,
    entries: &mut std::collections::BTreeMap<String, Entry>,
    inodes: &mut Inodes,
) -> Result<(), String> {
    use rustix::fs::{AtFlags, FileType, Mode, openat, readlinkat, statat};
    if at.len() > TREE_DEPTH {
        return Err(format!("the extracted tree is deeper than {TREE_DEPTH}"));
    }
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
        if entries.len() >= TREE_ENTRIES {
            return Err(format!(
                "the extracted tree has more than {TREE_ENTRIES} entries"
            ));
        }
        let st = statat(dir, n.as_c_str(), AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|e| format!("{path}: {e}"))?;
        match FileType::from_raw_mode(st.st_mode) {
            FileType::Directory => {
                entries.insert(path, Entry::Dir);
                let sub = openat(dir, n.as_c_str(), DIR, Mode::empty())
                    .map_err(|e| format!("{}: {e}", at.join("/")))?;
                walk(&sub, at, entries, inodes)?;
            }
            FileType::RegularFile => {
                let seen = inodes
                    .entry((st.st_dev as u64, st.st_ino as u64))
                    .or_insert((st.st_nlink as u64, 0, path.clone()));
                seen.1 += 1;
                entries.insert(path, Entry::File);
            }
            FileType::Symlink => {
                let target = readlinkat(dir, n.as_c_str(), Vec::new())
                    .map_err(|e| format!("{path}: {e}"))?;
                let target = target
                    .to_str()
                    .map_err(|_| format!("the extracted link {path} is not UTF-8"))?
                    .to_owned();
                entries.insert(path, Entry::Link(target));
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
/// would, through the tree's own links. Fails when it is absolute, climbs above the
/// tree, or loops.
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
                if let Some(Entry::Link(t)) = entries.get(&at.join("/")) {
                    hops += 1;
                    if hops > LINK_HOPS || t.starts_with('/') {
                        return Err(if hops > LINK_HOPS {
                            "loops".into()
                        } else {
                            "leads to an absolute link".into()
                        });
                    }
                    at.pop();
                    for part in t.split('/').rev() {
                        rest.push_front(part.to_owned());
                    }
                }
            }
        }
    }
    Ok(())
}

/// Move `run/tree` (the extract child has exited) to `sources/<sha>` through handles.
/// When another build moved its tree there first, that one stays.
fn install(run: &Path, sources: &Fd, sha: &str) -> Result<(), String> {
    use rustix::io::Errno;
    let dir = open_dir(run)?;
    if !is_dir(&dir, "tree")? {
        return Err("the extracted tree is not a directory".into());
    }
    match rustix::fs::renameat(&dir, "tree", sources, sha) {
        Ok(()) => Ok(()),
        Err(Errno::EXIST | Errno::NOTEMPTY) if is_dir(sources, sha)? => Ok(()),
        Err(e) => Err(format!("installing the extracted tree: {e}")),
    }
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

/// The log of source `name`'s phase in a build's log directory.
pub(crate) fn log_name(name: &str, phase: Phase) -> String {
    match phase {
        Phase::Download => format!("fetch-source-{name}.log"),
        Phase::Extract => format!("fetch-source-{name}-extract.log"),
    }
}

/// Stage `wanted` under `sources` (a directory only the supervisor writes), each child
/// in a fresh run directory from `runs`. Returns each source's variable and directory,
/// for every step. Stops at the first source that does not stage.
pub(crate) fn stage(
    wanted: &[Source],
    sources: &Path,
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
    let sources_fd = open_dir(sources).map_err(|e| format!("the source cache: {e}"))?;
    for s in wanted {
        if cancel.is_cancelled() {
            return Err("stopped".into());
        }
        let log = log_dir.join(log_name(&s.name, Phase::Download));
        let tree = sources.join(&s.sha256);
        if is_dir(&sources_fd, &s.sha256)? {
            note(&log, &format!("{}: cached, sha256 {}", s.name, s.sha256));
        } else {
            one(s, &sources_fd, tools, runs, log_dir, &log, runner)
                .map_err(|e| format!("source {}: {e}", s.name))?;
            note(
                &log,
                &format!("{}: fetched and staged, sha256 {}", s.name, s.sha256),
            );
        }
        out.push((source_var(&s.name), tree.display().to_string()));
    }
    Ok(out)
}

fn one(
    s: &Source,
    sources: &Fd,
    tools: &Tools,
    runs: &mut dyn Runs,
    log_dir: &Path,
    log: &Path,
    runner: &mut Runner<'_>,
) -> Result<(), String> {
    let ex = runs.create()?;
    let result = (|| {
        let dl = runs.create()?;
        let got = (|| {
            std::fs::create_dir(dl.join("home")).map_err(|e| format!("the run directory: {e}"))?;
            let r = runner(&tools.download(s, &dl), log, &dl, Phase::Download);
            if let Some(why) = super::fetch::failure(&r, log) {
                return Err(format!(
                    "download: {why} (log {})",
                    log_name(&s.name, Phase::Download)
                ));
            }
            copy_checked(&dl, &ex, &s.sha256)
        })();
        runs.remove(&dl);
        got?;
        for d in ["home", "tree"] {
            std::fs::create_dir(ex.join(d)).map_err(|e| format!("the run directory: {e}"))?;
        }
        let xlog = log_dir.join(log_name(&s.name, Phase::Extract));
        let r = runner(&tools.extract(&ex), &xlog, &ex, Phase::Extract);
        if let Some(why) = super::fetch::failure(&r, &xlog) {
            return Err(format!(
                "extract: {why} (log {})",
                log_name(&s.name, Phase::Extract)
            ));
        }
        contained(&ex)?;
        install(&ex, sources, &s.sha256)
    })();
    runs.remove(&ex);
    result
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

/// The unconfined modes' source root under `root` (`sources/trees`, `sources/runs`).
pub(crate) fn plain_dirs(root: &Path) -> Result<(PathBuf, PathBuf), String> {
    let base = root.join("sources");
    let (trees, runs) = (base.join("trees"), base.join("runs"));
    for d in [&trees, &runs] {
        std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
    }
    Ok((trees, runs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::fs;

    const ARCHIVE: &[u8] = b"pretend archive";

    fn sum(bytes: &[u8]) -> String {
        use sha2::Digest as _;
        hex::encode(sha2::Sha256::digest(bytes))
    }

    struct Fixture {
        dir: tempfile::TempDir,
        sources: PathBuf,
        runs: PathBuf,
        logs: PathBuf,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let (sources, runs) = plain_dirs(dir.path()).unwrap();
        let logs = dir.path().join("logs");
        fs::create_dir_all(&logs).unwrap();
        Fixture {
            dir,
            sources,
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

    /// A scripted download of `bytes` and an extraction into `tree/date-3.0.4/`.
    fn scripted<'a>(
        bytes: &'a [u8],
        seen: &'a RefCell<Vec<Phase>>,
    ) -> impl FnMut(&Command, &Path, &Path, Phase) -> StepRun + 'a {
        move |_, _, run, phase| {
            seen.borrow_mut().push(phase);
            match phase {
                Phase::Download => fs::write(run.join("archive"), bytes).unwrap(),
                Phase::Extract => {
                    assert_eq!(fs::read(run.join("archive")).unwrap(), bytes);
                    let top = run.join("tree/date-3.0.4");
                    fs::create_dir_all(&top).unwrap();
                    fs::write(top.join("CMakeLists.txt"), "project(date)\n").unwrap();
                }
            }
            ok()
        }
    }

    fn stage_one(
        f: &Fixture,
        runner: &mut dyn FnMut(&Command, &Path, &Path, Phase) -> StepRun,
    ) -> Result<Vec<(String, String)>, String> {
        stage(
            &[date()],
            &f.sources,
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
        fs::read_to_string(f.logs.join("fetch-source-date.log")).unwrap_or_default()
    }

    /// The first build downloads, checks and extracts; the next uses the staged tree
    /// and starts no child.
    #[test]
    fn a_source_is_staged_once_then_reused() {
        let f = fixture();
        let seen = RefCell::new(Vec::new());
        let env = stage_one(&f, &mut scripted(ARCHIVE, &seen)).unwrap();
        let tree = f.sources.join(sum(ARCHIVE));
        assert_eq!(
            env,
            [("HGL_AI_SOURCE_DATE".to_string(), tree.display().to_string())]
        );
        assert!(tree.join("date-3.0.4/CMakeLists.txt").is_file());
        assert_eq!(*seen.borrow(), [Phase::Download, Phase::Extract]);
        assert!(entries(&f.runs).is_empty(), "{:?}", entries(&f.runs));
        assert!(log(&f).contains("date: fetched and staged"), "{}", log(&f));

        let seen = RefCell::new(Vec::new());
        let again = stage_one(&f, &mut scripted(ARCHIVE, &seen)).unwrap();
        assert_eq!(again, env);
        assert!(seen.borrow().is_empty());
        assert!(log(&f).contains("date: cached"), "{}", log(&f));
    }

    /// A download that does not match the recipe's digest is never extracted or staged.
    #[test]
    fn a_mismatched_download_is_never_extracted() {
        let f = fixture();
        let seen = RefCell::new(Vec::new());
        let e = stage_one(&f, &mut scripted(b"tampered", &seen)).unwrap_err();
        assert!(e.starts_with("source date: sha256 "), "{e}");
        assert!(e.contains("does not match the recipe's"), "{e}");
        assert_eq!(*seen.borrow(), [Phase::Download]);
        assert!(entries(&f.sources).is_empty());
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
        let e = stage_one(&f, &mut |_, _, run, phase| {
            seen.push(phase);
            std::os::unix::fs::symlink(&outside, run.join("archive")).unwrap();
            ok()
        })
        .unwrap_err();
        assert!(e.starts_with("source date: the download"), "{e}");
        assert_eq!(seen, [Phase::Download]);
        assert!(entries(&f.sources).is_empty());
    }

    /// An extracted tree replaced by a link is not installed: `sources/` never holds a
    /// link a step would follow.
    #[test]
    fn a_linked_tree_is_not_installed() {
        let f = fixture();
        let elsewhere = f.dir.path().join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        let e = stage_one(&f, &mut |_, _, run, phase| {
            match phase {
                Phase::Download => fs::write(run.join("archive"), ARCHIVE).unwrap(),
                Phase::Extract => {
                    fs::remove_dir(run.join("tree")).unwrap();
                    std::os::unix::fs::symlink(&elsewhere, run.join("tree")).unwrap();
                }
            }
            ok()
        })
        .unwrap_err();
        assert!(e.starts_with("source date: the extracted tree: "), "{e}");
        assert!(entries(&f.sources).is_empty());
        assert!(entries(&f.runs).is_empty());
    }

    /// Stage an archive whose extraction `make` lays out under `tree/`.
    fn extracted(f: &Fixture, make: &dyn Fn(&Path)) -> Result<Vec<(String, String)>, String> {
        stage_one(f, &mut |_, _, run, phase| {
            match phase {
                Phase::Download => fs::write(run.join("archive"), ARCHIVE).unwrap(),
                Phase::Extract => {
                    fs::create_dir_all(run.join("tree/top/sub")).unwrap();
                    fs::write(run.join("tree/top/sub/file"), "x").unwrap();
                    make(&run.join("tree/top"));
                }
            }
            ok()
        })
    }

    /// The controller's #636 condition: extracted paths and links stay inside the tree.
    /// Links resolve through the tree's own links as the kernel would, so a link
    /// through another link that climbs out is refused. Nothing refused is staged.
    #[test]
    fn an_extracted_tree_stays_inside_itself() {
        use std::os::unix::fs::symlink;
        let ok_trees: [&dyn Fn(&Path); 4] = [
            &|top| symlink("sub/file", top.join("rel")).unwrap(),
            &|top| symlink("../top/sub", top.join("up-and-back")).unwrap(),
            &|top| symlink("missing/../sub", top.join("dangling-part")).unwrap(),
            &|top| fs::hard_link(top.join("sub/file"), top.join("again")).unwrap(),
        ];
        for make in ok_trees {
            let f = fixture();
            extracted(&f, make).unwrap();
            assert_eq!(entries(&f.sources).len(), 1);
        }
        let outside = tempfile::tempdir().unwrap();
        let outside_file = outside.path().join("secret");
        fs::write(&outside_file, "s").unwrap();
        type Make<'a> = &'a dyn Fn(&Path);
        let bad: [(Make<'_>, &str); 7] = [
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
        ];
        for (make, want) in bad {
            let f = fixture();
            let e = extracted(&f, make).unwrap_err();
            assert!(e.starts_with("source date: the extracted "), "{e}");
            assert!(e.contains(want), "{want}: {e}");
            assert!(entries(&f.sources).is_empty());
            assert!(entries(&f.runs).is_empty());
        }
    }

    /// Two builds stage one archive at once: the first tree moved into place stays and
    /// the second build uses it.
    #[test]
    fn a_concurrent_stage_keeps_the_first_tree() {
        let f = fixture();
        let first = f.sources.join(sum(ARCHIVE));
        let seen = RefCell::new(Vec::new());
        let mut script = scripted(ARCHIVE, &seen);
        let env = stage_one(&f, &mut |cmd, log, run, phase| {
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
        let e = stage_one(&f, &mut |_, _, _, _| exit(22)).unwrap_err();
        assert!(
            e.starts_with("source date: download: exit 22")
                && e.ends_with("(log fetch-source-date.log)"),
            "{e}"
        );
        let e = stage_one(&f, &mut |_, _, run, phase| {
            if phase == Phase::Download {
                fs::write(run.join("archive"), ARCHIVE).unwrap();
                ok()
            } else {
                exit(1)
            }
        })
        .unwrap_err();
        assert!(e.starts_with("source date: extract: exit 1"), "{e}");
        assert!(e.ends_with("(log fetch-source-date-extract.log)"), "{e}");
        assert!(entries(&f.sources).is_empty());
        assert!(entries(&f.runs).is_empty());
    }

    fn args(cmd: &Command) -> Vec<String> {
        cmd.get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    /// Both children start from `env -i` in their run directory. The download stays on
    /// https: through redirects, reads no .curlrc and, under the profile, uses the
    /// granted CA bundle through LibreSSL.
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

            let x = args(&t.extract(run));
            let tar = x.iter().position(|v| v == "/fixture/bin/tar").unwrap();
            assert_eq!(
                x[tar + 1..],
                [
                    "-x",
                    "--no-same-owner",
                    "-f",
                    &run.join("archive").display().to_string(),
                    "-C",
                    &run.join("tree").display().to_string()
                ]
            );
        }
    }

    /// hgl-ai#611: `build log` reads every log the staging writes.
    #[test]
    fn source_logs_are_fetch_logs() {
        for phase in [Phase::Download, Phase::Extract] {
            for name in ["date", "catch2", "a_b-c"] {
                let n = log_name(name, phase);
                assert!(super::super::fetch::is_fetch_log(&n), "{n}");
            }
        }
        for n in [
            "fetch-source-.log",
            "fetch-source-../x.log",
            "fetch-source-A.log",
        ] {
            assert!(!super::super::fetch::is_fetch_log(n), "{n}");
        }
    }

    /// The real extraction (bsdtar or GNU tar) of an archive made here, installed and
    /// reused; nothing left in `runs/`.
    #[cfg(feature = "integration-tests")]
    #[test]
    fn a_real_archive_is_extracted_and_installed() {
        let f = fixture();
        let made = f.dir.path().join("made");
        fs::create_dir_all(made.join("date-3.0.4/include")).unwrap();
        fs::write(made.join("date-3.0.4/include/date.h"), "// date\n").unwrap();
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
            Phase::Extract => crate::exec::local::run_capped_piped(
                cmd,
                hgl_ai_cap::CapSpec::new(1 << 30).with_time(std::time::Duration::from_secs(60)),
                log,
                &cancel,
            ),
        };
        let env = stage(
            std::slice::from_ref(&src),
            &f.sources,
            &tools,
            &mut PlainRuns(f.runs.clone()),
            &f.logs,
            &cancel,
            &mut runner,
        )
        .unwrap();
        let tree = PathBuf::from(&env[0].1);
        assert_eq!(
            fs::read_to_string(tree.join("date-3.0.4/include/date.h")).unwrap(),
            "// date\n"
        );
        assert!(entries(&f.runs).is_empty());
    }
}
