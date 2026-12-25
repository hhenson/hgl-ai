//! Read-only Git grants for a reviewer's linked worktree checkout (hgl-ai#5306).
//!
//! A `tree`-managed checkout has a regular `.git` file naming
//! `<work_root>/clones/<repo>/worktrees/<entry>`. Validate the two-way
//! registration before granting read-only access to the checkout's own
//! worktree folder and the shared store's objects, refs and read-only
//! metadata. Never grant `clones/`, `clones/.locks`, other worktrees,
//! other clones, credentials, or any write.
use super::Root;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
#[cfg(target_os = "macos")]
use std::path::PathBuf;

/// Read-only files in the shared bare clone that Git reads or probes during
/// inspection commands (`git log`, `git diff`, `git show`, `git status`).
const STORE_FILES: &[&str] = &["config", "packed-refs", "HEAD", "shallow"];

#[cfg(target_os = "linux")]
pub(super) type StoreFile = File;
#[cfg(target_os = "macos")]
pub(super) type StoreFile = PathBuf;

pub(super) struct GitRead {
    /// Pinned read-only directories: the checkout's own worktree folder
    /// (`<common>/worktrees/<entry>`), `<common>/objects`, `<common>/refs`,
    /// and `<common>/info` when present as a real directory.
    pub dirs: Vec<Root>,
    /// Optional store directories absent at launch (`<common>/info`).
    /// On macOS Seatbelt, probing an absent path outside every allow rule
    /// returns `EPERM` instead of `ENOENT`, which makes Git fail.
    #[cfg(target_os = "macos")]
    pub absent_dirs: Vec<PathBuf>,
    /// Read-only regular files from [`STORE_FILES`] inside `<common>`.
    /// On Linux, only those present as regular files (pinned via `O_PATH | O_NOFOLLOW`).
    /// On macOS, literal canonical paths when regular or absent (never symlinks).
    pub files: Vec<StoreFile>,
    /// `<work_root>/clones/.locks`, denied in `final_rules` on macOS as defense in depth.
    #[cfg(target_os = "macos")]
    pub locks: PathBuf,
}

impl GitRead {
    pub(super) fn worktree_dir(&self) -> &Path {
        &self.dirs[0].path
    }
}

fn pointer(path: &Path) -> Option<String> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    file.take(8193).read_to_string(&mut text).ok()?;
    if text.len() > 8192 {
        return None;
    }
    Some(text.trim_end_matches(['\r', '\n']).to_owned())
}

fn is_regular_file(path: &Path) -> bool {
    File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .and_then(|file| file.metadata())
        .is_ok_and(|meta| meta.is_file())
}

/// Resolve read-only Git store grants for `src` when it is a validated linked
/// worktree under `<work_root>/clones/<repo>/worktrees/<entry>`. Returns `None`
/// for standalone repositories, non-Git directories, or any tampered pointer.
pub(super) fn resolve(src: &Path) -> Option<GitRead> {
    let src = Root::open(&src.canonicalize().ok()?).ok()?.path;
    let text = pointer(&src.join(".git"))?;
    let target = text.strip_prefix("gitdir: ")?;
    if target.is_empty() || target.ends_with('/') || target.contains('\0') {
        return None;
    }
    let raw_gitdir = src.join(target);
    if !fs::symlink_metadata(&raw_gitdir).ok()?.is_dir() {
        return None;
    }
    let gitdir = Root::open(&raw_gitdir.canonicalize().ok()?).ok()?;
    let worktrees = gitdir.path.parent()?;
    if worktrees.file_name() != Some(OsStr::new("worktrees")) {
        return None;
    }
    let common = Root::open(worktrees.parent()?).ok()?;
    if gitdir.path.parent() != Some(common.path.join("worktrees").as_path()) {
        return None;
    }
    let clones = common.path.parent()?;
    if clones.file_name() != Some(OsStr::new("clones")) {
        return None;
    }
    let work_root = Root::open(clones.parent()?).ok()?;
    let repo = common.path.file_name()?.to_str()?;
    if !hgl_ai_kit::hub::is_repo(repo)
        || common.path != work_root.path.join("clones").join(repo)
        || !src.starts_with(&work_root.path)
        || src.starts_with(work_root.path.join("clones"))
    {
        return None;
    }
    if !is_regular_file(&gitdir.path.join("HEAD")) {
        return None;
    }
    let commondir = pointer(&gitdir.path.join("commondir"))?;
    let resolved_common = Root::open(&gitdir.path.join(&commondir).canonicalize().ok()?).ok()?;
    if resolved_common.path != common.path {
        return None;
    }
    let back = pointer(&gitdir.path.join("gitdir"))?;
    let back = gitdir.path.join(&back);
    if back.file_name() != Some(OsStr::new(".git")) {
        return None;
    }
    let back_parent = Root::open(&back.parent()?.canonicalize().ok()?).ok()?;
    if back_parent.path != src {
        return None;
    }
    let objects = Root::open(&common.path.join("objects")).ok()?;
    let refs = Root::open(&common.path.join("refs")).ok()?;
    if objects.path != common.path.join("objects") || refs.path != common.path.join("refs") {
        return None;
    }
    let mut dirs = vec![gitdir, objects, refs];
    #[cfg(target_os = "macos")]
    let mut absent_dirs = Vec::new();
    let info = common.path.join("info");
    let info_meta = fs::symlink_metadata(&info);
    if let Ok(meta) = &info_meta
        && meta.is_dir()
        && let Ok(root) = Root::open(&info)
        && root.path == info
    {
        dirs.push(root);
    }
    #[cfg(target_os = "macos")]
    if info_meta.is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        absent_dirs.push(info);
    }
    let mut files = Vec::new();
    for name in STORE_FILES {
        let path = common.path.join(name);
        #[cfg(target_os = "linux")]
        if let Ok(file) = File::options()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&path)
            && file.metadata().is_ok_and(|meta| meta.is_file())
        {
            files.push(file);
        }
        #[cfg(target_os = "macos")]
        if fs::symlink_metadata(&path).map_or_else(
            |e| e.kind() == std::io::ErrorKind::NotFound,
            |meta| meta.is_file(),
        ) {
            files.push(path);
        }
    }
    Some(GitRead {
        dirs,
        #[cfg(target_os = "macos")]
        absent_dirs,
        files,
        #[cfg(target_os = "macos")]
        locks: work_root.path.join("clones/.locks"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::{LaunchOptions, Profile};
    use std::os::unix::fs::symlink;

    struct Fixture {
        _tmp: tempfile::TempDir,
        root: std::path::PathBuf,
        work: std::path::PathBuf,
        common: std::path::PathBuf,
        gitdir: std::path::PathBuf,
        other_gitdir: std::path::PathBuf,
        src: std::path::PathBuf,
        session: std::path::PathBuf,
        program: std::path::PathBuf,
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
                &session,
            ] {
                fs::create_dir_all(dir).unwrap();
            }
            fs::write(common.join("config"), "[core]\n\tbare = true\n").unwrap();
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
            let other_dot_git = format!("{}\n", work.join("other/src/.git").display());
            fs::write(other_gitdir.join("gitdir"), other_dot_git).unwrap();
            fs::write(&dot_git, format!("gitdir: {}\n", gitdir.display())).unwrap();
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
                session,
                program,
            }
        }
    }

    #[test]
    fn validates_two_way_worktree_registration_and_rejects_tampered_pointers() {
        let f = Fixture::new();
        let resolved = resolve(&f.src).unwrap();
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

        // A symlinked optional file or info directory is skipped, never followed.
        let secret = f.root.join("secret");
        fs::write(&secret, "private").unwrap();
        fs::remove_file(f.common.join("packed-refs")).unwrap();
        symlink(&secret, f.common.join("packed-refs")).unwrap();
        fs::remove_dir(f.common.join("info")).unwrap();
        symlink(&f.session, f.common.join("info")).unwrap();
        let skipped = resolve(&f.src).unwrap();
        let skipped_dirs: Vec<&Path> = skipped.dirs.iter().map(|r| r.path.as_path()).collect();
        assert!(!skipped_dirs.contains(&f.common.join("info").as_path()));
        #[cfg(target_os = "linux")]
        assert_eq!(skipped.files.len(), 2);
        #[cfg(target_os = "macos")]
        assert!(!skipped.files.contains(&f.common.join("packed-refs")));
        fs::remove_file(f.common.join("packed-refs")).unwrap();
        fs::remove_file(f.common.join("info")).unwrap();

        // Pointing to another checkout's worktree fails the reverse gitdir check.
        let dot_git = f.src.join(".git");
        let back = format!("{}\n", dot_git.display());
        fs::write(&dot_git, format!("gitdir: {}\n", f.other_gitdir.display())).unwrap();
        assert!(resolve(&f.src).is_none());

        // Pointing to a .locks repository fails is_repo.
        let fake_locks = f.work.join("clones/.locks/worktrees/x");
        fs::create_dir_all(&fake_locks).unwrap();
        fs::create_dir_all(f.work.join("clones/.locks/objects")).unwrap();
        fs::create_dir_all(f.work.join("clones/.locks/refs")).unwrap();
        fs::write(fake_locks.join("HEAD"), "abc\n").unwrap();
        fs::write(fake_locks.join("commondir"), "../..\n").unwrap();
        fs::write(fake_locks.join("gitdir"), &back).unwrap();
        fs::write(&dot_git, format!("gitdir: {}\n", fake_locks.display())).unwrap();
        assert!(resolve(&f.src).is_none());

        // Restore valid pointer, then test tampered commondir, symlink .git, symlink objects.
        fs::write(&dot_git, format!("gitdir: {}\n", f.gitdir.display())).unwrap();
        assert!(resolve(&f.src).is_some());

        let other_clone = format!("{}\n", f.work.join("clones/other").display());
        fs::write(f.gitdir.join("commondir"), other_clone).unwrap();
        assert!(resolve(&f.src).is_none());
        fs::write(f.gitdir.join("commondir"), "../..\n").unwrap();

        fs::remove_dir(f.common.join("objects")).unwrap();
        symlink(&f.session, f.common.join("objects")).unwrap();
        assert!(resolve(&f.src).is_none());
        fs::remove_file(f.common.join("objects")).unwrap();
        fs::create_dir(f.common.join("objects")).unwrap();

        // Symlinked .git file is rejected.
        let external = f.root.join("dotgit");
        fs::write(&external, format!("gitdir: {}\n", f.gitdir.display())).unwrap();
        fs::remove_file(f.src.join(".git")).unwrap();
        symlink(&external, f.src.join(".git")).unwrap();
        assert!(resolve(&f.src).is_none());

        // Standalone .git directory needs no extra grant.
        fs::remove_file(f.src.join(".git")).unwrap();
        fs::create_dir(f.src.join(".git")).unwrap();
        assert!(resolve(&f.src).is_none());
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
