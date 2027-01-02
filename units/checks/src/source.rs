//! Where a rule reads a tree from. v2's `crates/ci/src/common.rs`: `git`, `git_output`,
//! `at`, `tracked`, `nul_fields` and `optional`, moved; `CountCheck` and `rust_files`
//! are not carried (a baseline and a count check are v2's; the rules here have none).
//!
//! A tree is the checkout (git's tracked files, read from disk), a revision of it (read
//! with git), or the files that a request gives (`Mem`), so that a fixture is an example.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use anyhow::{Context, Result, bail};
use hgl_ai_kit::command::Ctx;
use serde_json::Value;
use tempfile::TempDir;

use crate::{
    change::{owner, usable},
    diff::{self, Diff},
    link::is_link,
    options::Options,
};

/// A tree of files, by their paths from the repository root with `/`.
pub trait Source {
    /// Every file of the tree by its exact name.
    fn path_bytes(&self) -> Result<Vec<Vec<u8>>>;
    /// Every file of the tree as lossy text, sorted.
    fn paths(&self) -> Result<Vec<String>> {
        let mut paths: Vec<_> = self
            .path_bytes()?
            .into_iter()
            .map(|path| String::from_utf8_lossy(&path).into_owned())
            .collect();
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
    /// A file as raw bytes, or `None` where the tree has none.
    fn read_bytes(&self, path: &str) -> Result<Option<Vec<u8>>>;
    /// A file as text (invalid UTF-8 read lossily), or `None` where the tree has none.
    fn read(&self, path: &str) -> Result<Option<String>> {
        Ok(self
            .read_bytes(path)?
            .map(|data| String::from_utf8_lossy(&data).into_owned()))
    }
    /// Whether `path` exists in the tree (as a file or a directory), without reading any
    /// file's content, following a link, or exposing Git metadata.
    fn exists(&self, path: &str) -> Result<bool>;
    /// Read a symlink target without following it. For request trees, callers interpret
    /// a file at a path reserved for a symlink as the target text.
    fn link_target(&self, path: &str) -> Result<Option<String>> {
        if self.exists(path)? {
            return Ok(None);
        }
        self.read(path)
    }
    /// The names of the directories under `units/` that hold a path of the tree.
    fn units(&self) -> Result<BTreeSet<String>> {
        Ok(self.paths()?.iter().filter_map(|p| unit_of(p)).collect())
    }
    /// The names of the directories under `libs/` that hold a path of the tree.
    fn libs(&self) -> Result<BTreeSet<String>> {
        Ok(self.paths()?.iter().filter_map(|p| lib_of(p)).collect())
    }
}

/// Whether `path` names Git repository metadata (`.git`, case-insensitively on any segment).
fn has_git_metadata(path: &str) -> bool {
    path.split('/').any(|p| p.eq_ignore_ascii_case(".git"))
}

/// Each Git component must still be one ordinary name when pushed onto the
/// checkout root. Git revisions and in-memory trees do not use host path syntax.
pub(crate) fn checkout_path(path: &str) -> bool {
    usable(path)
        && !has_git_metadata(path)
        && !path.contains('\0')
        && (!cfg!(windows) || path.split('/').all(windows_component))
}

fn windows_component(part: &str) -> bool {
    if part.ends_with(['.', ' '])
        || part.contains(['\\', ':', '<', '>', '"', '|', '?', '*'])
        || part.bytes().any(|b| b < 32)
        || part.eq_ignore_ascii_case("git~1")
    {
        return false;
    }
    // Device names also apply before an extension, even in a subdirectory.
    let stem = part
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_ascii_lowercase();
    !matches!(
        stem.as_str(),
        "con" | "prn" | "aux" | "nul" | "conin$" | "conout$"
    ) && !matches!(
        stem.strip_prefix("com")
            .or_else(|| stem.strip_prefix("lpt")),
        Some("1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
    )
}

/// Whether a metadata lookup error means no such path can exist on this host (absent,
/// not a directory, invalid path bytes, or an overlong component/path), as opposed to a
/// genuine I/O or permission error.
fn absent_path_error(err: &std::io::Error) -> bool {
    #[cfg(target_os = "linux")]
    let invalid_name = err.raw_os_error() == Some(36);
    #[cfg(target_os = "macos")]
    let invalid_name = err.raw_os_error() == Some(63);
    // An overlong NTFS component can give ERROR_INVALID_NAME (123) as well
    // as ERROR_FILENAME_EXCED_RANGE (206).
    #[cfg(windows)]
    let invalid_name = matches!(err.raw_os_error(), Some(123 | 206));
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    let invalid_name = false;

    invalid_name
        || matches!(
            err.kind(),
            std::io::ErrorKind::NotFound
                | std::io::ErrorKind::NotADirectory
                | std::io::ErrorKind::InvalidInput
        )
}

fn unit_of(path: &str) -> Option<String> {
    owner(path).strip_prefix("units/").map(str::to_owned)
}

fn lib_of(path: &str) -> Option<String> {
    owner(path).strip_prefix("libs/").map(str::to_owned)
}

/// For each `git diff`: a submodule's pin counts, also where `.gitmodules` or the
/// configuration says to ignore the submodule. Edits inside it are not this repository's.
pub const COUNT_PINS: &str = "--ignore-submodules=dirty";

fn command(root: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("git");
    command.arg("-C").arg(root).args(args);
    command
}

fn run(mut command: Command, args: &[&str]) -> Result<Output> {
    command
        .output()
        .with_context(|| format!("git {}", args.join(" ")))
}

pub fn git_output(root: &Path, args: &[&str]) -> Result<Output> {
    run(command(root, args), args)
}

pub fn git(root: &Path, args: &[&str]) -> Result<String> {
    text(git_output(root, args)?, args)
}

pub(crate) fn git_bytes(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    bytes(git_output(root, args)?, args)
}

pub(crate) fn nul_byte_fields(output: &[u8]) -> impl Iterator<Item = &[u8]> {
    output
        .split_inclusive(|&byte| byte == 0)
        .map(|field| field.strip_suffix(b"\0").unwrap_or(field))
}

fn text(output: Output, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8_lossy(&bytes(output, args)?).into_owned())
}

fn bytes(output: Output, args: &[&str]) -> Result<Vec<u8>> {
    if !output.status.success() {
        bail!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim_end()
        );
    }
    Ok(output.stdout)
}

/// Git on a checkout whose object store may be read-only, as in a builder's sandbox. What a
/// command writes goes to a store of its own, which goes with this value.
pub struct Replay<'a> {
    root: &'a Path,
    store: TempDir,
}

impl<'a> Replay<'a> {
    pub fn new(root: &'a Path) -> Result<Self> {
        let args = [
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "objects",
        ];
        let objects = git(root, &args)?;
        let store = tempfile::tempdir().context("make an object store for git")?;
        let info = store.path().join("info");
        fs::create_dir(&info)
            .and_then(|()| fs::write(info.join("alternates"), objects))
            .with_context(|| format!("write {}", info.display()))?;
        Ok(Self { root, store })
    }

    pub fn output(&self, args: &[&str]) -> Result<Output> {
        let mut command = command(self.root, args);
        command.env("GIT_OBJECT_DIRECTORY", self.store.path());
        run(command, args)
    }

    pub fn git(&self, args: &[&str]) -> Result<String> {
        text(self.output(args)?, args)
    }

    /// A blob at `tree_ish:path` in this replay store, or `None` where absent or non-blob.
    pub fn at(&self, tree_ish: &str, path: &str) -> Result<Option<String>> {
        let bytes = blob_at(
            |args| self.git(args),
            |args| self.output(args),
            tree_ish,
            path,
        )?;
        Ok(bytes.map(|b| String::from_utf8_lossy(&b).into_owned()))
    }
}

/// Read a blob at `commit:path` using `ls-tree` and `cat-file`, returning `None` where absent
/// or non-blob.
fn blob_at(
    run_git: impl Fn(&[&str]) -> Result<String>,
    run_output: impl Fn(&[&str]) -> Result<Output>,
    commit: &str,
    path: &str,
) -> Result<Option<Vec<u8>>> {
    let listed = run_git(&["--literal-pathspecs", "ls-tree", "-z", commit, "--", path])?;
    let Some(entry) = nul_fields(&listed).next() else {
        return Ok(None);
    };
    // `<mode> SP <type> SP <object> TAB <name>`: only a blob is a file (a directory or a
    // submodule at the path is none).
    let Some((meta, name)) = entry.split_once('\t') else {
        bail!("git ls-tree {commit} {path}: unreadable entry");
    };
    if name != path {
        return Ok(None);
    }
    let mut meta = meta.split(' ');
    let (Some(_mode), Some(kind), Some(object)) = (meta.next(), meta.next(), meta.next()) else {
        bail!("git ls-tree {commit} {path}: unreadable entry");
    };
    if kind != "blob" {
        return Ok(None);
    }
    let out = run_output(&["cat-file", "blob", object])?;
    if !out.status.success() {
        bail!(
            "git cat-file blob {object} ({commit}:{path}): {}",
            String::from_utf8_lossy(&out.stderr).trim_end()
        );
    }
    Ok(Some(out.stdout))
}

/// A file at a commit as raw bytes, or `None` where the commit has none. Absence is git's
/// word, from `ls-tree`; a blob that is listed and cannot be read, or a commit that cannot
/// be listed, is an error (the check could not judge), never an absence.
fn at_bytes(root: &Path, commit: &str, path: &str) -> Result<Option<Vec<u8>>> {
    blob_at(
        |args| git(root, args),
        |args| git_output(root, args),
        commit,
        path,
    )
}

/// A file at a commit, or `None` where the commit has none. Absence is git's word, from
/// `ls-tree`; a blob that is listed and cannot be read, or a commit that cannot be
/// listed, is an error (the check could not judge), never an absence.
pub fn at(root: &Path, commit: &str, path: &str) -> Result<Option<String>> {
    Ok(at_bytes(root, commit, path)?.map(|b| String::from_utf8_lossy(&b).into_owned()))
}

pub fn nul_fields(output: &str) -> impl Iterator<Item = &str> {
    output.split_terminator('\0')
}

/// The tracked files of the checkout, read from disk.
pub struct Checkout(pub PathBuf);

impl Source for Checkout {
    fn path_bytes(&self) -> Result<Vec<Vec<u8>>> {
        let out = git_bytes(&self.0, &["ls-files", "-z"])?;
        Ok(nul_byte_fields(&out).map(<[u8]>::to_vec).collect())
    }

    /// A symlink is read as git stores it, its target's text (a 120000 blob), and never
    /// followed: a link to a host file shows none of the host. A path that is not a plain
    /// repository path, or that runs through a link, is none.
    fn read_bytes(&self, path: &str) -> Result<Option<Vec<u8>>> {
        if !checkout_path(path) {
            return Ok(None);
        }
        let mut here = self.0.clone();
        let parts: Vec<&str> = path.split('/').collect();
        for (i, part) in parts.iter().enumerate() {
            here.push(part);
            let meta = match fs::symlink_metadata(&here) {
                Ok(meta) => meta,
                Err(e) if absent_path_error(&e) => return Ok(None),
                Err(e) => return Err(e).with_context(|| format!("read {path}")),
            };
            let last = i + 1 == parts.len();
            if is_link(&meta) {
                if !last || !meta.is_symlink() {
                    return Ok(None);
                }
                let target = fs::read_link(&here).with_context(|| format!("read {path}"))?;
                return Ok(Some(target.into_os_string().into_encoded_bytes()));
            }
            if last && !meta.is_file() {
                // A tracked directory (a submodule) is no file.
                return Ok(None);
            }
            if !last && !meta.is_dir() {
                return Ok(None);
            }
        }
        let data = fs::read(&here).with_context(|| format!("read {path}"))?;
        Ok(Some(data))
    }

    fn exists(&self, path: &str) -> Result<bool> {
        let want_dir = path.ends_with('/');
        let path = path.strip_suffix('/').unwrap_or(path);
        if !checkout_path(path) {
            return Ok(false);
        }
        let mut here = self.0.clone();
        let parts: Vec<&str> = path.split('/').collect();
        for (i, part) in parts.iter().enumerate() {
            here.push(part);
            let meta = match fs::symlink_metadata(&here) {
                Ok(meta) => meta,
                Err(e) if absent_path_error(&e) => return Ok(false),
                Err(e) => return Err(e).with_context(|| format!("stat {path}")),
            };
            if is_link(&meta) {
                return Ok(false);
            }
            let last = i + 1 == parts.len();
            if last {
                return Ok(meta.is_dir() || (!want_dir && meta.is_file()));
            }
            if !meta.is_dir() {
                return Ok(false);
            }
        }
        Ok(false)
    }

    /// Without what is in the index and gone from the disk, by git's own word: a submodule
    /// counts, and paths are compared as bytes, since two may be one as lossy text.
    fn units(&self) -> Result<BTreeSet<String>> {
        self.dirs_under("units/", unit_of)
    }

    fn libs(&self) -> Result<BTreeSet<String>> {
        self.dirs_under("libs/", lib_of)
    }
}

impl Checkout {
    fn dirs_under(
        &self,
        prefix: &str,
        extract: fn(&str) -> Option<String>,
    ) -> Result<BTreeSet<String>> {
        let list = |args: &[&str]| bytes(git_output(&self.0, args)?, args);
        let tracked = list(&["ls-files", "-z", "--", prefix])?;
        let gone = list(&[
            "diff",
            COUNT_PINS,
            "--no-renames",
            "--diff-filter=D",
            "--name-only",
            "-z",
            "--",
            prefix,
        ])?;
        let gone: BTreeSet<&[u8]> = gone.split(|b| *b == 0).collect();
        Ok(tracked
            .split(|b| *b == 0)
            .filter(|path| !gone.contains(path))
            .filter_map(|path| extract(&String::from_utf8_lossy(path)))
            .collect())
    }
}

/// The files of a commit, read with git.
pub struct Rev {
    pub root: PathBuf,
    pub commit: String,
}

impl Source for Rev {
    fn path_bytes(&self) -> Result<Vec<Vec<u8>>> {
        let out = git_bytes(
            &self.root,
            &["ls-tree", "-r", "-z", "--name-only", &self.commit],
        )?;
        Ok(nul_byte_fields(&out).map(<[u8]>::to_vec).collect())
    }

    fn read_bytes(&self, path: &str) -> Result<Option<Vec<u8>>> {
        if !usable(path) || has_git_metadata(path) {
            return Ok(None);
        }
        at_bytes(&self.root, &self.commit, path)
    }

    fn exists(&self, path: &str) -> Result<bool> {
        let want_dir = path.ends_with('/');
        let path = path.strip_suffix('/').unwrap_or(path);
        if !usable(path) || has_git_metadata(path) || path.contains('\0') {
            return Ok(false);
        }
        let listed = git(
            &self.root,
            &[
                "--literal-pathspecs",
                "ls-tree",
                "-z",
                &self.commit,
                "--",
                path,
            ],
        )?;
        let Some(entry) = nul_fields(&listed).next() else {
            return Ok(false);
        };
        let Some((meta, name)) = entry.split_once('\t') else {
            bail!("git ls-tree {} {path}: unreadable entry", self.commit);
        };
        if name != path {
            return Ok(false);
        }
        let mut parts = meta.split(' ');
        let (Some(mode), Some(kind)) = (parts.next(), parts.next()) else {
            bail!("git ls-tree {} {path}: unreadable entry", self.commit);
        };
        Ok(match kind {
            "tree" => true,
            "blob" => !want_dir && mode != "120000",
            _ => false,
        })
    }
}

/// The files that a request gives.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Mem(pub BTreeMap<String, String>);

impl Mem {
    pub fn new<P: Into<String>, T: Into<String>>(files: impl IntoIterator<Item = (P, T)>) -> Self {
        Self(
            files
                .into_iter()
                .map(|(p, t)| (p.into(), t.into()))
                .collect(),
        )
    }

    /// A tree from the JSON object of a request: each value is a file's text.
    pub fn from_value(what: &str, value: &Value) -> Result<Self> {
        let Value::Object(map) = value else {
            bail!("the request's {what} is not an object of file texts");
        };
        let mut files = BTreeMap::new();
        for (path, text) in map {
            let Value::String(text) = text else {
                bail!("the request's {what} has a file that is not text: {path}");
            };
            files.insert(path.clone(), text.clone());
        }
        Ok(Self(files))
    }
}

impl Source for Mem {
    fn path_bytes(&self) -> Result<Vec<Vec<u8>>> {
        Ok(self.0.keys().map(|path| path.as_bytes().to_vec()).collect())
    }

    fn paths(&self) -> Result<Vec<String>> {
        Ok(self.0.keys().cloned().collect())
    }

    fn read_bytes(&self, path: &str) -> Result<Option<Vec<u8>>> {
        if has_git_metadata(path) {
            return Ok(None);
        }
        Ok(self.0.get(path).map(|s| s.as_bytes().to_vec()))
    }

    fn read(&self, path: &str) -> Result<Option<String>> {
        if has_git_metadata(path) {
            return Ok(None);
        }
        Ok(self.0.get(path).cloned())
    }

    fn link_target(&self, path: &str) -> Result<Option<String>> {
        self.read(path)
    }

    fn exists(&self, path: &str) -> Result<bool> {
        let want_dir = path.ends_with('/');
        let path = path.strip_suffix('/').unwrap_or(path);
        if !usable(path) || has_git_metadata(path) || path.contains('\0') {
            return Ok(false);
        }
        if !want_dir && self.0.contains_key(path) {
            return Ok(true);
        }
        let prefix = format!("{path}/");
        Ok(self.0.keys().any(|k| k.starts_with(&prefix)))
    }
}

/// What one run reads: the head, and where there is one the base.
pub struct Input {
    pub head: Box<dyn Source>,
    pub base: Option<Box<dyn Source>>,
    /// The checkout and the commit that its change is judged against, where git has them:
    /// the change is then read with git's own renames, not by comparing every file.
    pub git: Option<(PathBuf, String)>,
}

impl Input {
    /// A request's trees, or the checkout and its base. `default_base`: with no `--base`,
    /// the merge base with `origin/main`, then `main`, as v2 (the change rule); else none.
    pub fn read(ctx: &Ctx, options: &Options, default_base: bool) -> Result<Self> {
        if let Some(request) = &ctx.request {
            let Value::Object(request) = request else {
                bail!("the request is not an object");
            };
            let head = match request.get("tree") {
                Some(tree) => Mem::from_value("tree", tree)?,
                None => Mem::default(),
            };
            let base = request
                .get("base")
                .map(|b| Mem::from_value("base", b))
                .transpose()?;
            return Ok(Self {
                head: Box::new(head),
                base: base.map(|b| Box::new(b) as Box<dyn Source>),
                git: None,
            });
        }
        let root = match &options.root {
            Some(root) => root.clone(),
            None => PathBuf::from(git(Path::new("."), &["rev-parse", "--show-toplevel"])?.trim()),
        };
        let base = match (&options.base, default_base) {
            (Some(reference), _) => Some(diff::merge_base(&root, Some(reference))?.0),
            (None, true) => Some(diff::merge_base(&root, None)?.0),
            (None, false) => None,
        };
        Ok(Self {
            base: base.as_ref().map(|commit| {
                Box::new(Rev {
                    root: root.clone(),
                    commit: commit.clone(),
                }) as Box<dyn Source>
            }),
            git: base.map(|commit| (root.clone(), commit)),
            head: Box::new(Checkout(root)),
        })
    }

    /// The change from the base to the head: its added, removed, modified and moved paths.
    pub fn diff(&self) -> Result<Diff> {
        if let Some((root, commit)) = &self.git {
            return diff::renames(root, commit);
        }
        let Some(base) = &self.base else {
            bail!("there is no base to compare with");
        };
        diff::between(self.head.as_ref(), base.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Error, ErrorKind};

    #[cfg(unix)]
    #[test]
    fn checkout_reads_only_terminal_symlinks_as_link_targets() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir(root.join("dir")).unwrap();
        fs::write(root.join("file"), "dir").unwrap();
        symlink("dir", root.join("mirror")).unwrap();
        symlink("../file", root.join("dir").join("nested")).unwrap();

        let checkout = Checkout(root.to_owned());
        let target = checkout.link_target("mirror").unwrap();
        assert_eq!(target.as_deref(), Some("dir"));
        for path in ["file", "dir", "missing", "mirror/nested"] {
            assert_eq!(checkout.link_target(path).unwrap(), None, "{path}");
        }
    }

    #[test]
    fn one_windows_component_never_changes_the_directory_or_selects_a_device() {
        for part in [
            "first item.json",
            "compute",
            "lpt10",
            "auxiliary.rs",
            ".github",
        ] {
            assert!(windows_component(part), "{part}");
        }
        for part in [
            r"..\file",
            r"\file",
            "C:",
            "doc:stream",
            ".git.",
            ".git ",
            "GIT~1",
            "prn",
            "Nul.txt",
            "COM1 .log",
            "lpt²",
            "CONOUT$",
            "a?",
        ] {
            assert!(!windows_component(part), "{part}");
        }
    }

    #[test]
    fn absent_path_error_excludes_genuine_io_errors() {
        assert!(absent_path_error(&Error::from(ErrorKind::NotFound)));
        assert!(absent_path_error(&Error::from(ErrorKind::NotADirectory)));
        assert!(absent_path_error(&Error::from(ErrorKind::InvalidInput)));
        #[cfg(target_os = "linux")]
        assert!(absent_path_error(&Error::from_raw_os_error(36)));
        #[cfg(target_os = "macos")]
        assert!(absent_path_error(&Error::from_raw_os_error(63)));
        #[cfg(windows)]
        {
            assert!(absent_path_error(&Error::from_raw_os_error(123)));
            assert!(absent_path_error(&Error::from_raw_os_error(206)));
            assert!(!absent_path_error(&Error::from_raw_os_error(5))); // Access denied.
        }
        assert!(!absent_path_error(&Error::from(
            ErrorKind::PermissionDenied
        )));
        assert!(!absent_path_error(&Error::other("io failure")));
    }
}
