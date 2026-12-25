//! Read-only Git grants for a reviewer's linked worktree checkout (hgl-ai#5306).
//!
//! A `tree`-managed checkout has a regular `.git` file naming
//! `<work_root>/clones/<repo>/worktrees/<entry>`. Validate the two-way
//! registration against the pinned checkout descriptor with no symlink
//! components, and validate the shared `config` against a credential-free
//! allowlist before granting read-only access to the checkout's own worktree
//! folder and the shared store's objects, refs and metadata. Never grant
//! `clones/`, `clones/.locks`, other worktrees, other clones, credentials, or
//! any write.
use super::Root;
use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use std::ffi::OsStr;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Optional read-only metadata files in the shared bare clone that Git probes
/// during inspection commands (`git log`, `git diff`, `git show`, `git status`).
/// `config` is handled separately after credential-free validation.
const OPTIONAL_STORE_FILES: &[&str] = &["packed-refs", "HEAD", "shallow"];

/// Upper bound on `<common>/config` bytes read for validation.
const CONFIG_MAX: u64 = 64 << 10;

#[cfg(target_os = "linux")]
pub(super) type StoreFile = File;
#[cfg(target_os = "macos")]
pub(super) type StoreFile = PathBuf;

pub(super) struct GitRead {
    /// Pinned shared bare clone (`<work_root>/clones/<repo>`), used for
    /// writable-overlap rejection (never itself granted as a broad subpath).
    common: Root,
    /// Pinned read-only directories: the checkout's own worktree folder
    /// (`<common>/worktrees/<entry>`), `<common>/objects`, `<common>/refs`,
    /// and `<common>/info` when present as a real directory.
    pub dirs: Vec<Root>,
    /// Optional store directories absent at launch (`<common>/info`).
    /// On macOS Seatbelt, probing an absent path outside every allow rule
    /// returns `EPERM` instead of `ENOENT`, which makes Git fail.
    #[cfg(target_os = "macos")]
    pub absent_dirs: Vec<PathBuf>,
    /// Read-only regular files inside `<common>`: validated `config` plus
    /// [`OPTIONAL_STORE_FILES`].
    /// On Linux, opened/pinned file descriptors (`O_NOFOLLOW`).
    /// On macOS, literal canonical paths (never symlinks).
    pub files: Vec<StoreFile>,
    /// `<work_root>/clones/.locks`, refused for writable overlaps on both hosts
    /// and denied in `final_rules` on macOS as defense in depth.
    pub locks: PathBuf,
}

impl GitRead {
    pub(super) fn worktree_dir(&self) -> &Path {
        &self.dirs[0].path
    }

    /// Whether `write` intersects the shared clone store, this worktree's
    /// metadata, or `clones/.locks`.
    pub(super) fn overlaps(&self, write: &Root) -> bool {
        if self.common.within(write) || write.within(&self.common) {
            return true;
        }
        if self
            .dirs
            .iter()
            .any(|dir| dir.within(write) || write.within(dir))
        {
            return true;
        }
        if write.path == self.locks || write.path.starts_with(&self.locks) {
            return true;
        }
        Root::open(&self.locks).is_ok_and(|locks| locks.within(write) || write.within(&locks))
    }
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

fn config_is_safe(file: &File) -> bool {
    let mut text = String::new();
    if file.take(CONFIG_MAX + 1).read_to_string(&mut text).is_err()
        || text.len() > CONFIG_MAX as usize
    {
        return false;
    }
    parse_safe_config(&text)
}

fn parse_safe_config(text: &str) -> bool {
    if text
        .bytes()
        .any(|b| b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r'))
    {
        return false;
    }
    let mut section: Option<(String, bool)> = None;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        // Fail closed on line continuations.
        if line.ends_with('\\') {
            return false;
        }
        if let Some(rest) = line.strip_prefix('[') {
            let Some(header) = parse_section_header(rest) else {
                return false;
            };
            section = Some(header);
            continue;
        }
        let Some((sec, has_sub)) = &section else {
            return false;
        };
        let Some((key, value)) = parse_entry(line) else {
            return false;
        };
        if !allowed_entry(sec, *has_sub, &key, value.as_deref()) {
            return false;
        }
    }
    true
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
                let (_, esc) = chars.next()?;
                if !matches!(esc, '\\' | '"') {
                    return None;
                }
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

const CORE_KEYS: &[&str] = &[
    "repositoryformatversion",
    "filemode",
    "bare",
    "logallrefupdates",
    "ignorecase",
    "precomposeunicode",
    "symlinks",
    "autocrlf",
    "safecrlf",
    "eol",
    "quotepath",
    "hookspath",
    "sharedrepository",
    "hidedotfiles",
    "trustctime",
    "checkstat",
    "fscache",
    "longpaths",
    "protecthfs",
    "protectntfs",
];

const EXTENSION_KEYS: &[&str] = &[
    "objectformat",
    "refstorage",
    "worktreeconfig",
    "relativeworktrees",
    "preciousobjects",
    "partialclone",
];

const REMOTE_KEYS: &[&str] = &[
    "fetch",
    "mirror",
    "tagopt",
    "prune",
    "prunetags",
    "promisor",
    "partialclonefilter",
];

const BRANCH_KEYS: &[&str] = &[
    "remote",
    "merge",
    "rebase",
    "autosetupmerge",
    "autosetuprebase",
];

const SUBMODULE_KEYS: &[&str] = &[
    "active",
    "update",
    "branch",
    "ignore",
    "fetchrecursesubmodules",
    "shallow",
];

fn allowed_entry(section: &str, has_sub: bool, key: &str, value: Option<&str>) -> bool {
    match (section, has_sub) {
        ("core", false) => CORE_KEYS.contains(&key),
        ("extensions", false) => EXTENSION_KEYS.contains(&key),
        ("remote", true) => match key {
            "url" | "pushurl" => value.is_some_and(is_credential_free_url),
            _ => REMOTE_KEYS.contains(&key),
        },
        ("branch", true) => BRANCH_KEYS.contains(&key),
        ("submodule", true) => match key {
            "url" => value.is_some_and(is_credential_free_url),
            _ => SUBMODULE_KEYS.contains(&key),
        },
        _ => false,
    }
}

fn is_credential_free_url(url: &str) -> bool {
    if url.is_empty() || url.contains(['?', '#', '\n', '\r']) {
        return false;
    }
    if let Some((_, after_scheme)) = url.split_once("://") {
        let authority = after_scheme.split('/').next().unwrap_or("");
        return !authority.contains('@');
    }
    let head = url.split('/').next().unwrap_or("");
    if head.contains('@') && head.contains(':') {
        return head.split_once('@').is_some_and(|(user, _)| user == "git");
    }
    true
}

/// Resolve read-only Git store grants for the already-pinned checkout `src`
/// when it has a validated two-way linked worktree registration under
/// `<work_root>/clones/<repo>/worktrees/<entry>` and a credential-free shared
/// `config`. Returns `None` for standalone repositories, non-Git directories,
/// symlinked pointers, replaced checkouts, or unsafe config.
pub(super) fn resolve(src: &Root) -> Option<GitRead> {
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
    let config_file = open_regular_at(&common.dir, "config")?;
    if !config_is_safe(&config_file) {
        return None;
    }
    let objects = common.open_no_symlinks(Path::new("objects")).ok()?;
    let refs = common.open_no_symlinks(Path::new("refs")).ok()?;
    if objects.path != common.path.join("objects") || refs.path != common.path.join("refs") {
        return None;
    }
    let mut dirs = vec![gitdir, objects, refs];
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
    #[cfg(target_os = "linux")]
    files.push(config_file);
    #[cfg(target_os = "macos")]
    files.push(common.path.join("config"));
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
    Some(GitRead {
        common,
        dirs,
        #[cfg(target_os = "macos")]
        absent_dirs,
        files,
        locks: work_root.path.join("clones/.locks"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::{LaunchOptions, Profile};
    use std::fs;
    use std::os::unix::fs::symlink;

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
            let safe_config = format!(
                "[core]\n\tbare = true\n\thooksPath = {}\n\
                 [remote \"origin\"]\n\turl = https://forge.example.invalid/o/demo.git\n\
                 \tfetch = +refs/heads/*:refs/remotes/origin/*\n",
                common.join("hooks").display()
            );
            fs::write(common.join("config"), safe_config).unwrap();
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
        let dir_paths: Vec<&Path> = resolved.dirs.iter().map(|r| r.path.as_path()).collect();
        assert_eq!(
            dir_paths,
            [
                f.gitdir.as_path(),
                f.common.join("objects").as_path(),
                f.common.join("refs").as_path(),
                f.common.join("info").as_path(),
            ]
        );
        #[cfg(target_os = "linux")]
        assert_eq!(resolved.files.len(), 3);
        #[cfg(target_os = "macos")]
        {
            assert_eq!(
                resolved.files,
                [
                    f.common.join("config"),
                    f.common.join("packed-refs"),
                    f.common.join("HEAD"),
                    f.common.join("shallow"),
                ]
            );
            assert!(resolved.absent_dirs.is_empty());
            assert_eq!(resolved.locks, f.work.join("clones/.locks"));
        }

        // Intermediate symlink in `.git` (e.g. `src/alias -> common/worktrees`, `gitdir: alias/src`).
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
        let skipped = resolve(&f.open_src()).unwrap();
        let skipped_dirs: Vec<&Path> = skipped.dirs.iter().map(|r| r.path.as_path()).collect();
        assert!(!skipped_dirs.contains(&f.common.join("info").as_path()));
        #[cfg(target_os = "linux")]
        assert_eq!(skipped.files.len(), 2);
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

        // Restore valid pointer, then test tampered commondir, symlink .git, symlink objects.
        fs::write(&dot_git, format!("gitdir: {}\n", f.gitdir.display())).unwrap();
        assert!(resolve(&f.open_src()).is_some());

        let other_clone = format!("{}\n", f.work.join("clones/other").display());
        fs::write(f.gitdir.join("commondir"), other_clone).unwrap();
        assert!(resolve(&f.open_src()).is_none());
        fs::write(f.gitdir.join("commondir"), "../..\n").unwrap();

        fs::remove_dir(f.common.join("objects")).unwrap();
        symlink(&f.session, f.common.join("objects")).unwrap();
        assert!(resolve(&f.open_src()).is_none());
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
    fn shared_config_fails_closed_on_credentials_or_unknown_settings() {
        let f = Fixture::new();
        let config = f.common.join("config");
        for safe in [
            "[core]\n\tbare = true\n\trepositoryformatversion = 0\n\
             [remote \"origin\"]\n\turl = https://forge.example.invalid/o/demo.git\n",
            "[core]\n\tbare = true\n\
             [remote \"origin\"]\n\turl = git@forge.example.invalid:o/demo.git\n",
            "[core]\n\tbare = true\n[remote \"origin\"]\n\turl = /local/seed\n",
        ] {
            fs::write(&config, safe).unwrap();
            assert!(resolve(&f.open_src()).is_some(), "{safe}");
        }
        for unsafe_cfg in [
            "[core]\n\tbare = true\n\
             [remote \"origin\"]\n\turl = https://user:secret@forge.example.invalid/o/demo.git\n",
            "[core]\n\tbare = true\n\
             [remote \"origin\"]\n\turl = https://token@forge.example.invalid/o/demo.git\n",
            "[core]\n\tbare = true\n\
             [remote \"origin\"]\n\turl = https://forge.example.invalid/o/demo.git?token=x\n",
            "[core]\n\tbare = true\n\
             [remote \"origin\"]\n\turl = git:secret@forge.example.invalid:o/demo.git\n",
            "[core]\n\tbare = true\n\
             [remote \"origin\"]\n\turl = token@forge.example.invalid:o/demo.git\n",
            "[core]\n\tbare = true\n\
             [http]\n\textraHeader = Authorization: Bearer secret\n",
            "[core]\n\tbare = true\n[credential]\n\thelper = store\n",
            "[core]\n\tbare = true\n[include]\n\tpath = /etc/passwd\n",
            "[core]\n\tbare = true\n\tsshCommand = ssh -i secret\n",
            "[core]\n\tbare = true\n[url \"https://token@forge/\"]\n\tinsteadOf = https://forge/\n",
            "[core]\n\tbare = true\\\n",
        ] {
            fs::write(&config, unsafe_cfg).unwrap();
            assert!(resolve(&f.open_src()).is_none(), "{unsafe_cfg}");
        }
        // Missing or symlinked config also fails closed.
        let secret = f.root.join("secret-config");
        fs::write(&secret, "[core]\n\tbare = true\n").unwrap();
        fs::remove_file(&config).unwrap();
        assert!(resolve(&f.open_src()).is_none());
        symlink(&secret, &config).unwrap();
        assert!(resolve(&f.open_src()).is_none());
    }

    #[test]
    fn replaced_checkout_directory_does_not_bind_to_replacements_store() {
        let f = Fixture::new();
        let pinned = f.open_src();
        // Swap another registered checkout into `f.src`'s path after pinning.
        let saved = f.work.join("saved-src");
        fs::rename(&f.src, &saved).unwrap();
        fs::rename(&f.other_src, &f.src).unwrap();
        let dot_git = format!("{}\n", f.src.join(".git").display());
        fs::write(f.other_gitdir.join("gitdir"), dot_git).unwrap();
        // `pinned` still holds the original inode, so the replacement's reverse
        // gitdir does not match `pinned`.
        assert!(resolve(&pinned).is_none());
        // Restoring original directory succeeds again.
        fs::rename(&f.src, &f.other_src).unwrap();
        fs::rename(&saved, &f.src).unwrap();
        assert!(resolve(&pinned).is_some());
    }

    #[test]
    fn writable_overlap_with_reviewer_git_store_is_rejected() {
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
            let err = opts.check_readable(&scratch).unwrap_err();
            assert_eq!(
                err.to_string(),
                "a writable directory overlaps the reviewer Git store",
                "{bad:?}"
            );
        }
        // When the checkout comes from `--cwd`, even `work_root` itself is caught
        // by the Git store overlap check.
        for bad in std::iter::once(&f.work).chain(&store_paths) {
            let opts = LaunchOptions::with_home(
                Profile::Reviewer,
                std::slice::from_ref(bad),
                &f.program,
                &seat_args,
                Some(f.root.clone()),
            )
            .unwrap();
            let err = opts.check_readable(&scratch).unwrap_err();
            assert_eq!(
                err.to_string(),
                "a writable directory overlaps the reviewer Git store",
                "{bad:?}"
            );
        }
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
        // Adding the same checkout via --readable deduplicates.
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
