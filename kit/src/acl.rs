//! Ask whether an open file has a macOS extended ACL, which can grant access that the mode
//! does not show. It decides nothing: what an ACL means is the caller's to say.

use std::ffi::{c_int, c_void};
use std::io;
use std::os::fd::{AsFd, AsRawFd as _, RawFd};

// Darwin <sys/acl.h>.
unsafe extern "C" {
    fn acl_get_fd_np(fd: c_int, kind: c_int) -> *mut c_void;
    fn acl_free(object: *mut c_void) -> c_int;
}
const ACL_TYPE_EXTENDED: c_int = 0x100;

/// Whether the open file or directory has an extended ACL. An error is a failed lookup, and
/// never says that there is none.
pub fn has_extended(file: impl AsFd) -> io::Result<bool> {
    probe(file.as_fd().as_raw_fd())
}

fn probe(fd: RawFd) -> io::Result<bool> {
    // SAFETY: the call takes two integers. A bad descriptor is an error.
    let acl = unsafe { acl_get_fd_np(fd, ACL_TYPE_EXTENDED) };
    if !acl.is_null() {
        // SAFETY: the call above gave this ACL, and it is freed once.
        unsafe { acl_free(acl) };
        return Ok(true);
    }
    match io::Error::last_os_error() {
        // The file is open, so this is the ACL that is not there.
        none if none.raw_os_error() == Some(libc::ENOENT) => Ok(false),
        error => Err(error),
    }
}

#[cfg(all(test, feature = "integration"))]
mod integration {
    use super::*;
    use crate::testing::hub_process::OwnedDir;
    use std::fs::File;
    use std::process::Command;

    #[test]
    fn an_acl_is_told_from_none_and_from_a_failed_lookup() {
        let dir = OwnedDir::new("kit-acl").unwrap();
        let open = File::open(dir.path()).unwrap();
        let chmod = |args: &[&str]| {
            let mut command = Command::new("/bin/chmod");
            let status = command.args(args).arg(dir.path()).status().unwrap();
            assert!(status.success(), "chmod {args:?}: {status}");
        };
        // A parent's ACL may be inherited.
        chmod(&["-N"]);
        assert!(!has_extended(&open).unwrap());
        // The same descriptor sees the change.
        chmod(&["+a", "everyone allow list"]);
        assert!(has_extended(&open).unwrap());
        chmod(&["-N"]);
        assert!(!has_extended(&open).unwrap());

        // No descriptor is negative, so no other test can have this one open.
        assert_eq!(probe(-1).unwrap_err().raw_os_error(), Some(libc::EBADF));
    }
}
