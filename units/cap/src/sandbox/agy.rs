//! Agy's `where` selects a login layout in one binding. Never use a link
//! target as the source of a grant, or search other bindings for a login.
use rustix::fs::{FileType, Mode, OFlags, readlinkat};
use std::fs::File;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

const NATIVE: &str = ".gemini/antigravity-cli";
const UNIFIED: &str = "antigravity-oauth-token-unified";
const LEGACY: &str = "antigravity-oauth-token";
const SIDECAR: &str = "antigravity-oauth-token-unified-session";

#[cfg(target_os = "linux")]
type Grant = File;
#[cfg(target_os = "macos")]
type Grant = PathBuf;

pub(super) struct Login {
    #[cfg(target_os = "macos")]
    pub home: PathBuf,
    pub files: Vec<Grant>,
}

impl Login {
    pub fn new(home: PathBuf, binding: Option<&Path>) -> Self {
        let files = binding
            .and_then(|dir| checked_files(&home, dir).ok())
            .unwrap_or_default();
        Self {
            #[cfg(target_os = "macos")]
            home,
            files,
        }
    }
}

// NOFOLLOW on the last component alone would still allow a redirected
// .gemini or a different binding's directory.
pub(super) fn directory(path: &Path) -> io::Result<File> {
    if !hgl_ai_kit::adaptor::login::plain_absolute(path) {
        return Err(io::Error::other("expected an absolute login path"));
    }
    let flags = OFlags::DIRECTORY | OFlags::CLOEXEC;
    #[cfg(target_os = "linux")]
    let fd = rustix::fs::openat2(
        rustix::fs::CWD,
        path,
        flags | OFlags::PATH,
        Mode::empty(),
        rustix::fs::ResolveFlags::NO_SYMLINKS,
    )?;
    #[cfg(target_os = "macos")]
    let fd = rustix::fs::open(path, flags | OFlags::NOFOLLOW_ANY, Mode::empty())?;
    Ok(fd.into())
}

fn checked_files(home: &Path, binding: &Path) -> io::Result<Vec<Grant>> {
    let native = home.join(NATIVE);
    let links = directory(&binding.join(NATIVE))?;
    let link = |name: &str| match readlinkat(&links, name, Vec::new()) {
        Ok(target) => Ok(Some(target)),
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(e) => Err(io::Error::from(e)),
    };
    let matches = |target: &std::ffi::CStr, name: &str| {
        target.to_bytes() == native.join(name).as_os_str().as_bytes()
    };
    let names: &[&str] = match (link(UNIFIED)?, link(LEGACY)?, link(SIDECAR)?) {
        (Some(u), None, None) if matches(&u, UNIFIED) => &[UNIFIED],
        (Some(u), None, Some(s)) if matches(&u, UNIFIED) && matches(&s, SIDECAR) => {
            &[UNIFIED, SIDECAR]
        }
        (None, Some(l), None) if matches(&l, LEGACY) => &[LEGACY],
        // The migration alias is local to the binding. It adds no grant.
        (Some(u), Some(l), None) if matches(&u, UNIFIED) && l.to_bytes() == UNIFIED.as_bytes() => {
            &[UNIFIED]
        }
        _ => return Ok(Vec::new()),
    };
    let source = directory(&native)?;
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let open = |name: &str| -> io::Result<Grant> {
        #[cfg(target_os = "linux")]
        let file = rustix::fs::openat(
            &source,
            name,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        #[cfg(target_os = "linux")]
        let stat = rustix::fs::fstat(&file)?;
        #[cfg(target_os = "macos")]
        let stat = rustix::fs::statat(&source, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW)?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
            || stat.st_nlink != 1
            || stat.st_uid != uid
        {
            return Err(io::Error::other("invalid native login file"));
        }
        #[cfg(target_os = "linux")]
        return Ok(file.into());
        #[cfg(target_os = "macos")]
        Ok(native.join(name))
    };
    let mut files = Vec::new();
    for &name in names {
        match open(name) {
            Ok(file) => files.push(file),
            // Agy may rotate or remove its optional session file at any time. Only that
            // grant is lost (hgl-ai#3059). A file that is there but unsafe refuses all.
            Err(e) if name == SIDECAR && e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::{LaunchOptions, Profile};
    use std::fs;
    use std::os::unix::fs::symlink;

    #[test]
    fn only_run_gets_the_layout_of_its_own_binding() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let program = home.join("seat-agy");
        fs::write(&program, []).unwrap();
        let native = home.join(NATIVE);
        let mine = home.join("login/sessions/mine");
        let other = home.join("login/sessions/other");
        let links = mine.join(NATIVE);
        for dir in [&native, &links, &other] {
            fs::create_dir_all(dir).unwrap();
        }
        for name in [UNIFIED, LEGACY, SIDECAR] {
            fs::write(native.join(name), "fixture").unwrap();
        }
        let claude = home.join("login/.credentials.json");
        fs::write(&claude, "fixture").unwrap();
        symlink(claude, mine.join(".credentials.json")).unwrap();
        let grants = |profile, dir: &Path, verb: &str| {
            let opts = LaunchOptions::with_home(
                profile,
                &[dir.to_owned()],
                &program,
                &[verb.into()],
                Some(home.clone()),
            )
            .unwrap();
            assert!(opts.credential.is_none());
            opts.agy.map_or(0, |login| login.files.len())
        };
        let count = || grants(Profile::Reviewer, &mine, "run");
        let select = |name| symlink(native.join(name), links.join(name)).unwrap();
        select(SIDECAR);
        assert_eq!(count(), 0);
        select(LEGACY);
        assert_eq!(count(), 0);
        fs::remove_file(links.join(SIDECAR)).unwrap();
        assert_eq!(count(), 1);
        select(UNIFIED);
        assert_eq!(count(), 0);
        fs::remove_file(links.join(LEGACY)).unwrap();
        symlink(UNIFIED, links.join(LEGACY)).unwrap();
        assert_eq!(count(), 1);
        fs::remove_file(links.join(LEGACY)).unwrap();
        assert_eq!(count(), 1);
        select(SIDECAR);
        assert_eq!(count(), 2);
        assert_eq!(grants(Profile::Reviewer, &other, "run"), 0);
        assert_eq!(grants(Profile::Reviewer, &mine, "usage"), 0);
        assert_eq!(grants(Profile::Implementor, &mine, "run"), 0);
        assert_eq!(grants(Profile::Build, &mine, "run"), 0);
        fs::remove_file(links.join(SIDECAR)).unwrap();
        symlink(native.join(UNIFIED), links.join(SIDECAR)).unwrap();
        assert_eq!(count(), 0);
    }

    #[test]
    fn a_missing_session_file_drops_only_its_own_grant() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let home = root.join("home");
        let binding = root.join("login/sessions/mine");
        let (native, links) = (home.join(NATIVE), binding.join(NATIVE));
        for dir in [&native, &links] {
            fs::create_dir_all(dir).unwrap();
        }
        for name in [UNIFIED, SIDECAR] {
            fs::write(native.join(name), name).unwrap();
            symlink(native.join(name), links.join(name)).unwrap();
        }
        let count = || Login::new(home.clone(), Some(&binding)).files.len();
        assert_eq!(count(), 2);
        let session = native.join(SIDECAR);
        fs::remove_file(&session).unwrap();
        let login = Login::new(home.clone(), Some(&binding));
        assert_eq!(login.files.len(), 1);
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(
                login.files[0].metadata().unwrap().ino(),
                native.join(UNIFIED).metadata().unwrap().ino()
            );
        }
        #[cfg(target_os = "macos")]
        assert_eq!(login.files, [native.join(UNIFIED)]);

        // Present but unsafe: a link, a second name, not a regular file.
        let key = root.join("service.key");
        fs::write(&key, "private").unwrap();
        symlink(&key, &session).unwrap();
        assert_eq!(count(), 0);
        fs::remove_file(&session).unwrap();
        fs::hard_link(&key, &session).unwrap();
        assert_eq!(count(), 0);
        fs::remove_file(&session).unwrap();
        fs::create_dir(&session).unwrap();
        assert_eq!(count(), 0);
        fs::remove_dir(&session).unwrap();
        // The token itself is not optional.
        fs::remove_file(native.join(UNIFIED)).unwrap();
        assert_eq!(count(), 0);
    }

    #[test]
    fn a_replaced_sessions_directory_cannot_redirect_the_writable_grant() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let program = root.join("seat-agy");
        fs::write(&program, []).unwrap();
        let sessions = root.join("login/sessions");
        let mine = sessions.join("mine");
        fs::create_dir_all(&mine).unwrap();
        let prepare = || {
            LaunchOptions::with_home(
                Profile::Reviewer,
                std::slice::from_ref(&mine),
                &program,
                &["--host-file=host".into(), "run".into()],
                Some(root.clone()),
            )
        };
        let opts = prepare().unwrap();
        assert!(opts.agy.is_some());
        let moved = root.join("other/sessions");
        fs::create_dir_all(moved.join("mine")).unwrap();
        fs::rename(&sessions, root.join("saved")).unwrap();
        symlink(moved, sessions).unwrap();
        assert!(prepare().is_err());
        #[cfg(target_os = "linux")]
        assert!(directory(&opts.writable[0].path).is_err());
        #[cfg(target_os = "macos")]
        assert!({
            let stack = crate::seatbelt::Stack::MULTI_USER;
            crate::sandbox::Launch::seat(&opts, &program, stack).is_err()
        });
    }

    #[test]
    fn substituted_links_and_redirected_components_grant_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let home = root.join("home");
        let binding = root.join("login/sessions/mine");
        let links = binding.join(NATIVE);
        let native = home.join(NATIVE);
        fs::create_dir_all(&native).unwrap();
        fs::create_dir_all(&links).unwrap();
        let token = native.join(UNIFIED);
        let link = links.join(UNIFIED);
        let key = root.join("service.key");
        fs::write(&key, "private").unwrap();
        fs::write(&token, "fixture").unwrap();
        let login = || Login::new(home.clone(), Some(&binding));
        for target in [key.clone(), native.join(".").join(UNIFIED), UNIFIED.into()] {
            symlink(target, &link).unwrap();
            assert!(login().files.is_empty());
            fs::remove_file(&link).unwrap();
        }
        symlink(&token, &link).unwrap();
        let checked = login();
        assert_eq!(checked.files.len(), 1);
        for component in [
            home.clone(),
            home.join(".gemini"),
            native.clone(),
            binding.parent().unwrap().to_owned(),
            binding.clone(),
            binding.join(".gemini"),
            links,
        ] {
            let moved = root.join("moved");
            fs::rename(&component, &moved).unwrap();
            symlink(&moved, &component).unwrap();
            assert!(login().files.is_empty(), "{component:?}");
            fs::remove_file(&component).unwrap();
            fs::rename(moved, component).unwrap();
        }
        fs::remove_file(&token).unwrap();
        symlink(&key, &token).unwrap();
        assert!(login().files.is_empty());
        fs::remove_file(&token).unwrap();
        fs::hard_link(&key, &token).unwrap();
        assert!(login().files.is_empty());
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;
            assert_ne!(
                checked.files[0].metadata().unwrap().ino(),
                token.metadata().unwrap().ino()
            );
        }
        fs::remove_file(&token).unwrap();
        fs::create_dir(&token).unwrap();
        assert!(login().files.is_empty());
    }
}
