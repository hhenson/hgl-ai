//! Bridge startup in the launchd job's security session.
use std::fs::{File, OpenOptions};
use std::io::Read as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;
use std::time::Duration;

use hgl_ai_config::Config;
use hgl_ai_proto::Runtime;
use zeroize::Zeroizing;

use crate::{Cmd, Os, Result, System, other};

const PASSWORD: &str = ".config/hgl-ai/login-keychain.password";
pub(crate) const REPORT: &str = ".config/hgl-ai/bridge-keychain.status";

pub fn prepare(sys: &dyn System, cfg: &Config) -> Result<()> {
    if sys.env().os != Os::MacOs {
        return Err(other("launchd keychain setup requires macOS"));
    }
    let home = &sys.env().home;
    let login = home.join("Library/Keychains/login.keychain-db");
    if let Some(pass) = password(&home.join(PASSWORD))? {
        unlock(&login, &pass)?;
    }
    let mut runtimes = Runtime::ALL
        .iter()
        .copied()
        .filter(|rt| cfg.seat_uses_runtime(*rt))
        .peekable();
    if runtimes.peek().is_none() {
        return Ok(());
    }
    // The owner's sudo shell and a daemon with the same UID can have entirely
    // different keychain search lists. Observe the session before serving seats.
    let visible = sys
        .query(
            &Cmd::new("/usr/bin/security")
                .arg("list-keychains")
                .timeout(Duration::from_secs(5)),
        )
        .ok()
        .filter(|o| o.ok())
        .is_some_and(|o| {
            o.stdout
                .lines()
                .any(|s| s.trim().trim_matches('"') == login.as_os_str())
        });
    let mut report = format!("{}\n", std::process::id());
    for rt in runtimes {
        let status = match sys
            .which(rt.as_str())
            .and_then(|bin| crate::doctor::signed_in(sys, rt, &bin))
        {
            Some(true) => "signed-in",
            Some(false) if !visible => "hidden",
            Some(false) => "signed-out",
            None => "unknown",
        };
        use std::fmt::Write as _;
        writeln!(report, "{rt} {status}").unwrap();
    }
    sys.write(&home.join(REPORT), report.as_bytes(), 0o600)
        .map_err(|_| other("cannot record the bridge keychain check"))?;
    Ok(())
}

fn password(path: &Path) -> Result<Option<Zeroizing<String>>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        result => result.map_err(|_| other("cannot open private login keychain password file"))?,
    };
    let meta = file
        .metadata()
        .map_err(|_| other("cannot inspect login keychain password file"))?;
    if !meta.is_file()
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & 0o077 != 0
        || meta.nlink() != 1
        || !private_acl(&file)
    {
        return Err(other(
            "login keychain password must be a private, client-owned regular file without ACLs",
        ));
    }
    let mut secret = Zeroizing::new(String::new());
    file.take(4097)
        .read_to_string(&mut secret)
        .map_err(|_| other("invalid login keychain password file"))?;
    if secret.ends_with('\n') {
        secret.pop();
    }
    if secret.is_empty() || secret.len() > 4095 || secret.contains(['\0', '\n', '\r']) {
        return Err(other("invalid login keychain password file"));
    }
    Ok(Some(secret))
}

#[cfg(target_os = "macos")]
fn private_acl(file: &File) -> bool {
    use std::os::fd::AsRawFd as _;
    unsafe extern "C" {
        fn acl_get_fd(fd: libc::c_int) -> *mut libc::c_void;
        fn acl_free(acl: *mut libc::c_void) -> libc::c_int;
    }
    // Darwin's acl_get_fd reports ENOENT for a descriptor without an ACL.
    // Inspect the opened inode before reading any bytes.
    let acl = unsafe { acl_get_fd(file.as_raw_fd()) };
    if acl.is_null() {
        return std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOENT);
    }
    unsafe { acl_free(acl) };
    false
}

#[cfg(target_os = "macos")]
fn unlock(login: &Path, pass: &str) -> Result<()> {
    use security_framework::os::macos::keychain::SecKeychain;
    let err = |_| other("cannot unlock the bridge user's login keychain");
    let _silent = SecKeychain::disable_user_interaction().map_err(err)?;
    SecKeychain::open(login)
        .and_then(|mut k| k.unlock(Some(pass)))
        .map_err(err)
}

#[cfg(not(target_os = "macos"))]
fn private_acl(_: &File) -> bool {
    true
}

#[cfg(not(target_os = "macos"))]
fn unlock(_: &Path, _: &str) -> Result<()> {
    Err(other("unlock requires macOS"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    #[test]
    fn unlock_reads_only_a_private_single_link_password() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credential");
        assert!(password(&path).unwrap().is_none());
        fs::write(&path, "private test value\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(password(&path).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            password(&path).unwrap().unwrap().as_str(),
            "private test value"
        );
        let alias = dir.path().join("alias");
        symlink(&path, &alias).unwrap();
        assert!(password(&alias).is_err());
        fs::remove_file(&alias).unwrap();
        fs::hard_link(&path, &alias).unwrap();
        assert!(password(&path).is_err());
        fs::remove_file(&alias).unwrap();
        fs::write(&path, "private test value\nsecond line").unwrap();
        assert!(
            !password(&path)
                .unwrap_err()
                .to_string()
                .contains("private test value")
        );
        fs::write(&path, vec![b'x'; 4097]).unwrap();
        assert!(password(&path).is_err());
    }
}
