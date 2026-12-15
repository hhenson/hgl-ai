use std::ffi::{CStr, CString};
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd};

use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, RawMode, fchmod, fstat, openat, statat};

const READ: OFlags = OFlags::NOFOLLOW
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK);

// Clone the already-checked descriptor into a new supervisor-owned tree.
// APFS shares blocks, never the inode. If cloning is unavailable the build
// contributes no candidate; never fall back to publishing the live input.
pub(super) fn snapshot(source: &File, target: &File, name: &CStr) -> io::Result<File> {
    // SAFETY: both handles and the nul-terminated entry name live through the call.
    if unsafe { libc::fclonefileat(source.as_raw_fd(), target.as_raw_fd(), name.as_ptr(), 0) } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(File::from(openat(target, name, READ, Mode::empty())?))
}

fn owner_rwx(mode: RawMode) -> Mode {
    Mode::from_raw_mode(mode & 0o7777) | Mode::RWXU
}

// The ordinary remover cannot enter a mode-000 directory on Darwin.
// Require a directory (trailing slash) and reject symlinks in *every*
// component in the same lookup. AT_SYMLINK_NOFOLLOW alone follows a link
// before a slash. A substituted file, including a hard link, fails ENOTDIR.
fn grant_directory(parent: &impl AsFd, name: &CStr, mode: RawMode) -> io::Result<()> {
    const AT_SYMLINK_NOFOLLOW_ANY: libc::c_int = 0x0800;
    let mut bytes = name.to_bytes().to_vec();
    bytes.push(b'/');
    let directory = CString::new(bytes)?;
    // SAFETY: parent and the nul-terminated relative path live through the call.
    if unsafe {
        libc::fchmodat(
            parent.as_fd().as_raw_fd(),
            directory.as_ptr(),
            owner_rwx(mode).bits(),
            AT_SYMLINK_NOFOLLOW_ANY,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) fn prepare_cleanup(parent: &impl AsFd, name: &CStr) -> io::Result<()> {
    repair(parent, name, 0)
}

fn repair(parent: &impl AsFd, name: &CStr, depth: usize) -> io::Result<()> {
    if depth > 64 {
        return Err(io::Error::other("excessive cache depth"));
    }
    let open = || openat(parent, name, READ | OFlags::DIRECTORY, Mode::empty());
    let dir = File::from(match open() {
        Err(rustix::io::Errno::ACCESS) => {
            // Only unindexed store entries are repaired, under the store lock.
            let mode = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?.st_mode;
            if FileType::from_raw_mode(mode) != FileType::Directory {
                return Err(io::ErrorKind::NotADirectory.into());
            }
            grant_directory(parent, name, mode)?;
            open()?
        }
        result => result?,
    });
    let mode = fstat(&dir)?.st_mode;
    if mode & 0o700 != 0o700 {
        fchmod(&dir, owner_rwx(mode))?;
    }
    for child in Dir::read_from(&dir)? {
        let child = child?;
        let name = child.file_name();
        if name != c"."
            && name != c".."
            && FileType::from_raw_mode(statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW)?.st_mode)
                == FileType::Directory
        {
            repair(&dir, name, depth + 1)?;
        }
    }
    Ok(())
}

#[test]
fn cleanup_grant_refuses_link_and_file_substitutions() {
    use std::fs::{self, Permissions};
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let parent = File::open(root).unwrap();
    let dir = root.join("dir");
    let file = root.join("file");
    fs::create_dir(&dir).unwrap();
    fs::write(&file, "outside").unwrap();
    std::os::unix::fs::symlink(&dir, root.join("link")).unwrap();
    fs::hard_link(&file, root.join("hard")).unwrap();
    for path in [&dir, &file] {
        fs::set_permissions(path, Permissions::from_mode(0o500)).unwrap();
    }
    let mode = statat(&parent, c"dir", AtFlags::SYMLINK_NOFOLLOW)
        .unwrap()
        .st_mode;
    assert!(grant_directory(&parent, c"link", mode).is_err());
    assert!(grant_directory(&parent, c"hard", mode).is_err());
    for path in [&dir, &file] {
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o500
        );
    }
}
