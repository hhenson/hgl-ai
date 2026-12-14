use std::ffi::{CStr, CString};
use std::fs::{File, Permissions};
use std::io;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::PermissionsExt;

use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, Stat, fstat, openat, statat};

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

// The ordinary remover cannot enter a mode-000 directory on Darwin.
// Require a directory (trailing slash) and reject symlinks in *every*
// component in the same lookup. AT_SYMLINK_NOFOLLOW alone follows a link
// before a slash. A substituted file, including a hard link, fails ENOTDIR.
fn grant_directory(parent: &impl AsFd, name: &CStr) -> io::Result<()> {
    const AT_SYMLINK_NOFOLLOW_ANY: libc::c_int = 0x0800;
    let mut bytes = name.to_bytes().to_vec();
    bytes.push(b'/');
    let directory = CString::new(bytes)?;
    // SAFETY: parent and the nul-terminated relative path live through the call.
    if unsafe {
        libc::fchmodat(
            parent.as_fd().as_raw_fd(),
            directory.as_ptr(),
            0o700,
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

fn open_directory(parent: &impl AsFd, name: &CStr) -> io::Result<File> {
    let open = || openat(parent, name, READ | OFlags::DIRECTORY, Mode::empty());
    Ok(File::from(match open() {
        Err(rustix::io::Errno::ACCESS) => {
            grant_directory(parent, name)?;
            open()?
        }
        result => result?,
    }))
}

fn repair(parent: &impl AsFd, name: &CStr, depth: usize) -> io::Result<()> {
    if depth > 64 {
        return Err(io::Error::other("excessive cache depth"));
    }
    let dir = open_directory(parent, name)?;
    if dir.metadata()?.permissions().mode() & 0o700 != 0o700 {
        dir.set_permissions(Permissions::from_mode(0o700))?;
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

const REMOVAL_FLAGS: u32 = libc::UF_IMMUTABLE | libc::UF_APPEND;

fn allow_removal(file: &impl AsFd, stat: &Stat) -> io::Result<()> {
    if stat.st_flags & REMOVAL_FLAGS != 0 {
        // SAFETY: stat describes the open descriptor held through this call.
        let flags = stat.st_flags & !REMOVAL_FLAGS;
        if unsafe { libc::fchflags(file.as_fd().as_raw_fd(), flags) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

// A mode-000 immutable entry permits neither read-open nor chmod. Use
// Darwin's descriptor-relative flag setter only for this fallback. The
// lookup itself must reject multiple links and never follow symlinks,
// even if the name changed after statat.
fn allow_unreadable_removal(parent: &impl AsFd, name: &CStr, stat: &Stat) -> io::Result<()> {
    const FSOPT_UNIQUE: u32 = 0x00002000; // <sys/attr.h>
    let mut attrs = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: libc::ATTR_CMN_FLAGS,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    let mut flags = stat.st_flags & !REMOVAL_FLAGS;
    // SAFETY: parent and name remain live. ATTR_CMN_FLAGS takes one u32.
    let result = unsafe {
        libc::setattrlistat(
            parent.as_fd().as_raw_fd(),
            name.as_ptr(),
            (&raw mut attrs).cast(),
            (&raw mut flags).cast(),
            size_of_val(&flags),
            libc::FSOPT_NOFOLLOW | libc::FSOPT_NOFOLLOW_ANY | FSOPT_UNIQUE,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn open_slot_directory(parent: &impl AsFd, name: &CStr) -> io::Result<File> {
    match open_directory(parent, name) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            let stat = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
            if FileType::from_raw_mode(stat.st_mode) != FileType::Directory
                || stat.st_flags & REMOVAL_FLAGS == 0
            {
                return Err(e);
            }
            allow_unreadable_removal(parent, name, &stat)?;
            open_directory(parent, name)
        }
        result => result,
    }
}

// A blocked store cannot take another quarantine. Prepare just the
// incoming cache for the slot remover. Descend by descriptor and reopen
// from the pinned root when backtracking. This needs no recursion, deep
// path syscall or descriptor per level.
pub(super) fn prepare_slot_cleanup(build: &impl AsFd) -> io::Result<()> {
    let root = open_slot_directory(build, c"ccache")?;
    let mut dir = root.try_clone()?;
    let mut path = Vec::<CString>::new();
    let mut pending = Vec::new();
    loop {
        let stat = fstat(&dir)?;
        allow_removal(&dir, &stat)?;
        if stat.st_mode & 0o700 != 0o700 {
            dir.set_permissions(Permissions::from_mode(0o700))?;
        }
        for child in Dir::read_from(&dir)? {
            let child = child?;
            let name = child.file_name();
            if name == c"." || name == c".." {
                continue;
            }
            let entry = statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
            match FileType::from_raw_mode(entry.st_mode) {
                FileType::Directory => pending.push((path.len(), name.to_owned())),
                FileType::RegularFile if entry.st_flags & REMOVAL_FLAGS != 0 => {
                    let file = match openat(&dir, name, READ, Mode::empty()) {
                        Err(rustix::io::Errno::ACCESS) if entry.st_nlink == 1 => {
                            allow_unreadable_removal(&dir, name, &entry)?;
                            continue;
                        }
                        result => result?,
                    };
                    let now = fstat(&file)?;
                    if now.st_nlink != 1
                        || now.st_dev != entry.st_dev
                        || now.st_ino != entry.st_ino
                        || FileType::from_raw_mode(now.st_mode) != FileType::RegularFile
                    {
                        return Err(io::Error::other("linked or replaced C++ cache file"));
                    }
                    allow_removal(&file, &now)?;
                }
                _ => {}
            }
        }
        let Some((depth, name)) = pending.pop() else {
            return Ok(());
        };
        if depth < path.len() {
            path.truncate(depth);
            dir = root.try_clone()?;
            for component in &path {
                dir = open_slot_directory(&dir, component)?;
            }
        }
        dir = open_slot_directory(&dir, &name)?;
        path.push(name);
    }
}

#[test]
fn unreadable_flag_repair_leaves_substituted_link_targets_unchanged() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let parent = File::open(root).unwrap();
    let outside = root.join("outside");
    let target = File::create(&outside).unwrap();
    let original = fstat(&target).unwrap().st_flags;
    // Model a replaced entry. A mistaken write would toggle the hidden flag.
    let mut stale = fstat(&target).unwrap();
    stale.st_flags = (original ^ libc::UF_HIDDEN) | libc::UF_IMMUTABLE;
    std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
    let _ = allow_unreadable_removal(&parent, c"link", &stale);
    assert_eq!(fstat(&target).unwrap().st_flags, original);
    std::fs::hard_link(&outside, root.join("hard")).unwrap();
    assert!(allow_unreadable_removal(&parent, c"hard", &stale).is_err());
    assert_eq!(fstat(&target).unwrap().st_flags, original);
}

#[test]
fn cleanup_grant_refuses_link_and_file_substitutions() {
    use std::fs;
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
    assert!(grant_directory(&parent, c"link").is_err());
    assert!(grant_directory(&parent, c"hard").is_err());
    for path in [&dir, &file] {
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o500
        );
    }
}
