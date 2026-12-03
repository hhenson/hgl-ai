//! Handing a file to the service user without following a link. The install runs as root and
//! the token's directory is the service user's: a pathname-based `chown` or `chmod` follows
//! whatever the service user put at that name. Here the file is opened beneath its directory
//! with no link followed (on Linux the kernel enforces it for every component), checked to be
//! one regular file with one name, and the mode and owner are applied to the open descriptor.

use std::io;
use std::path::Path;

#[cfg(not(target_os = "linux"))]
use rustix::fs::openat;
use rustix::fs::{FileType, Gid, Mode, OFlags, Uid, fchmod, fchown, fstat, open};

/// `root/rel` becomes `mode`, owned by `uid:gid`; an error unless it is one regular file that no
/// link was followed to reach.
pub fn hand_over_in(root: &Path, rel: &Path, mode: u32, uid: u32, gid: u32) -> io::Result<()> {
    let dir = open(
        root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )
    .map_err(io::Error::from)?;
    #[cfg(target_os = "linux")]
    let fd = rustix::fs::openat2(
        &dir,
        rel,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
        rustix::fs::ResolveFlags::BENEATH
            | rustix::fs::ResolveFlags::NO_SYMLINKS
            | rustix::fs::ResolveFlags::NO_MAGICLINKS,
    )
    .map_err(io::Error::from)?;
    #[cfg(not(target_os = "linux"))]
    let fd = openat(
        &dir,
        rel,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(io::Error::from)?;
    let st = fstat(&fd).map_err(io::Error::from)?;
    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", root.join(rel).display()),
        ));
    }
    if st.st_nlink != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} has another name", root.join(rel).display()),
        ));
    }
    fchmod(&fd, Mode::from_bits_truncate(mode as rustix::fs::RawMode)).map_err(io::Error::from)?;
    fchown(&fd, Some(Uid::from_raw(uid)), Some(Gid::from_raw(gid))).map_err(io::Error::from)?;
    Ok(())
}

/// `root/rel` is made (it must not exist), filled and given its mode and owner on one open
/// descriptor, reached through no link: nothing the owner of `root` can do to a name between the
/// calls changes where the bytes or the ownership go.
pub fn create_in(
    root: &Path,
    rel: &Path,
    contents: &[u8],
    mode: u32,
    uid: u32,
    gid: u32,
) -> io::Result<()> {
    use std::io::Write as _;
    let dir = open(
        root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )
    .map_err(io::Error::from)?;
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    // Created owner-only whatever the umask says; the mode asked for is set on the descriptor.
    #[cfg(target_os = "linux")]
    let fd = rustix::fs::openat2(
        &dir,
        rel,
        flags,
        Mode::from_bits_truncate(0o600),
        rustix::fs::ResolveFlags::BENEATH
            | rustix::fs::ResolveFlags::NO_SYMLINKS
            | rustix::fs::ResolveFlags::NO_MAGICLINKS,
    )
    .map_err(io::Error::from)?;
    #[cfg(not(target_os = "linux"))]
    let fd = openat(&dir, rel, flags, Mode::from_bits_truncate(0o600)).map_err(io::Error::from)?;
    let mut file = std::fs::File::from(fd);
    file.write_all(contents)?;
    fchmod(&file, Mode::from_bits_truncate(mode as rustix::fs::RawMode))
        .map_err(io::Error::from)?;
    fchown(&file, Some(Uid::from_raw(uid)), Some(Gid::from_raw(gid))).map_err(io::Error::from)?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

    use super::*;

    fn me() -> (u32, u32) {
        let md = std::fs::metadata(".").unwrap();
        (md.uid(), md.gid())
    }

    #[test]
    fn a_regular_file_gets_its_mode_and_owner_on_the_descriptor() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("t"), "x").unwrap();
        std::fs::set_permissions(dir.path().join("t"), std::fs::Permissions::from_mode(0o644))
            .unwrap();
        let (u, g) = me();
        hand_over_in(dir.path(), Path::new("t"), 0o600, u, g).unwrap();
        let md = std::fs::metadata(dir.path().join("t")).unwrap();
        assert_eq!(md.permissions().mode() & 0o777, 0o600);
        assert_eq!((md.uid(), md.gid()), (u, g));
    }

    #[test]
    fn a_link_at_the_name_is_not_followed_and_its_target_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let other = dir.path().join("other");
        std::fs::write(&other, "x").unwrap();
        std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::os::unix::fs::symlink(&other, dir.path().join("t")).unwrap();
        let (u, g) = me();
        assert!(hand_over_in(dir.path(), Path::new("t"), 0o600, u, g).is_err());
        let mode = std::fs::metadata(&other).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644, "the file the link pointed at is untouched");
    }

    #[test]
    fn a_link_in_a_directory_component_is_not_followed_either() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("t"), "x").unwrap();
        std::os::unix::fs::symlink(&real, dir.path().join("tokens")).unwrap();
        let (u, g) = me();
        let r = hand_over_in(dir.path(), Path::new("tokens/t"), 0o600, u, g);
        // Linux refuses it; elsewhere only the last component is guarded.
        if cfg!(target_os = "linux") {
            assert!(r.is_err());
        }
    }

    #[test]
    fn anything_but_one_regular_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("d")).unwrap();
        let (u, g) = me();
        assert!(hand_over_in(dir.path(), Path::new("d"), 0o600, u, g).is_err());
        assert!(hand_over_in(dir.path(), Path::new("absent"), 0o600, u, g).is_err());
        std::fs::write(dir.path().join("a"), "x").unwrap();
        std::fs::hard_link(dir.path().join("a"), dir.path().join("b")).unwrap();
        assert!(hand_over_in(dir.path(), Path::new("a"), 0o600, u, g).is_err());
    }

    #[test]
    fn a_new_file_is_made_on_one_descriptor_and_never_over_a_name_that_exists() {
        let dir = tempfile::tempdir().unwrap();
        let (u, g) = me();
        create_in(dir.path(), Path::new("t"), b"secret\n", 0o600, u, g).unwrap();
        let md = std::fs::metadata(dir.path().join("t")).unwrap();
        assert_eq!(md.permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read(dir.path().join("t")).unwrap(), b"secret\n");
        // A name that exists is refused, a link planted at the name is not followed, and what it
        // pointed at is left alone.
        assert!(create_in(dir.path(), Path::new("t"), b"x", 0o600, u, g).is_err());
        let victim = dir.path().join("victim");
        std::fs::write(&victim, "keep").unwrap();
        std::os::unix::fs::symlink(&victim, dir.path().join("planted")).unwrap();
        assert!(create_in(dir.path(), Path::new("planted"), b"x", 0o600, u, g).is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep");
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::os::unix::fs::symlink(&victim, dir.path().join("sub/other")).unwrap();
        assert!(create_in(dir.path(), Path::new("sub/other"), b"x", 0o600, u, g).is_err());
    }

    #[test]
    fn a_fifo_at_the_name_is_refused_and_does_not_hang_the_install() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("p");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let (u, g) = me();
        let root = dir.path().to_path_buf();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(hand_over_in(&root, Path::new("p"), 0o600, u, g));
        });
        let r = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("hand_over_in blocked on a FIFO");
        assert!(r.is_err());
    }
}
