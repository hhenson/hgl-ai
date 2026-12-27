//! Substitutions for the forgotten mark in adaptor tests.

use std::ffi::CString;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

use crate::adaptor::binding::Binding;
use crate::adaptor::login::{forgotten_mark, private_dir};

/// The substitution present when the fixture calls the adaptor's checks.
pub enum Substitution {
    Symlink,
    Fifo,
}

/// Call `check` with symlinks at all the given bindings' marks, then with FIFOs
/// at those marks. Use distinct bindings in a test login with no existing marks.
/// All links point at the absolute `target` path, which the caller can inspect or populate.
/// The fixture removes the substitutions after each callback returns.
///
/// # Panics
///
/// Panics if `target` is relative or if setting up or removing a substitution fails.
pub fn with_substituted_marks(
    login: &Path,
    bindings: &[&Binding],
    target: &Path,
    mut check: impl FnMut(Substitution),
) {
    assert!(target.is_absolute(), "symlink target must be absolute");
    let marks: Vec<_> = bindings.iter().map(|b| forgotten_mark(login, b)).collect();
    for mark in &marks {
        private_dir(mark.parent().unwrap()).unwrap();
        symlink(target, mark).unwrap();
    }
    check(Substitution::Symlink);
    for mark in &marks {
        fs::remove_file(mark).unwrap();
        let path = CString::new(mark.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: The NUL-terminated path remains live for the call.
        let result = unsafe { libc::mkfifo(path.as_ptr(), 0o600) };
        assert_eq!(
            result,
            0,
            "mkfifo {mark:?}: {}",
            std::io::Error::last_os_error()
        );
    }
    check(Substitution::Fifo);
    for mark in &marks {
        fs::remove_file(mark).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::FileTypeExt as _;

    use super::*;
    use crate::adaptor::binding::Serves;
    use crate::testing::hub_process::OwnedDir;

    #[test]
    #[should_panic(expected = "symlink target must be absolute")]
    fn rejects_a_relative_symlink_target() {
        let dir = OwnedDir::new("kit-forgotten-mark").unwrap();
        with_substituted_marks(dir.path(), &[], Path::new("other"), |_| {});
    }

    #[test]
    fn substitutes_all_marks_and_removes_them() {
        let dir = OwnedDir::new("kit-forgotten-mark").unwrap();
        let login = dir.path();
        let binding = |number| Binding {
            serves: Serves::Control {
                name: "triage".into(),
            },
            number,
        };
        let bindings = [binding(1), binding(2)];
        let marks = bindings.each_ref().map(|b| forgotten_mark(login, b));
        let target = std::path::absolute(login.join("other")).unwrap();
        let mut seen = Vec::new();

        with_substituted_marks(login, &bindings.each_ref(), &target, |case| match case {
            Substitution::Symlink => {
                assert!(!target.exists());
                for mark in &marks {
                    assert_eq!(fs::read_link(mark).unwrap(), target);
                }
                fs::write(&target, b"target contents").unwrap();
                for mark in &marks {
                    assert_eq!(fs::read(mark).unwrap().as_slice(), b"target contents");
                }
                seen.push("symlink");
            }
            Substitution::Fifo => {
                for mark in &marks {
                    assert!(fs::symlink_metadata(mark).unwrap().file_type().is_fifo());
                }
                seen.push("FIFO");
            }
        });

        assert_eq!(seen, ["symlink", "FIFO"]);
        for mark in &marks {
            assert_eq!(
                fs::symlink_metadata(mark).unwrap_err().kind(),
                std::io::ErrorKind::NotFound
            );
        }
    }
}
