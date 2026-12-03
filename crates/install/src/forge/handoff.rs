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
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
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
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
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
}
