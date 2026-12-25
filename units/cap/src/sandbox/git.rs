//! Read-only Git grants for a reviewer's linked worktree checkout (hgl-ai#5306).
//!
//! A `tree`-managed checkout has a regular `.git` file naming
//! `<work_root>/clones/<repo>/worktrees/<entry>`. Validate the two-way
//! registration against the pinned checkout descriptor with no symlink
//! components, and synthesize a credential-free projection of `[core]` and
//! `[extensions]` from `<common>/config` so `<common>/config` itself is never
//! granted on either host. Never grant `clones/`, `clones/.locks`,
//! `<common>/config`, other worktrees, other clones, credentials, or any write.
use super::Root;
use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

/// Optional read-only metadata files in the shared bare clone that Git probes
/// during inspection commands (`git log`, `git diff`, `git show`, `git status`).
/// `<common>/config` is never granted; a credential-free projection is served
/// from cap's read-only view directory instead.
const OPTIONAL_STORE_FILES: &[&str] = &["packed-refs", "HEAD", "shallow"];

/// Entries symlinked from the projected worktree view into `<gitdir>`.
const WORKTREE_LINKS: &[&str] = &[
    "HEAD",
    "index",
    "logs",
    "modules",
    "ORIG_HEAD",
    "FETCH_HEAD",
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "AUTO_MERGE",
    "shallow",
    "refs",
];

/// Entries symlinked from the projected common view into `<common>`.
const COMMON_LINKS: &[&str] = &["objects", "refs", "info", "packed-refs", "HEAD", "shallow"];

/// Upper bound on `<common>/config` bytes read for projection.
const CONFIG_MAX: u64 = 64 << 10;

/// Safe `[core]` boolean/enum keys copied into the projected config.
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
}

/// Read-only Git store grants and credential-free config projection for one
/// validated reviewer checkout.
pub(super) struct GitGrant {
    pub src_path: PathBuf,
    pub common_path: PathBuf,
    pub projected_config: String,
    /// Pinned read-only directories: `<common>/worktrees/<entry>`,
    /// `<common>/objects`, `<common>/refs`, and `<common>/info` (when present).
    pub dirs: Vec<Root>,
    /// Optional store directories absent at launch (`<common>/info`, macOS).
    #[cfg(target_os = "macos")]
    pub absent_dirs: Vec<PathBuf>,
    /// Optional read-only store files (`packed-refs`, `HEAD`, `shallow`).
    pub files: Vec<StoreFile>,
}

/// A materialized read-only Git view whose `common/config` is cap's synthesized
/// credential-free file and whose other entries symlink to the granted store.
pub(super) struct ProjectedView {
    pub root: PathBuf,
    pub git_dir: PathBuf,
    pub work_tree: PathBuf,
}

impl GitGrant {
    pub(super) fn worktree_dir(&self) -> &Path {
        &self.dirs[0].path
    }

    /// Populate an empty private `dir` (mode 0700) with `common/` and
    /// `worktree/` subdirectories so `GIT_DIR` + `GIT_WORK_TREE` use the
    /// projected credential-free config without ever opening `<common>/config`.
    pub(super) fn materialize(&self, dir: &Path) -> io::Result<ProjectedView> {
        let common_dir = dir.join("common");
        let worktree_dir = dir.join("worktree");
        fs::create_dir(&common_dir)?;
        fs::create_dir(&worktree_dir)?;
        write_ro(&common_dir.join("config"), &self.projected_config)?;
        for name in COMMON_LINKS {
            symlink(self.common_path.join(name), common_dir.join(name))?;
        }
        write_ro(&worktree_dir.join("commondir"), "../common\n")?;
        let dot_git = format!("{}\n", self.src_path.join(".git").display());
        write_ro(&worktree_dir.join("gitdir"), &dot_git)?;
        let gitdir = self.worktree_dir();
        for name in WORKTREE_LINKS {
            symlink(gitdir.join(name), worktree_dir.join(name))?;
        }
        Ok(ProjectedView {
            root: dir.to_path_buf(),
            git_dir: worktree_dir,
            work_tree: self.src_path.clone(),
        })
    }
}

pub(super) struct ResolvedGit {
    pub boundary: GitBoundary,
    pub grant: Option<GitGrant>,
}

fn write_ro(path: &Path, content: &str) -> io::Result<()> {
    fs::write(path, content)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o444))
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
        // Legacy `[section.subsection]` syntax.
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

fn is_short_token(val: &str) -> bool {
    !val.is_empty()
        && val.len() <= 16
        && val
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn is_bool_token(val: &str) -> bool {
    val.eq_ignore_ascii_case("true") || val.eq_ignore_ascii_case("false")
}

/// Extract only safe `[core]` and `[extensions]` repository-format entries into
/// a fresh config string. Every other section (`[remote]`, `[http]`,
/// `[credential]`, `[url]`, `[include]`, `[branch]`, `[submodule]`, comments,
/// subsections) is omitted so no URL, header or credential can ever be exposed.
/// Fails closed if the repo is not bare or uses an unsupported format/extension.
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
    let mut core_entries: BTreeMap<&'static str, String> = BTreeMap::new();
    let mut ext_entries: BTreeMap<&'static str, String> = BTreeMap::new();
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
                    let val = value.as_deref()?;
                    format_version = match val {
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
                    if let Some(&allowed) = PROJECTED_CORE_KEYS.iter().find(|&&k| k == other) {
                        let val = value.as_deref().unwrap_or("true");
                        if !is_short_token(val) {
                            return None;
                        }
                        core_entries.insert(allowed, val.to_owned());
                    }
                }
            }
        } else {
            match key.as_str() {
                "objectformat" => {
                    let val = value.as_deref()?.to_ascii_lowercase();
                    if !matches!(val.as_str(), "sha1" | "sha256") {
                        return None;
                    }
                    ext_entries.insert("objectFormat", val);
                }
                "refstorage" => {
                    let val = value.as_deref()?.to_ascii_lowercase();
                    if val != "files" {
                        return None;
                    }
                    ext_entries.insert("refStorage", val);
                }
                "preciousobjects" => {
                    let val = value.as_deref().unwrap_or("true").to_ascii_lowercase();
                    if !is_bool_token(&val) {
                        return None;
                    }
                    ext_entries.insert("preciousObjects", val);
                }
                "worktreeconfig" | "relativeworktrees" => {
                    let val = value.as_deref().unwrap_or("true");
                    if !is_bool_token(val) {
                        return None;
                    }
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
///
/// Returns `None` when `src` is not a validated linked worktree under
/// `<work_root>/clones/<repo>/worktrees/<entry>`. Once the two-way worktree
/// registration is validated, always returns `Some(ResolvedGit { boundary, .. })`
/// so writable-overlap checks protect the clone store even when `grant` fails
/// closed (`None`).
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
    let gitdir_grant = gitdir.open_no_symlinks(Path::new(".")).ok()?;
    if !gitdir_grant.same(gitdir) || gitdir_grant.path != gitdir.path {
        return None;
    }
    let objects = common.open_no_symlinks(Path::new("objects")).ok()?;
    let refs = common.open_no_symlinks(Path::new("refs")).ok()?;
    if objects.path != common.path.join("objects") || refs.path != common.path.join("refs") {
        return None;
    }
    let mut dirs = vec![gitdir_grant, objects, refs];
    #[cfg(target_os = "macos")]
    let mut absent_dirs = Vec::new();
    let info_stat = rustix::fs::statat(&common.dir, "info", AtFlags::SYMLINK_NOFOLLOW);
    if let Ok(st) = &info_stat
        && FileType::from_raw_mode(st.st_mode) == FileType::Directory
        && let Ok(info) = common.open_no_symlinks(Path::new("info"))
        && info.path == common.path.join("info")
    {
        dirs.push(info);
    }
    #[cfg(target_os = "macos")]
    if info_stat.is_err_and(|e| e == rustix::io::Errno::NOENT) {
        absent_dirs.push(common.path.join("info"));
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
    Some(GitGrant {
        src_path: src.path.clone(),
        common_path: common.path.clone(),
        projected_config,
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
                f.gitdir.as_path(),
                f.common.join("objects").as_path(),
                f.common.join("refs").as_path(),
                f.common.join("info").as_path(),
            ]
        );
        // `<common>/config` is never in `files`; a credential-free projection is synthesized.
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
    fn projected_config_strips_all_remotes_headers_and_subsections_and_fails_closed() {
        let f = Fixture::new();
        let config = f.common.join("config");
        for noisy in [
            "[core]\n\tbare = true\n\tfilemode = true\n\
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
        // Non-bare, unsupported format version, unknown extension, or missing/symlinked
        // config fails closed (grant is None) while keeping the store boundary intact.
        for bad in [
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
        // Check both with a valid config and with a config that makes grants fail closed.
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
        // Replacing the directory at `f.src` does not change the pinned descriptor.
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

        let via_readable = LaunchOptions::with_home(
            Profile::Reviewer,
            std::slice::from_ref(&f.session),
            Path::new("/bin/sh"),
            &[],
            Some(f.root.clone()),
        )
        .unwrap()
        .readable(std::slice::from_ref(&f.src))
        .unwrap();
        assert_eq!(via_readable.git.len(), 1);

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
