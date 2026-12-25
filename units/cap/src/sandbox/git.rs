//! Read-only Git grants for a reviewer's linked worktree checkout (hgl-ai#5306).
//!
//! A `tree`-managed checkout has a regular `.git` file naming
//! `<work_root>/clones/<repo>/worktrees/<entry>`. Validate the two-way
//! registration against the pinned checkout descriptor with no symlink
//! components, and synthesize a credential-free projection of `[core]` and
//! `[extensions]` from `<common>/config` so `<common>/config` itself is never
//! granted on either host. A scoped `git` shim (`hgl-ai cap-git` on `PATH`)
//! applies each checkout's projected view only to commands targeting that
//! checkout, leaving Git discovery outside those checkouts untouched.
use super::Root;
use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Hidden subcommand name for the scoped `git` shim.
pub const SHIM: &str = "cap-git";

/// Optional read-only metadata files in the shared bare clone that Git probes
/// during inspection commands (`git log`, `git diff`, `git show`, `git status`).
/// `<common>/config` is never granted; a credential-free projection is served
/// from cap's read-only view directory instead.
const OPTIONAL_STORE_FILES: &[&str] = &["packed-refs", "HEAD", "shallow"];

/// Optional OID pseudo-refs copied from `<gitdir>` as regular read-only files.
/// Git rejects symlinked ref files whose target does not start with `refs/`,
/// and `FETCH_HEAD` is excluded because it can contain remote URLs.
const WORKTREE_OID_REFS: &[&str] = &[
    "ORIG_HEAD",
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "AUTO_MERGE",
];

/// Optional regular files symlinked from the projected worktree view into `<gitdir>`.
const WORKTREE_FILE_LINKS: &[&str] = &["index", "shallow"];

/// Optional directories symlinked from the projected worktree view into `<gitdir>`.
const WORKTREE_DIR_LINKS: &[&str] = &["logs", "modules", "refs"];

/// Optional regular files symlinked from the projected common view into `<common>`.
const COMMON_FILE_LINKS: &[&str] = &["packed-refs", "shallow"];

/// Upper bound on `<common>/config` bytes read for projection.
const CONFIG_MAX: u64 = 64 << 10;

/// Safe `[core]` boolean/enum keys copied (with strictly validated values) into
/// the projected config.
const PROJECTED_CORE_KEYS: &[&str] = &[
    "filemode",
    "ignorecase",
    "precomposeunicode",
    "symlinks",
    "autocrlf",
    "safecrlf",
    "eol",
    "quotepath",
    "hidedotfiles",
    "trustctime",
    "checkstat",
    "protecthfs",
    "protectntfs",
];

#[cfg(target_os = "linux")]
pub(super) type StoreFile = File;
#[cfg(target_os = "macos")]
pub(super) type StoreFile = PathBuf;

/// Registered worktree store boundary for a reviewer checkout. Retained for
/// writable-overlap checks even when `grant` fails closed (`None`).
pub(super) struct GitBoundary {
    common: Root,
    gitdir: Root,
    pub locks: PathBuf,
}

impl GitBoundary {
    pub(super) fn worktree_dir(&self) -> &Path {
        &self.gitdir.path
    }

    /// Whether `write` intersects the shared clone store, this worktree's
    /// metadata, or `clones/.locks`.
    pub(super) fn overlaps(&self, write: &Root) -> bool {
        if self.common.within(write) || write.within(&self.common) {
            return true;
        }
        if self.gitdir.within(write) || write.within(&self.gitdir) {
            return true;
        }
        if write.path == self.locks || write.path.starts_with(&self.locks) {
            return true;
        }
        Root::open(&self.locks).is_ok_and(|locks| locks.within(write) || write.within(&locks))
    }

    /// Whether a fresh scratch directory created inside `parent` would intersect the
    /// shared clone store, this worktree's metadata, or `clones/.locks`.
    pub(super) fn overlaps_child_in(&self, parent: &Root) -> bool {
        if parent.within(&self.common) || parent.within(&self.gitdir) {
            return true;
        }
        if parent.path == self.locks || parent.path.starts_with(&self.locks) {
            return true;
        }
        Root::open(&self.locks).is_ok_and(|locks| parent.within(&locks))
    }
}

/// Read-only Git store grants and credential-free config projection for one
/// validated reviewer checkout.
pub(super) struct GitGrant {
    pub src_path: PathBuf,
    pub common_path: PathBuf,
    pub worktree_path: PathBuf,
    pub projected_config: String,
    /// Validated `HEAD` copied as a regular file from `<gitdir>/HEAD`.
    pub worktree_head: String,
    /// Optional validated `HEAD` copied as a regular file from `<common>/HEAD`.
    pub common_head: Option<String>,
    /// Optional validated OID pseudo-refs copied as regular files from `<gitdir>`.
    pub worktree_refs: Vec<(&'static str, String)>,
    /// Existing non-ref entries in `<gitdir>` symlinked into the worktree view.
    pub worktree_links: Vec<&'static str>,
    /// Existing entries in `<common>` symlinked into the common view.
    pub common_links: Vec<&'static str>,
    /// Pinned read-only directories: `<common>/objects`, `<common>/refs`,
    /// `<common>/info` (when present), and allowlisted `<gitdir>` subdirectories
    /// (`logs`, `modules`, `refs` when present). `<gitdir>` itself is never
    /// granted so non-allowlisted files such as `FETCH_HEAD` stay unreadable.
    pub dirs: Vec<Root>,
    /// Optional store directories absent at launch (`<common>/info`, macOS).
    #[cfg(target_os = "macos")]
    pub absent_dirs: Vec<PathBuf>,
    /// Optional read-only store files (`<common>/{packed-refs,HEAD,shallow}`
    /// and existing regular `<gitdir>/{index,shallow}`).
    pub files: Vec<StoreFile>,
}

/// A materialized read-only Git view holding per-checkout projected views, the
/// NUL-delimited checkout map, and the scoped `git` shims.
pub(super) struct MaterializedView {
    pub root: PathBuf,
    pub bin_dir: Option<PathBuf>,
    pub direct_shim: Option<PathBuf>,
}

/// Populate an empty private `dir` (mode 0700) with projected views for all
/// `grants`, a `map` file, a `direct-git` shim for `direct_git` (when the
/// capped command itself is `git`), and a `bin/git` shim for `path_git` (when
/// `git` is available on `PATH`).
pub(super) fn materialize_all(
    dir: &Path,
    grants: &[&GitGrant],
    exe: &Path,
    direct_git: Option<&Path>,
    path_git: Option<&Path>,
) -> io::Result<MaterializedView> {
    let repos_dir = dir.join("repos");
    fs::create_dir(&repos_dir)?;
    let mut entries = Vec::with_capacity(grants.len());
    for (index, grant) in grants.iter().enumerate() {
        let slot = repos_dir.join(index.to_string());
        let common_dir = slot.join("common");
        let worktree_dir = slot.join("worktree");
        fs::create_dir(&slot)?;
        fs::create_dir(&common_dir)?;
        fs::create_dir(&worktree_dir)?;
        write_ro(&common_dir.join("config"), &grant.projected_config)?;
        if let Some(head) = &grant.common_head {
            write_ro(&common_dir.join("HEAD"), head)?;
        }
        for name in &grant.common_links {
            symlink(grant.common_path.join(name), common_dir.join(name))?;
        }
        write_ro(&worktree_dir.join("commondir"), "../common\n")?;
        let dot_git = format!("{}\n", grant.src_path.join(".git").display());
        write_ro(&worktree_dir.join("gitdir"), &dot_git)?;
        write_ro(&worktree_dir.join("HEAD"), &grant.worktree_head)?;
        for (name, content) in &grant.worktree_refs {
            write_ro(&worktree_dir.join(name), content)?;
        }
        for name in &grant.worktree_links {
            symlink(grant.worktree_path.join(name), worktree_dir.join(name))?;
        }
        entries.push((grant.src_path.as_path(), worktree_dir));
    }
    let map_path = dir.join("map");
    write_map(&map_path, &entries)?;
    let direct_shim = if let Some(direct) = direct_git {
        let shim = dir.join("direct-git");
        write_shim(&shim, exe, &map_path, direct)?;
        Some(shim)
    } else {
        None
    };
    let bin_dir = if let Some(path_git) = path_git {
        let bin = dir.join("bin");
        fs::create_dir(&bin)?;
        write_shim(&bin.join("git"), exe, &map_path, path_git)?;
        Some(bin)
    } else {
        None
    };
    Ok(MaterializedView {
        root: dir.to_path_buf(),
        bin_dir,
        direct_shim,
    })
}

/// Resolve the `git` executable(s) to wrap for reviewer Git views:
/// `(direct_git, path_git)`. Uses `program` directly when its basename is `git`
/// and handles `PATH` lookup failures explicitly (`NotFound` yields `None`;
/// other errors fail unless a direct `git` executable was explicitly selected).
pub(super) fn resolve_git_executables(
    program: &Path,
) -> io::Result<(Option<PathBuf>, Option<PathBuf>)> {
    let is_git = program.file_name() == Some(OsStr::new("git"));
    let direct_git = is_git.then(|| program.to_owned());
    let path_git = match super::executable(OsStr::new("git")) {
        Ok(path) => Some(path),
        Err(e) if e.kind() == io::ErrorKind::NotFound || direct_git.is_some() => None,
        Err(e) => return Err(e),
    };
    Ok((direct_git, path_git))
}

/// Prepend `bin_dir` to the current `PATH`.
pub(super) fn prepend_path(bin_dir: &Path) -> io::Result<OsString> {
    let current = std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into());
    let mut dirs = vec![bin_dir.to_path_buf()];
    dirs.extend(std::env::split_paths(&current));
    std::env::join_paths(dirs).map_err(|e| io::Error::other(format!("invalid PATH: {e}")))
}

fn write_ro(path: &Path, content: &str) -> io::Result<()> {
    fs::write(path, content)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o444))
}

fn write_map(path: &Path, entries: &[(&Path, PathBuf)]) -> io::Result<()> {
    let mut bytes = Vec::new();
    for (src, git_dir) in entries {
        bytes.extend_from_slice(src.as_os_str().as_bytes());
        bytes.push(0);
        bytes.extend_from_slice(git_dir.as_os_str().as_bytes());
        bytes.push(0);
    }
    fs::write(path, bytes)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o444))
}

fn read_map(path: &Path) -> io::Result<Vec<(PathBuf, PathBuf)>> {
    let bytes = fs::read(path)?;
    let mut parts = bytes.split(|&b| b == 0);
    let mut entries = Vec::new();
    while let Some(src) = parts.next() {
        if src.is_empty() {
            break;
        }
        let Some(git_dir) = parts.next() else {
            return Err(io::Error::other("truncated git view map"));
        };
        if git_dir.is_empty() {
            return Err(io::Error::other("empty git view target"));
        }
        entries.push((
            PathBuf::from(OsStr::from_bytes(src)),
            PathBuf::from(OsStr::from_bytes(git_dir)),
        ));
    }
    Ok(entries)
}

fn sh_quote(s: &OsStr) -> Vec<u8> {
    let mut out = vec![b'\''];
    for &b in s.as_bytes() {
        if b == b'\'' {
            out.extend_from_slice(b"'\\''");
        } else {
            out.push(b);
        }
    }
    out.push(b'\'');
    out
}

fn write_shim(path: &Path, exe: &Path, map: &Path, real_git: &Path) -> io::Result<()> {
    let mut script = Vec::from(b"#!/bin/sh\nexec ".as_slice());
    script.extend_from_slice(&sh_quote(exe.as_os_str()));
    script.extend_from_slice(b" ");
    script.extend_from_slice(SHIM.as_bytes());
    script.extend_from_slice(b" --map ");
    script.extend_from_slice(&sh_quote(map.as_os_str()));
    script.extend_from_slice(b" --git ");
    script.extend_from_slice(&sh_quote(real_git.as_os_str()));
    script.extend_from_slice(b" -- \"$@\"\n");
    fs::write(path, script)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o555))
}

/// Entry point of `hgl-ai cap-git`: inspect global Git options to locate the
/// target checkout, apply its projected read-only view only when it matches an
/// entry in `map`, and `exec` the real `git` binary.
pub fn run_shim(map: &Path, real_git: &Path, args: &[OsString]) -> i32 {
    let mut cmd = Command::new(real_git);
    cmd.args(args);
    if let Ok(entries) = read_map(map)
        && let Ok(cwd) = std::env::current_dir()
        && let Some((git_dir, work_tree)) =
            select_projected_view(&cwd, args, &entries, std::env::var_os("GIT_DIR").is_some())
    {
        cmd.env("GIT_DIR", git_dir);
        if let Some(tree) = work_tree
            && std::env::var_os("GIT_WORK_TREE").is_none()
        {
            cmd.env("GIT_WORK_TREE", tree);
        }
    }
    let error = cmd.exec();
    let (code, reason) = crate::exec_error(&error);
    eprintln!(
        "{}: {}: {reason}",
        crate::PREFIX,
        real_git.to_string_lossy().escape_debug()
    );
    code
}

/// Choose `(GIT_DIR, Option<GIT_WORK_TREE>)` when `args` target a checkout in
/// `entries`, or `None` to leave Git's normal repository discovery untouched.
fn select_projected_view(
    cwd: &Path,
    args: &[OsString],
    entries: &[(PathBuf, PathBuf)],
    env_has_git_dir: bool,
) -> Option<(PathBuf, Option<PathBuf>)> {
    if env_has_git_dir {
        return None;
    }
    let mut dir = cwd.to_path_buf();
    let mut has_work_tree = false;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let bytes = arg.as_bytes();
        if bytes == b"--" || !bytes.starts_with(b"-") {
            break;
        }
        if bytes == b"--bare" || bytes == b"--git-dir" || bytes.starts_with(b"--git-dir=") {
            return None;
        }
        if bytes == b"-C" {
            let next = iter.next()?;
            dir = dir.join(next);
            continue;
        }
        if let Some(rest) = bytes.strip_prefix(b"-C") {
            dir = dir.join(OsStr::from_bytes(rest));
            continue;
        }
        if bytes == b"--work-tree" {
            has_work_tree = true;
            iter.next();
            continue;
        }
        if bytes.starts_with(b"--work-tree=") {
            has_work_tree = true;
            continue;
        }
        if matches!(
            bytes,
            b"-c" | b"--config-env" | b"--namespace" | b"--super-prefix" | b"--attr-source"
        ) {
            iter.next();
        }
    }
    let mut cur = canonical_dir(&dir)?;
    loop {
        if cur.join(".git").symlink_metadata().is_ok() {
            let (_, git_dir) = entries.iter().find(|(src, _)| *src == cur)?;
            let work_tree = (!has_work_tree).then_some(cur);
            return Some((git_dir.clone(), work_tree));
        }
        let parent = cur.parent()?;
        cur = parent.to_path_buf();
    }
}

fn canonical_dir(path: &Path) -> Option<PathBuf> {
    let canon = path.canonicalize().ok()?;
    #[cfg(target_os = "macos")]
    {
        if let Ok(root) = Root::open(&canon) {
            return Some(root.path);
        }
    }
    Some(canon)
}

pub(super) struct ResolvedGit {
    pub boundary: GitBoundary,
    pub grant: Option<GitGrant>,
}

fn open_regular_at(dir: &File, name: &str) -> Option<File> {
    let fd = rustix::fs::openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    let file: File = fd.into();
    file.metadata().ok()?.is_file().then_some(file)
}

fn pointer_at(dir: &File, name: &str) -> Option<String> {
    let file = open_regular_at(dir, name)?;
    let mut text = String::new();
    file.take(8193).read_to_string(&mut text).ok()?;
    if text.len() > 8192 {
        return None;
    }
    Some(text.trim_end_matches(['\r', '\n']).to_owned())
}

fn valid_pointer_target(target: &str) -> bool {
    !target.is_empty() && !target.ends_with('/') && !target.contains('\0')
}

fn is_hex_oid(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_valid_refname(name: &str) -> bool {
    let ok = |c: char| !c.is_control() && !c.is_whitespace() && !"~^:?*[\\".contains(c);
    name.starts_with("refs/")
        && name.len() <= 1024
        && !name.ends_with('/')
        && !name.ends_with('.')
        && !name.contains("..")
        && !name.contains("@{")
        && name.chars().all(ok)
        && name
            .split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock"))
}

fn read_head_at(dir: &File, name: &str) -> Option<String> {
    let text = pointer_at(dir, name)?;
    if is_hex_oid(&text) {
        return Some(format!("{text}\n"));
    }
    let target = text.strip_prefix("ref: ")?;
    is_valid_refname(target).then(|| format!("ref: {target}\n"))
}

fn read_oid_file_at(dir: &File, name: &str) -> Option<String> {
    let file = open_regular_at(dir, name)?;
    let mut text = String::new();
    file.take(4097).read_to_string(&mut text).ok()?;
    if text.len() > 4096 {
        return None;
    }
    let mut out = String::new();
    for line in text.lines() {
        let trimmed = line.trim_end_matches('\r');
        if !is_hex_oid(trimmed) {
            return None;
        }
        out.push_str(trimmed);
        out.push('\n');
    }
    (!out.is_empty()).then_some(out)
}

fn project_safe_config(file: &File) -> Option<String> {
    let mut text = String::new();
    if file.take(CONFIG_MAX + 1).read_to_string(&mut text).is_err()
        || text.len() > CONFIG_MAX as usize
    {
        return None;
    }
    project_config_text(&text)
}

fn parse_section_header(rest: &str) -> Option<(String, bool)> {
    let bytes = rest.as_bytes();
    let mut i = 0;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-') {
        i += 1;
    }
    if i == 0 {
        return None;
    }
    let name = rest[..i].to_ascii_lowercase();
    let after_name = &rest[i..];
    let (has_sub, tail) = if let Some(tail) = after_name.strip_prefix(']') {
        (false, tail)
    } else if let Some(sub) = after_name.strip_prefix('.') {
        let end = sub.find(']')?;
        (true, &sub[end + 1..])
    } else {
        let sub = after_name.trim_start_matches([' ', '\t']);
        if sub.len() == after_name.len() {
            return None;
        }
        let sub = sub.strip_prefix('"')?;
        let mut chars = sub.char_indices();
        let mut end = None;
        while let Some((idx, ch)) = chars.next() {
            if ch == '\\' {
                chars.next()?;
            } else if ch == '"' {
                end = Some(idx);
                break;
            }
        }
        let end = end?;
        let tail = sub[end + 1..].strip_prefix(']')?;
        (true, tail)
    };
    let tail = tail.trim();
    if !tail.is_empty() && !tail.starts_with('#') && !tail.starts_with(';') {
        return None;
    }
    Some((name, has_sub))
}

fn parse_entry(line: &str) -> Option<(String, Option<String>)> {
    let bytes = line.as_bytes();
    if !bytes.first().is_some_and(u8::is_ascii_alphabetic) {
        return None;
    }
    let mut i = 1;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-') {
        i += 1;
    }
    let key = line[..i].to_ascii_lowercase();
    let rest = line[i..].trim_start_matches([' ', '\t']);
    if rest.is_empty() || rest.starts_with('#') || rest.starts_with(';') {
        return Some((key, None));
    }
    let raw_val = rest.strip_prefix('=')?.trim_start_matches([' ', '\t']);
    let mut val = String::new();
    let mut in_quotes = false;
    let mut trailing_ws = 0usize;
    let mut chars = raw_val.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            let esc = chars.next()?;
            let decoded = match esc {
                '\\' => '\\',
                '"' => '"',
                'n' => '\n',
                't' => '\t',
                'b' => '\x08',
                _ => return None,
            };
            val.push(decoded);
            trailing_ws = 0;
        } else if ch == '"' {
            in_quotes = !in_quotes;
            trailing_ws = 0;
        } else if !in_quotes && matches!(ch, '#' | ';') {
            break;
        } else {
            val.push(ch);
            if !in_quotes && matches!(ch, ' ' | '\t') {
                trailing_ws += 1;
            } else {
                trailing_ws = 0;
            }
        }
    }
    if in_quotes {
        return None;
    }
    val.truncate(val.len() - trailing_ws);
    Some((key, Some(val)))
}

fn bool_literal(val: &str) -> Option<&'static str> {
    if val.eq_ignore_ascii_case("true") {
        Some("true")
    } else if val.eq_ignore_ascii_case("false") {
        Some("false")
    } else {
        None
    }
}

/// Validate and normalize one projected `[core]` key to compile-time `'static`
/// key and value literals. Returns `None` if the value is not a valid setting
/// for that key (fail closed).
fn allowed_core_value(key: &str, value: Option<&str>) -> Option<(&'static str, &'static str)> {
    let raw = value.unwrap_or("true");
    let lower = raw.to_ascii_lowercase();
    let val = match key {
        "filemode" => ("filemode", bool_literal(&lower)?),
        "ignorecase" => ("ignorecase", bool_literal(&lower)?),
        "precomposeunicode" => ("precomposeunicode", bool_literal(&lower)?),
        "symlinks" => ("symlinks", bool_literal(&lower)?),
        "quotepath" => ("quotepath", bool_literal(&lower)?),
        "trustctime" => ("trustctime", bool_literal(&lower)?),
        "protecthfs" => ("protecthfs", bool_literal(&lower)?),
        "protectntfs" => ("protectntfs", bool_literal(&lower)?),
        "autocrlf" => (
            "autocrlf",
            match lower.as_str() {
                "true" => "true",
                "false" => "false",
                "input" => "input",
                _ => return None,
            },
        ),
        "safecrlf" => (
            "safecrlf",
            match lower.as_str() {
                "true" => "true",
                "false" => "false",
                "warn" => "warn",
                _ => return None,
            },
        ),
        "eol" => (
            "eol",
            match lower.as_str() {
                "lf" => "lf",
                "crlf" => "crlf",
                "native" => "native",
                _ => return None,
            },
        ),
        "hidedotfiles" => (
            "hidedotfiles",
            match lower.as_str() {
                "true" => "true",
                "false" => "false",
                "dotgitonly" => "dotGitOnly",
                _ => return None,
            },
        ),
        "checkstat" => (
            "checkstat",
            match lower.as_str() {
                "minimal" => "minimal",
                "default" => "default",
                _ => return None,
            },
        ),
        _ => return None,
    };
    Some(val)
}

/// Synthesize a credential-free config containing only strictly validated
/// `[core]` and `[extensions]` `'static` key/value literals. Every other
/// section (`[remote]`, `[http]`, `[credential]`, `[url]`, `[include]`,
/// `[branch]`, `[submodule]`, comments, subsections) is omitted. Fails closed
/// on non-bare repos, invalid boolean/enum values, or unsupported extensions.
fn project_config_text(text: &str) -> Option<String> {
    if text
        .bytes()
        .any(|b| b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r'))
    {
        return None;
    }
    let mut section: Option<(String, bool)> = None;
    let mut format_version: u32 = 0;
    let mut bare: Option<bool> = None;
    let mut core_entries: BTreeMap<&'static str, &'static str> = BTreeMap::new();
    let mut ext_entries: BTreeMap<&'static str, &'static str> = BTreeMap::new();
    let mut unknown_extension = false;
    let mut continued = false;

    for raw in text.lines() {
        let line = raw.trim();
        if continued {
            continued = line.ends_with('\\');
            continue;
        }
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(rest) = line.strip_prefix('[') {
            section = Some(parse_section_header(rest)?);
            continue;
        }
        let (sec, has_sub) = section.as_ref()?;
        let in_format_section = !*has_sub && matches!(sec.as_str(), "core" | "extensions");
        if line.ends_with('\\') {
            if in_format_section {
                return None;
            }
            continued = true;
            continue;
        }
        if !in_format_section {
            continue;
        }
        let (key, value) = parse_entry(line)?;
        if sec == "core" {
            match key.as_str() {
                "repositoryformatversion" => {
                    format_version = match value.as_deref()? {
                        "0" => 0,
                        "1" => 1,
                        _ => return None,
                    };
                }
                "bare" => {
                    let val = value.as_deref().unwrap_or("true");
                    if val.eq_ignore_ascii_case("true") {
                        bare = Some(true);
                    } else {
                        return None;
                    }
                }
                other => {
                    if PROJECTED_CORE_KEYS.contains(&other) {
                        let (k, v) = allowed_core_value(other, value.as_deref())?;
                        core_entries.insert(k, v);
                    }
                }
            }
        } else {
            match key.as_str() {
                "objectformat" => {
                    let val = match value.as_deref()?.to_ascii_lowercase().as_str() {
                        "sha1" => "sha1",
                        "sha256" => "sha256",
                        _ => return None,
                    };
                    ext_entries.insert("objectFormat", val);
                }
                "refstorage" => {
                    if !value.as_deref()?.eq_ignore_ascii_case("files") {
                        return None;
                    }
                    ext_entries.insert("refStorage", "files");
                }
                "preciousobjects" => {
                    let val = bool_literal(value.as_deref().unwrap_or("true"))?;
                    ext_entries.insert("preciousObjects", val);
                }
                "worktreeconfig" | "relativeworktrees" => {
                    let _ = bool_literal(value.as_deref().unwrap_or("true"))?;
                }
                _ => unknown_extension = true,
            }
        }
    }

    if bare != Some(true) || (format_version >= 1 && unknown_extension) {
        return None;
    }
    let mut out = format!("[core]\n\trepositoryformatversion = {format_version}\n\tbare = true\n");
    for (key, val) in core_entries {
        out.push_str(&format!("\t{key} = {val}\n"));
    }
    if !ext_entries.is_empty() {
        out.push_str("[extensions]\n");
        for (key, val) in ext_entries {
            out.push_str(&format!("\t{key} = {val}\n"));
        }
    }
    Some(out)
}

/// Resolve the registered linked-worktree boundary and optional read-only Git
/// grants for the already-pinned checkout `src`.
pub(super) fn resolve(src: &Root) -> Option<ResolvedGit> {
    let text = pointer_at(&src.dir, ".git")?;
    let target = text.strip_prefix("gitdir: ")?;
    if !valid_pointer_target(target) {
        return None;
    }
    let gitdir = src.open_no_symlinks(Path::new(target)).ok()?;
    let worktrees = gitdir.path.parent()?;
    if worktrees.file_name() != Some(OsStr::new("worktrees")) {
        return None;
    }
    let common = gitdir.open_no_symlinks(Path::new("../..")).ok()?;
    if gitdir.path.parent() != Some(common.path.join("worktrees").as_path()) {
        return None;
    }
    let clones = common.path.parent()?;
    if clones.file_name() != Some(OsStr::new("clones")) {
        return None;
    }
    let work_root = common.open_no_symlinks(Path::new("../..")).ok()?;
    let repo = common.path.file_name()?.to_str()?;
    if !hgl_ai_kit::hub::is_repo(repo)
        || common.path != work_root.path.join("clones").join(repo)
        || !src.path.starts_with(&work_root.path)
        || src.path.starts_with(work_root.path.join("clones"))
    {
        return None;
    }
    let _head = open_regular_at(&gitdir.dir, "HEAD")?;
    let commondir = pointer_at(&gitdir.dir, "commondir")?;
    if !valid_pointer_target(&commondir) {
        return None;
    }
    let resolved_common = gitdir.open_no_symlinks(Path::new(&commondir)).ok()?;
    if !resolved_common.same(&common) || resolved_common.path != common.path {
        return None;
    }
    let back_text = pointer_at(&gitdir.dir, "gitdir")?;
    if !valid_pointer_target(&back_text) {
        return None;
    }
    let back = Path::new(&back_text);
    if back.file_name() != Some(OsStr::new(".git")) {
        return None;
    }
    let back_parent_path = back.parent().filter(|p| !p.as_os_str().is_empty())?;
    let back_parent = gitdir.open_no_symlinks(back_parent_path).ok()?;
    if !back_parent.same(src) || back_parent.path != src.path {
        return None;
    }

    let locks = work_root.path.join("clones/.locks");
    let grant = build_grant(src, &common, &gitdir);
    let boundary = GitBoundary {
        common,
        gitdir,
        locks,
    };
    Some(ResolvedGit { boundary, grant })
}

fn build_grant(src: &Root, common: &Root, gitdir: &Root) -> Option<GitGrant> {
    let config_file = open_regular_at(&common.dir, "config")?;
    let projected_config = project_safe_config(&config_file)?;
    let worktree_head = read_head_at(&gitdir.dir, "HEAD")?;
    let common_head = read_head_at(&common.dir, "HEAD");
    let mut worktree_refs = Vec::new();
    for name in WORKTREE_OID_REFS {
        if let Some(content) = read_oid_file_at(&gitdir.dir, name) {
            worktree_refs.push((*name, content));
        }
    }
    let objects = common.open_no_symlinks(Path::new("objects")).ok()?;
    let refs = common.open_no_symlinks(Path::new("refs")).ok()?;
    if objects.path != common.path.join("objects") || refs.path != common.path.join("refs") {
        return None;
    }
    let mut dirs = vec![objects, refs];
    let mut common_links = vec!["objects", "refs"];
    #[cfg(target_os = "macos")]
    let mut absent_dirs = Vec::new();
    let info_stat = rustix::fs::statat(&common.dir, "info", AtFlags::SYMLINK_NOFOLLOW);
    if let Ok(st) = &info_stat
        && FileType::from_raw_mode(st.st_mode) == FileType::Directory
        && let Ok(info) = common.open_no_symlinks(Path::new("info"))
        && info.path == common.path.join("info")
    {
        dirs.push(info);
        common_links.push("info");
    }
    #[cfg(target_os = "macos")]
    if info_stat.is_err_and(|e| e == rustix::io::Errno::NOENT) {
        absent_dirs.push(common.path.join("info"));
    }
    for name in COMMON_FILE_LINKS {
        if let Ok(st) = rustix::fs::statat(&common.dir, *name, AtFlags::SYMLINK_NOFOLLOW)
            && FileType::from_raw_mode(st.st_mode) == FileType::RegularFile
        {
            common_links.push(*name);
        }
    }
    let mut files = Vec::new();
    for name in OPTIONAL_STORE_FILES {
        #[cfg(target_os = "linux")]
        if let Ok(fd) = rustix::fs::openat(
            &common.dir,
            *name,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            let file: File = fd.into();
            if file.metadata().is_ok_and(|meta| meta.is_file()) {
                files.push(file);
            }
        }
        #[cfg(target_os = "macos")]
        if rustix::fs::statat(&common.dir, *name, AtFlags::SYMLINK_NOFOLLOW).map_or_else(
            |e| e == rustix::io::Errno::NOENT,
            |st| FileType::from_raw_mode(st.st_mode) == FileType::RegularFile,
        ) {
            files.push(common.path.join(name));
        }
    }
    let mut worktree_links = Vec::new();
    for name in WORKTREE_FILE_LINKS {
        #[cfg(target_os = "linux")]
        if let Ok(fd) = rustix::fs::openat(
            &gitdir.dir,
            *name,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            let file: File = fd.into();
            if file.metadata().is_ok_and(|meta| meta.is_file()) {
                files.push(file);
                worktree_links.push(*name);
            }
        }
        #[cfg(target_os = "macos")]
        if let Ok(st) = rustix::fs::statat(&gitdir.dir, *name, AtFlags::SYMLINK_NOFOLLOW)
            && FileType::from_raw_mode(st.st_mode) == FileType::RegularFile
        {
            files.push(gitdir.path.join(name));
            worktree_links.push(*name);
        }
    }
    for name in WORKTREE_DIR_LINKS {
        if let Ok(st) = rustix::fs::statat(&gitdir.dir, *name, AtFlags::SYMLINK_NOFOLLOW)
            && FileType::from_raw_mode(st.st_mode) == FileType::Directory
            && let Ok(sub) = gitdir.open_no_symlinks(Path::new(name))
            && sub.path == gitdir.path.join(name)
        {
            dirs.push(sub);
            worktree_links.push(*name);
        }
    }
    Some(GitGrant {
        src_path: src.path.clone(),
        common_path: common.path.clone(),
        worktree_path: gitdir.path.clone(),
        projected_config,
        worktree_head,
        common_head,
        worktree_refs,
        worktree_links,
        common_links,
        dirs,
        #[cfg(target_os = "macos")]
        absent_dirs,
        files,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::{LaunchOptions, Profile};

    struct Fixture {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        work: PathBuf,
        common: PathBuf,
        gitdir: PathBuf,
        other_gitdir: PathBuf,
        src: PathBuf,
        other_src: PathBuf,
        session: PathBuf,
        program: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().canonicalize().unwrap();
            let work = root.join("work");
            let common = work.join("clones/demo");
            let gitdir = common.join("worktrees/src");
            let other_gitdir = common.join("worktrees/other");
            let src = work.join(".tasks/demo#1/demo#1/src");
            let other_src = work.join("other/src");
            let session = root.join("login/sessions/mine");
            for dir in [
                &gitdir,
                &other_gitdir,
                &common.join("objects"),
                &common.join("refs"),
                &common.join("info"),
                &work.join("clones/.locks"),
                &work.join("clones/other"),
                &src,
                &other_src,
                &session,
            ] {
                fs::create_dir_all(dir).unwrap();
            }
            let config = format!(
                "[core]\n\tbare = true\n\tfilemode = true\n\thooksPath = {}\n\
                 [remote \"origin\"]\n\turl = https://forge.example.invalid/o/demo.git\n\
                 \tfetch = +refs/heads/*:refs/remotes/origin/*\n",
                common.join("hooks").display()
            );
            fs::write(common.join("config"), config).unwrap();
            fs::write(common.join("HEAD"), "ref: refs/heads/main\n").unwrap();
            fs::write(common.join("packed-refs"), "# pack-refs\n").unwrap();
            fs::write(common.join("credential"), "secret").unwrap();
            fs::write(work.join("clones/.locks/demo.lock"), "lock").unwrap();
            let dot_git = src.join(".git");
            let head = "0123456789abcdef0123456789abcdef01234567\n";
            fs::write(gitdir.join("HEAD"), head).unwrap();
            fs::write(gitdir.join("commondir"), "../..\n").unwrap();
            fs::write(gitdir.join("gitdir"), format!("{}\n", dot_git.display())).unwrap();
            let other_head = "fedcba9876543210fedcba9876543210fedcba98\n";
            fs::write(other_gitdir.join("HEAD"), other_head).unwrap();
            fs::write(other_gitdir.join("commondir"), "../..\n").unwrap();
            let other_dot_git = other_src.join(".git");
            let other_back = format!("{}\n", other_dot_git.display());
            fs::write(other_gitdir.join("gitdir"), other_back).unwrap();
            fs::write(&dot_git, format!("gitdir: {}\n", gitdir.display())).unwrap();
            let other_ptr = format!("gitdir: {}\n", other_gitdir.display());
            fs::write(&other_dot_git, other_ptr).unwrap();
            let program = root.join("seat-agy");
            fs::write(&program, []).unwrap();
            Self {
                _tmp: tmp,
                root,
                work,
                common,
                gitdir,
                other_gitdir,
                src,
                other_src,
                session,
                program,
            }
        }

        fn open_src(&self) -> Root {
            Root::open(&self.src).unwrap()
        }
    }

    #[test]
    fn validates_two_way_worktree_registration_and_rejects_tampered_pointers() {
        let f = Fixture::new();
        let resolved = resolve(&f.open_src()).unwrap();
        assert_eq!(resolved.boundary.locks, f.work.join("clones/.locks"));
        let grant = resolved.grant.unwrap();
        let dir_paths: Vec<&Path> = grant.dirs.iter().map(|r| r.path.as_path()).collect();
        assert_eq!(
            dir_paths,
            [
                f.common.join("objects").as_path(),
                f.common.join("refs").as_path(),
                f.common.join("info").as_path(),
            ]
        );
        assert!(!dir_paths.contains(&f.gitdir.as_path()));
        assert!(grant.projected_config.contains("bare = true"));
        assert!(!grant.projected_config.contains("forge.example.invalid"));
        assert!(!grant.projected_config.contains("hooksPath"));
        #[cfg(target_os = "linux")]
        assert_eq!(grant.files.len(), 2);
        #[cfg(target_os = "macos")]
        {
            assert_eq!(
                grant.files,
                [
                    f.common.join("packed-refs"),
                    f.common.join("HEAD"),
                    f.common.join("shallow"),
                ]
            );
            assert!(grant.absent_dirs.is_empty());
        }

        // Intermediate symlink in `.git` (`src/alias -> common/worktrees`, `gitdir: alias/src`).
        let dot_git = f.src.join(".git");
        let alias = f.src.join("alias");
        symlink(f.common.join("worktrees"), &alias).unwrap();
        fs::write(&dot_git, "gitdir: alias/src\n").unwrap();
        assert!(resolve(&f.open_src()).is_none());
        fs::remove_file(&alias).unwrap();
        fs::write(&dot_git, format!("gitdir: {}\n", f.gitdir.display())).unwrap();
        assert!(resolve(&f.open_src()).is_some());

        // Intermediate symlink in `commondir` is rejected too.
        let cd_alias = f.gitdir.join("up");
        symlink(f.common.join("worktrees"), &cd_alias).unwrap();
        fs::write(f.gitdir.join("commondir"), "up/..\n").unwrap();
        assert!(resolve(&f.open_src()).is_none());
        fs::remove_file(&cd_alias).unwrap();
        fs::write(f.gitdir.join("commondir"), "../..\n").unwrap();

        // A symlinked optional file or info directory is skipped, never followed.
        let secret = f.root.join("secret");
        fs::write(&secret, "private").unwrap();
        fs::remove_file(f.common.join("packed-refs")).unwrap();
        symlink(&secret, f.common.join("packed-refs")).unwrap();
        fs::remove_dir(f.common.join("info")).unwrap();
        symlink(&f.session, f.common.join("info")).unwrap();
        let skipped = resolve(&f.open_src()).unwrap().grant.unwrap();
        let skipped_dirs: Vec<&Path> = skipped.dirs.iter().map(|r| r.path.as_path()).collect();
        assert!(!skipped_dirs.contains(&f.common.join("info").as_path()));
        #[cfg(target_os = "linux")]
        assert_eq!(skipped.files.len(), 1);
        #[cfg(target_os = "macos")]
        assert!(!skipped.files.contains(&f.common.join("packed-refs")));
        fs::remove_file(f.common.join("packed-refs")).unwrap();
        fs::remove_file(f.common.join("info")).unwrap();

        // Pointing to another checkout's worktree fails the reverse gitdir check.
        let back = format!("{}\n", dot_git.display());
        fs::write(&dot_git, format!("gitdir: {}\n", f.other_gitdir.display())).unwrap();
        assert!(resolve(&f.open_src()).is_none());

        // Pointing to a .locks repository fails is_repo.
        let fake_locks = f.work.join("clones/.locks/worktrees/x");
        fs::create_dir_all(&fake_locks).unwrap();
        fs::create_dir_all(f.work.join("clones/.locks/objects")).unwrap();
        fs::create_dir_all(f.work.join("clones/.locks/refs")).unwrap();
        let locks_cfg = f.work.join("clones/.locks/config");
        fs::write(locks_cfg, "[core]\n\tbare = true\n").unwrap();
        fs::write(fake_locks.join("HEAD"), "abc\n").unwrap();
        fs::write(fake_locks.join("commondir"), "../..\n").unwrap();
        fs::write(fake_locks.join("gitdir"), &back).unwrap();
        fs::write(&dot_git, format!("gitdir: {}\n", fake_locks.display())).unwrap();
        assert!(resolve(&f.open_src()).is_none());

        // Restore valid pointer, then test tampered commondir, symlink objects, symlink .git.
        fs::write(&dot_git, format!("gitdir: {}\n", f.gitdir.display())).unwrap();
        assert!(resolve(&f.open_src()).unwrap().grant.is_some());

        let other_clone = format!("{}\n", f.work.join("clones/other").display());
        fs::write(f.gitdir.join("commondir"), other_clone).unwrap();
        assert!(resolve(&f.open_src()).is_none());
        fs::write(f.gitdir.join("commondir"), "../..\n").unwrap();

        // Symlinked objects denies grants while preserving the registered boundary.
        fs::remove_dir(f.common.join("objects")).unwrap();
        symlink(&f.session, f.common.join("objects")).unwrap();
        let blocked = resolve(&f.open_src()).unwrap();
        assert!(blocked.grant.is_none());
        fs::remove_file(f.common.join("objects")).unwrap();
        fs::create_dir(f.common.join("objects")).unwrap();

        // Symlinked .git file is rejected.
        let external = f.root.join("dotgit");
        fs::write(&external, format!("gitdir: {}\n", f.gitdir.display())).unwrap();
        fs::remove_file(&dot_git).unwrap();
        symlink(&external, &dot_git).unwrap();
        assert!(resolve(&f.open_src()).is_none());

        // Standalone .git directory needs no extra grant.
        fs::remove_file(&dot_git).unwrap();
        fs::create_dir(&dot_git).unwrap();
        assert!(resolve(&f.open_src()).is_none());
    }

    #[test]
    fn worktree_grants_allowlist_non_credential_entries_and_skip_symlinks() {
        let f = Fixture::new();
        let fetch_head = f.gitdir.join("FETCH_HEAD");
        let worktree_cfg = f.gitdir.join("config.worktree");
        let index = f.gitdir.join("index");
        let shallow = f.gitdir.join("shallow");
        let logs = f.gitdir.join("logs");
        let modules = f.gitdir.join("modules");
        let refs = f.gitdir.join("refs");
        fs::write(
            &fetch_head,
            "0123456789abcdef0123456789abcdef01234567\t\tbranch of https://u:secret@x/\n",
        )
        .unwrap();
        fs::write(
            &worktree_cfg,
            "[http]\n\textraHeader = Authorization: Bearer secret\n",
        )
        .unwrap();
        fs::write(&index, "DIRC").unwrap();
        fs::write(&shallow, "0123456789abcdef0123456789abcdef01234567\n").unwrap();
        for dir in [&logs, &modules, &refs] {
            fs::create_dir(dir).unwrap();
        }

        let grant = resolve(&f.open_src()).unwrap().grant.unwrap();
        let dir_paths: Vec<&Path> = grant.dirs.iter().map(|r| r.path.as_path()).collect();
        assert!(!dir_paths.contains(&f.gitdir.as_path()));
        assert_eq!(
            dir_paths,
            [
                f.common.join("objects").as_path(),
                f.common.join("refs").as_path(),
                f.common.join("info").as_path(),
                logs.as_path(),
                modules.as_path(),
                refs.as_path(),
            ]
        );
        assert_eq!(
            grant.worktree_links,
            ["index", "shallow", "logs", "modules", "refs"]
        );
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;
            let file_id = |p: &Path| {
                let m = fs::symlink_metadata(p).unwrap();
                (m.dev(), m.ino())
            };
            let granted_ids: Vec<(u64, u64)> = grant
                .files
                .iter()
                .map(|file| {
                    let m = file.metadata().unwrap();
                    (m.dev(), m.ino())
                })
                .collect();
            assert!(granted_ids.contains(&file_id(&index)));
            assert!(granted_ids.contains(&file_id(&shallow)));
            assert!(!granted_ids.contains(&file_id(&fetch_head)));
            assert!(!granted_ids.contains(&file_id(&worktree_cfg)));
            assert!(!granted_ids.contains(&file_id(&f.gitdir.join("HEAD"))));
        }
        #[cfg(target_os = "macos")]
        {
            assert!(grant.files.contains(&index));
            assert!(grant.files.contains(&shallow));
            assert!(!grant.files.contains(&fetch_head));
            assert!(!grant.files.contains(&worktree_cfg));
            assert!(!grant.files.contains(&f.gitdir.join("HEAD")));
        }

        // Symlinked worktree files and subdirectories are never followed or granted.
        let secret_file = f.root.join("secret-file");
        let secret_dir = f.root.join("secret-dir");
        fs::write(&secret_file, "private").unwrap();
        fs::create_dir(&secret_dir).unwrap();
        fs::remove_file(&index).unwrap();
        fs::remove_dir(&logs).unwrap();
        symlink(&secret_file, &index).unwrap();
        symlink(&secret_dir, &logs).unwrap();

        let narrowed = resolve(&f.open_src()).unwrap().grant.unwrap();
        let narrowed_dirs: Vec<&Path> = narrowed.dirs.iter().map(|r| r.path.as_path()).collect();
        assert!(!narrowed_dirs.contains(&f.gitdir.as_path()));
        assert!(!narrowed_dirs.contains(&logs.as_path()));
        assert!(!narrowed_dirs.contains(&secret_dir.as_path()));
        assert_eq!(narrowed.worktree_links, ["shallow", "modules", "refs"]);
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;
            let secret_meta = fs::symlink_metadata(&secret_file).unwrap();
            let secret_id = (secret_meta.dev(), secret_meta.ino());
            let granted_ids: Vec<(u64, u64)> = narrowed
                .files
                .iter()
                .map(|file| {
                    let m = file.metadata().unwrap();
                    (m.dev(), m.ino())
                })
                .collect();
            assert!(!granted_ids.contains(&secret_id));
            assert_eq!(narrowed.files.len(), 3);
        }
        #[cfg(target_os = "macos")]
        {
            assert!(!narrowed.files.contains(&index));
            assert!(!narrowed.files.contains(&secret_file));
            assert!(narrowed.files.contains(&shallow));
        }
    }

    #[test]
    fn projected_config_validates_every_value_and_strips_non_format_sections() {
        let f = Fixture::new();
        let config = f.common.join("config");
        for noisy in [
            "[core]\n\tbare = true\n\tfilemode = TRUE\n\tautocrlf = input\n\
             \teol = lf\n\thidedotfiles = dotgitonly\n\tcheckstat = minimal\n\
             [remote \"origin\"]\n\turl = https://user:secret@forge.invalid/o/demo.git\n",
            "[core]\n\tbare = true\n\
             [remote \"https://user:secret@forge.invalid/demo.git\"]\n\
             \tfetch = +refs/heads/*:refs/remotes/origin/*\n",
            "[core]\n\tbare = true\n\
             [http]\n\textraHeader = Authorization: Bearer secret\n\
             [credential]\n\thelper = store\n\
             [include]\n\tpath = /etc/secret\n",
            "[core]\n\tbare = true\n\trepositoryformatversion = 1\n\
             [extensions]\n\tobjectFormat = sha256\n\trefStorage = files\n",
        ] {
            fs::write(&config, noisy).unwrap();
            let grant = resolve(&f.open_src()).unwrap().grant.unwrap();
            assert!(grant.projected_config.contains("bare = true"), "{noisy}");
            for secret in [
                "secret",
                "forge.invalid",
                "extraHeader",
                "helper",
                "include",
            ] {
                assert!(
                    !grant.projected_config.contains(secret),
                    "leaked {secret} from {noisy}: {}",
                    grant.projected_config
                );
            }
        }
        // Arbitrary strings in boolean/enum keys (e.g. `core.filemode = secret`),
        // non-bare, unsupported format version, unknown extension, or missing/symlinked
        // config fail closed (`grant` is None) while keeping the boundary intact.
        for bad in [
            "[core]\n\tbare = true\n\tfilemode = secret\n",
            "[core]\n\tbare = true\n\tignorecase = maybe\n",
            "[core]\n\tbare = true\n\tautocrlf = secret\n",
            "[core]\n\tbare = true\n\tsafecrlf = secret\n",
            "[core]\n\tbare = true\n\teol = secret\n",
            "[core]\n\tbare = true\n\thidedotfiles = secret\n",
            "[core]\n\tbare = true\n\tcheckstat = secret\n",
            "[core]\n\tbare = false\n",
            "[core]\n\tbare = true\n\trepositoryformatversion = 2\n",
            "[core]\n\tbare = true\n\trepositoryformatversion = 1\n\
             [extensions]\n\trefStorage = reftable\n",
            "[core]\n\tbare = true\n\trepositoryformatversion = 1\n\
             [extensions]\n\tunknownExt = true\n",
            "[core]\n\tbare = true\\\n",
        ] {
            fs::write(&config, bad).unwrap();
            let resolved = resolve(&f.open_src()).unwrap();
            assert!(resolved.grant.is_none(), "{bad}");
        }
        let secret = f.root.join("secret-config");
        fs::write(&secret, "[core]\n\tbare = true\n").unwrap();
        fs::remove_file(&config).unwrap();
        assert!(resolve(&f.open_src()).unwrap().grant.is_none());
        symlink(&secret, &config).unwrap();
        assert!(resolve(&f.open_src()).unwrap().grant.is_none());
    }

    #[test]
    fn git_shim_scopes_projection_to_matching_checkout_only() {
        let f = Fixture::new();
        let subdir = f.src.join("nested/dir");
        let submod = f.src.join("submod");
        let standalone = f.root.join("standalone");
        for dir in [&subdir, &submod, &standalone.join(".git")] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(submod.join(".git"), "gitdir: ../fake\n").unwrap();
        let view0 = f.root.join("view/repos/0/worktree");
        let view1 = f.root.join("view/repos/1/worktree");
        let entries = vec![
            (f.src.clone(), view0.clone()),
            (f.other_src.clone(), view1.clone()),
        ];
        // Map serialization round-trip preserves multiple entries.
        let map_path = f.root.join("map");
        let pairs: Vec<_> = entries
            .iter()
            .map(|(s, g)| (s.as_path(), g.clone()))
            .collect();
        write_map(&map_path, &pairs).unwrap();
        assert_eq!(read_map(&map_path).unwrap(), entries);

        let pick = |cwd: &Path, args: &[&str], env_git_dir: bool| {
            let args: Vec<OsString> = args.iter().map(OsString::from).collect();
            select_projected_view(cwd, &args, &entries, env_git_dir)
        };
        let src_s = f.src.to_str().unwrap();
        let other_s = f.other_src.to_str().unwrap();
        let sub_s = subdir.to_str().unwrap();
        let sess_s = f.session.to_str().unwrap();
        let stand_s = standalone.to_str().unwrap();
        let submod_s = submod.to_str().unwrap();
        let work_s = f.work.to_str().unwrap();

        assert_eq!(
            pick(&f.root, &["-C", src_s, "log", "-1"], false),
            Some((view0.clone(), Some(f.src.clone())))
        );
        assert_eq!(
            pick(&f.root, &["-C", sub_s, "diff", "A", "B"], false),
            Some((view0.clone(), Some(f.src.clone())))
        );
        assert_eq!(
            pick(&f.root, &["-C", other_s, "log", "-1"], false),
            Some((view1.clone(), Some(f.other_src.clone())))
        );
        let multi = [
            "-c",
            "color.ui=never",
            "-C",
            work_s,
            "-C",
            ".tasks/demo#1/demo#1/src",
            "log",
        ];
        assert_eq!(
            pick(&f.root, &multi, false),
            Some((view0.clone(), Some(f.src.clone())))
        );
        // Outside any checkout, standalone repo, or nested submodule: no override.
        assert_eq!(pick(&f.root, &["-C", sess_s, "log", "-1"], false), None);
        assert_eq!(pick(&f.session, &["log", "-1"], false), None);
        assert_eq!(pick(&f.root, &["-C", stand_s, "log", "-1"], false), None);
        assert_eq!(pick(&f.root, &["-C", submod_s, "log", "-1"], false), None);
        // Explicit --git-dir, --bare, or inherited GIT_DIR: no override.
        assert_eq!(
            pick(&f.src, &["--git-dir=/other", "log", "-1"], false),
            None
        );
        assert_eq!(pick(&f.src, &["--bare", "log", "-1"], false), None);
        assert_eq!(pick(&f.src, &["log", "-1"], true), None);
        // `-C` after the subcommand does not alter discovery.
        assert_eq!(pick(&f.session, &["log", "-C", src_s], false), None);

        // Materializing a direct custom `git` without a `PATH` `git` creates
        // only `direct-git` targeting that exact binary and omits `bin/git`.
        // `HEAD` and OID pseudo-refs are regular files (never symlinks, which
        // Git rejects unless their target starts with `refs/`), and `FETCH_HEAD`
        // is excluded.
        let orig = "0123456789abcdef0123456789abcdef01234567\n";
        fs::write(f.gitdir.join("ORIG_HEAD"), orig).unwrap();
        fs::write(
            f.gitdir.join("FETCH_HEAD"),
            "0123456789abcdef0123456789abcdef01234567\t\tbranch of https://u:secret@x/\n",
        )
        .unwrap();
        let grant = resolve(&f.open_src()).unwrap().grant.unwrap();
        let view_dir = f.root.join("direct-only-view");
        fs::create_dir(&view_dir).unwrap();
        let custom_git = f.root.join("tools/git");
        let view = materialize_all(
            &view_dir,
            &[&grant],
            Path::new("/bin/true"),
            Some(&custom_git),
            None,
        )
        .unwrap();
        assert!(view.bin_dir.is_none());
        let direct_shim = view.direct_shim.unwrap();
        let shim_text = fs::read_to_string(&direct_shim).unwrap();
        let custom_str = custom_git.to_str().unwrap();
        assert!(shim_text.contains(custom_str), "{shim_text}");
        let wt = view_dir.join("repos/0/worktree");
        let cm = view_dir.join("repos/0/common");
        for reg in [wt.join("HEAD"), wt.join("ORIG_HEAD"), cm.join("HEAD")] {
            assert!(reg.symlink_metadata().unwrap().is_file(), "{reg:?}");
        }
        assert!(wt.join("FETCH_HEAD").symlink_metadata().is_err());
        let objects = cm.join("objects");
        assert!(objects.symlink_metadata().unwrap().is_symlink());

        // Symbolic worktree HEAD with non-ASCII UTF-8 branch names (e.g. `café`)
        // is accepted and materialized as a regular file; malformed ref names fail closed.
        let sym_head = "ref: refs/heads/café\n";
        fs::write(f.other_gitdir.join("HEAD"), sym_head).unwrap();
        let sym_grant = resolve(&Root::open(&f.other_src).unwrap())
            .unwrap()
            .grant
            .unwrap();
        assert_eq!(sym_grant.worktree_head, sym_head);
        let sym_view = f.root.join("sym-view");
        fs::create_dir(&sym_view).unwrap();
        materialize_all(
            &sym_view,
            &[&sym_grant],
            Path::new("/bin/true"),
            Some(&custom_git),
            None,
        )
        .unwrap();
        let sym_file = sym_view.join("repos/0/worktree/HEAD");
        assert!(sym_file.symlink_metadata().unwrap().is_file());
        assert_eq!(fs::read_to_string(&sym_file).unwrap(), sym_head);
        for bad_head in [
            "ref: refs/heads/bad name\n",
            "ref: refs/heads/a..b\n",
            "ref: refs/heads/.hidden\n",
            "ref: refs/heads/branch.lock\n",
            "ref: ../outside\n",
        ] {
            fs::write(f.other_gitdir.join("HEAD"), bad_head).unwrap();
            let resolved = resolve(&Root::open(&f.other_src).unwrap()).unwrap();
            assert!(resolved.grant.is_none(), "{bad_head:?}");
        }
    }

    #[test]
    fn replaced_checkout_directory_does_not_bind_to_replacements_store() {
        let f = Fixture::new();
        let pinned = f.open_src();
        let saved = f.work.join("saved-src");
        fs::rename(&f.src, &saved).unwrap();
        fs::rename(&f.other_src, &f.src).unwrap();
        let dot_git = format!("{}\n", f.src.join(".git").display());
        fs::write(f.other_gitdir.join("gitdir"), dot_git).unwrap();
        assert!(resolve(&pinned).is_none());
        fs::rename(&f.src, &f.other_src).unwrap();
        fs::rename(&saved, &f.src).unwrap();
        assert!(resolve(&pinned).unwrap().grant.is_some());
    }

    #[test]
    fn writable_overlap_is_rejected_even_when_git_grants_fail_closed() {
        let f = Fixture::new();
        let scratch = Root::open(&f.session).unwrap();
        let pack = f.common.join("objects/pack");
        fs::create_dir_all(&pack).unwrap();
        let cwd = f.src.clone().into_os_string();
        let seat_args = ["run".into(), "--cwd".into(), cwd];
        let store_paths = [
            f.work.join("clones"),
            f.work.join("clones/.locks"),
            f.common.clone(),
            f.common.join("objects"),
            pack,
            f.common.join("refs"),
            f.gitdir.clone(),
        ];
        for fail_closed in [false, true] {
            if fail_closed {
                let bad = "[core]\n\tbare = true\n\trepositoryformatversion = 1\n\
                           [extensions]\n\tunknownExt = true\n";
                fs::write(f.common.join("config"), bad).unwrap();
            }
            for bad in &store_paths {
                let opts = LaunchOptions::with_home(
                    Profile::Reviewer,
                    std::slice::from_ref(bad),
                    Path::new("/bin/sh"),
                    &[],
                    Some(f.root.clone()),
                )
                .unwrap()
                .readable(std::slice::from_ref(&f.src))
                .unwrap();
                assert_eq!(opts.git[0].grant.is_none(), fail_closed);
                let err = opts.check_readable(&scratch).unwrap_err();
                assert_eq!(
                    err.to_string(),
                    "a writable directory overlaps the reviewer Git store",
                    "{bad:?}"
                );
            }
            for bad in std::iter::once(&f.work).chain(&store_paths) {
                let opts = LaunchOptions::with_home(
                    Profile::Reviewer,
                    std::slice::from_ref(bad),
                    &f.program,
                    &seat_args,
                    Some(f.root.clone()),
                )
                .unwrap();
                assert_eq!(opts.git[0].grant.is_none(), fail_closed);
                let err = opts.check_readable(&scratch).unwrap_err();
                assert_eq!(
                    err.to_string(),
                    "a writable directory overlaps the reviewer Git store",
                    "{bad:?}"
                );
            }
        }
    }

    #[test]
    fn cwd_checkout_descriptor_is_retained_and_pinned() {
        let f = Fixture::new();
        let cwd = f.src.clone().into_os_string();
        let args = ["run".into(), "--cwd".into(), cwd];
        let original = f.open_src();
        let opts = LaunchOptions::with_home(
            Profile::Reviewer,
            std::slice::from_ref(&f.session),
            &f.program,
            &args,
            Some(f.root.clone()),
        )
        .unwrap();
        assert_eq!(opts.pinned_cwds.len(), 1);
        assert!(opts.pinned_cwds[0].same(&original));
        let saved = f.work.join("saved-src");
        fs::rename(&f.src, &saved).unwrap();
        fs::rename(&f.other_src, &f.src).unwrap();
        let replacement = f.open_src();
        assert!(opts.pinned_cwds[0].same(&original));
        assert!(!opts.pinned_cwds[0].same(&replacement));
    }

    #[test]
    fn only_reviewer_profile_adds_linked_git_grants() {
        let f = Fixture::new();
        let cwd = f.src.clone().into_os_string();
        let args = ["run".into(), "--cwd".into(), cwd];
        let reviewer = LaunchOptions::with_home(
            Profile::Reviewer,
            std::slice::from_ref(&f.session),
            &f.program,
            &args,
            Some(f.root.clone()),
        )
        .unwrap();
        assert_eq!(reviewer.git.len(), 1);
        let both = reviewer.readable(std::slice::from_ref(&f.src)).unwrap();
        assert_eq!(both.git.len(), 1);
        // A second distinct linked checkout is also resolved and retained.
        let two = LaunchOptions::with_home(
            Profile::Reviewer,
            std::slice::from_ref(&f.session),
            Path::new("/bin/sh"),
            &[],
            Some(f.root.clone()),
        )
        .unwrap()
        .readable(&[f.src.clone(), f.other_src.clone()])
        .unwrap();
        assert_eq!(two.git.len(), 2);

        for profile in [
            Profile::Seat,
            Profile::Implementor,
            Profile::TestWriter,
            Profile::Debugger,
            Profile::Build,
            Profile::Test,
            Profile::Fetch,
            Profile::Source,
        ] {
            let opts = LaunchOptions::with_home(
                profile,
                std::slice::from_ref(&f.session),
                &f.program,
                &args,
                Some(f.root.clone()),
            )
            .unwrap()
            .readable(std::slice::from_ref(&f.src))
            .unwrap();
            assert!(opts.git.is_empty());
        }
    }
}
