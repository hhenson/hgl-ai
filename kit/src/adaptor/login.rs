//! A login's directory, placed by the account's name (seat adaptors card: no contract
//! holds a path), and each binding's directory under it.
//!
//! The checks are v2's `crates/config/src/provider.rs` `login_dir` (`plain_absolute`,
//! `private_directory`, apart from the runtime's native directory). Written new: the
//! place. v2 read each login profile's `config_dir` from the bridge's `config.toml`;
//! a v3 adaptor places it under the root of its settings, `<logins>/<account>`, so two
//! accounts are two directories apart by construction.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use super::binding::Binding;

/// The home of this user in the system's list, which a Seatbelt profile lets a run read.
// new-copy: exception: moved to kit for hgl-ai#8771; unit copies removed in hgl-ai#8776 and hgl-ai#7882
pub fn account_home() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt as _;
    let mut buffer = vec![0; 16 * 1024];
    let mut found = std::ptr::null_mut();
    // SAFETY: the row is plain data, and every pointer is valid for its length. A row that
    // was found points into the buffer, which outlives the copy of its directory.
    let dir = unsafe {
        let mut row: libc::passwd = std::mem::zeroed();
        let uid = libc::geteuid();
        let failed = libc::getpwuid_r(uid, &mut row, buffer.as_mut_ptr(), buffer.len(), &mut found);
        if failed != 0 || found.is_null() || row.pw_dir.is_null() {
            return None;
        }
        std::ffi::CStr::from_ptr(row.pw_dir).to_bytes().to_vec()
    };
    Some(PathBuf::from(OsString::from_vec(dir))).filter(|dir| dir.is_absolute())
}

/// Why a login's directory cannot be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginError {
    /// There is no directory for the account (`no-login`).
    Missing(PathBuf),
    /// It is there but not usable as a login's directory.
    Unusable(&'static str),
}

impl std::fmt::Display for LoginError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LoginError::Missing(_) => write!(f, "the login is missing"),
            LoginError::Unusable(why) => write!(f, "{why}"),
        }
    }
}

pub fn plain_absolute(path: &Path) -> bool {
    path.is_absolute()
        && !path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
}

/// `path` resolved through what of it is there, with the rest kept as written: v2's
/// `canonical_or_missing` (`crates/config/src/provider.rs`), so that a directory that
/// is not there yet is compared where it would be.
pub fn canonical_or_missing(path: &Path) -> Result<PathBuf, &'static str> {
    const BAD: &str = "invalid directory: use an absolute path without `..`";
    if !plain_absolute(path) {
        return Err(BAD);
    }
    let mut parent = path;
    let mut tail = Vec::new();
    while !parent.exists() {
        tail.push(parent.file_name().ok_or(BAD)?.to_os_string());
        parent = parent.parent().ok_or(BAD)?;
    }
    let mut result = parent.canonicalize().map_err(|_| BAD)?;
    for part in tail.iter().rev() {
        result.push(part);
    }
    Ok(result)
}

fn private_directory(meta: &std::fs::Metadata, uid: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.is_dir() && meta.uid() == uid && meta.mode() & 0o7777 == 0o700
}

/// Where the logins of this adaptor are.
#[derive(Debug, Clone)]
pub struct Logins {
    pub root: PathBuf,
    /// The CLI's own directory when no variable points it elsewhere. No
    /// login's directory may be in it or hold it.
    pub native: Option<PathBuf>,
}

impl Logins {
    /// The account's directory, whether or not it is there.
    pub fn dir(&self, account: &str) -> PathBuf {
        self.root.join(account)
    }

    /// Whether `account`'s directory may be placed: an absolute path without `..`, apart
    /// from the native directory, whether or not either is there yet. A login checks this
    /// before it makes anything.
    pub fn placeable(&self, account: &str) -> Result<PathBuf, LoginError> {
        let path = self.dir(account);
        // A relative path or `..` would resolve differently for two callers (hgl-ai#2453).
        if !plain_absolute(&path) {
            return Err(LoginError::Unusable(
                "login directory must be an absolute path without `..`",
            ));
        }
        let dir = canonical_or_missing(&path).map_err(LoginError::Unusable)?;
        if let Some(native) = self.native.as_deref() {
            let native = canonical_or_missing(native).map_err(LoginError::Unusable)?;
            if native.starts_with(&dir) || dir.starts_with(&native) {
                return Err(LoginError::Unusable("login directories must be separate"));
            }
        }
        Ok(path)
    }

    /// The checked directory of `account`: private to this user, and apart from the
    /// native directory.
    pub fn checked(&self, account: &str) -> Result<PathBuf, LoginError> {
        let path = self.placeable(account)?;
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(LoginError::Missing(path));
            }
            Err(_) => return Err(LoginError::Unusable("cannot inspect login directory")),
        };
        // SAFETY: geteuid has no preconditions.
        if !private_directory(&meta, unsafe { libc::geteuid() }) {
            return Err(LoginError::Unusable(
                "login directory must be a private directory owned by this user",
            ));
        }
        path.canonicalize()
            .map_err(|_| LoginError::Unusable("cannot inspect login directory"))
    }

    /// Make the account's directory, private, if it is not there.
    pub fn create(&self, account: &str) -> std::io::Result<PathBuf> {
        use std::os::unix::fs::DirBuilderExt as _;
        let mut b = std::fs::DirBuilder::new();
        b.recursive(true).mode(0o700);
        b.create(&self.root)?;
        let dir = self.dir(account);
        b.create(&dir)?;
        Ok(dir)
    }
}

/// The directory under a login in which one binding's copy of its session is kept
/// (`where`).
pub fn binding_dir(login: &Path, b: &Binding) -> PathBuf {
    login.join("sessions").join(b.key())
}

/// Where `forget` notes what it forgot, so that a forgotten session is not continued.
pub fn forgotten_mark(login: &Path, b: &Binding) -> PathBuf {
    login.join("sessions").join(".forgotten").join(b.key())
}

/// Make a private directory and its parents.
pub fn private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn where_and_forget_keep_case_distinct_bindings_separate() {
        let d = crate::testing::hub_process::OwnedDir::new("kit-binding").unwrap();
        let login = d.path();
        let binding = |repo| {
            Binding::from_value(&serde_json::json!({
                "seat": {"kind": "worker", "role": "impl", "repo": repo, "issue": 12},
                "number": 2,
            }))
            .unwrap()
        };
        let original = binding("Demo");
        let lower = binding("demo");
        let original_dir = binding_dir(login, &original);
        let original_mark = forgotten_mark(login, &original);
        let lower_dir = binding_dir(login, &lower);
        let lower_mark = forgotten_mark(login, &lower);
        assert_eq!(lower_dir, login.join("sessions/worker.impl.demo.12.2"));
        assert_eq!(
            lower_mark,
            login.join("sessions/.forgotten/worker.impl.demo.12.2")
        );
        for (original, lower) in [(&original_dir, &lower_dir), (&original_mark, &lower_mark)] {
            // Detect aliases on a case-sensitive test volume as well.
            let name = |path: &Path| path.file_name().unwrap().to_ascii_lowercase();
            assert_ne!(name(original), name(lower));
        }

        private_dir(&original_dir).unwrap();
        let original_session = original_dir.join("session");
        fs::write(&original_session, "original session").unwrap();
        private_dir(original_mark.parent().unwrap()).unwrap();
        fs::write(&original_mark, "original mark").unwrap();
        assert!(!lower_dir.exists());
        assert!(!lower_mark.exists());

        private_dir(&lower_dir).unwrap();
        fs::write(lower_dir.join("session"), "second session").unwrap();
        fs::write(&lower_mark, "second mark").unwrap();
        fs::remove_dir_all(&lower_dir).unwrap();
        assert_eq!(
            fs::read_to_string(&original_session).unwrap(),
            "original session"
        );
        assert_eq!(fs::read_to_string(&original_mark).unwrap(), "original mark");
        assert_eq!(fs::read_to_string(&lower_mark).unwrap(), "second mark");
    }

    /// v2's `profiles_sharing_a_directory_are_refused`, as placement has it: two accounts
    /// are two directories; a relative root, a shared mode or the native directory are
    /// refused.
    #[test]
    fn a_login_is_placed_by_its_account_and_checked() {
        let d = crate::testing::hub_process::OwnedDir::new("kit-login").unwrap();
        let logins = Logins {
            root: d.path().join("logins"),
            native: Some(d.path().join(".native")),
        };
        assert!(matches!(
            logins.checked("login-a"),
            Err(LoginError::Missing(_))
        ));
        let a = logins.create("login-a").unwrap();
        let b = logins.create("login-b").unwrap();
        assert_ne!(a, b);
        assert_eq!(
            logins.checked("login-a").unwrap(),
            a.canonicalize().unwrap()
        );
        std::fs::set_permissions(&a, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            logins.checked("login-a"),
            Err(LoginError::Unusable(
                "login directory must be a private directory owned by this user"
            ))
        );
        let relative = Logins {
            root: "logins".into(),
            native: None,
        };
        assert!(matches!(
            relative.checked("login-a"),
            Err(LoginError::Unusable(_))
        ));
        let inside = Logins {
            root: d.path().join(".native/logins"),
            native: Some(d.path().join(".native")),
        };
        // Review r26 5: with the native directory not there yet, still refused, and
        // before anything is made.
        assert_eq!(
            inside.placeable("login-c"),
            Err(LoginError::Unusable("login directories must be separate"))
        );
        assert!(!d.path().join(".native").exists());
        assert_eq!(
            canonical_or_missing(&d.path().join("x/y")).unwrap(),
            d.path().canonicalize().unwrap().join("x/y")
        );
        inside.create("login-c").unwrap();
        assert_eq!(
            inside.checked("login-c"),
            Err(LoginError::Unusable("login directories must be separate"))
        );
    }

    #[test]
    fn account_home_returns_an_absolute_path() {
        assert!(account_home().is_some_and(|home| home.is_absolute()));
    }
}
