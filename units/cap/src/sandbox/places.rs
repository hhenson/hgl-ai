//! The programs of units that stand in protected places (hgl-ai#7333). `unit_places` in
//! `[cap]` of the host file names the directory of the places, `PLACES/UNIT`. Of each, a
//! run may read and execute `bin` and nothing beside it.
use rustix::fs::{CWD, Dir, Mode, OFlags, ResolveFlags};
use std::fs::File;
use std::io;
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// The `bin` directories below `places`, open. One that is not there, is a link or could be
/// written by another account is left out, as is a place that install is still making
/// (`.new-UNIT`). An error is that `places` itself cannot be used.
pub(super) fn programs(places: &Path) -> io::Result<Vec<File>> {
    // No link anywhere in the path: NOFOLLOW alone passes a linked parent and `LINK/`.
    let dir = File::from(rustix::fs::openat2(
        CWD,
        places,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )?);
    if !trusted(&dir)? {
        return Err(io::Error::other(
            "the unit places can be written by another account",
        ));
    }
    let mut found = Vec::new();
    for entry in Dir::read_from(&dir)? {
        let entry = entry?;
        let name = Path::new(std::ffi::OsStr::from_bytes(entry.file_name().to_bytes()));
        if name.as_os_str().as_bytes().starts_with(b".") {
            continue;
        }
        if let Ok(place) = child(&dir, name)
            && let Ok(bin) = child(&place, Path::new("bin"))
        {
            found.push(bin);
        }
    }
    Ok(found)
}

// Relative to the open parent, so a directory changed meanwhile redirects no grant.
fn child(parent: impl AsFd, name: &Path) -> io::Result<File> {
    let dir = File::from(rustix::fs::openat(
        parent,
        name,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    if trusted(&dir)? {
        Ok(dir)
    } else {
        Err(io::ErrorKind::PermissionDenied.into())
    }
}

// Root or this account owns it, and nobody else can write to it.
fn trusted(dir: &File) -> io::Result<bool> {
    let m = dir.metadata()?;
    let own = rustix::process::geteuid().as_raw();
    Ok((m.uid() == 0 || m.uid() == own) && m.mode() & 0o022 == 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::PathBuf;

    fn make(dir: &Path, mode: u32) {
        fs::create_dir_all(dir).unwrap();
        fs::set_permissions(dir, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn ids(places: &Path) -> Vec<(u64, u64)> {
        let id = |m: fs::Metadata| (m.dev(), m.ino());
        let mut ids: Vec<_> = programs(places)
            .unwrap()
            .iter()
            .map(|dir| id(dir.metadata().unwrap()))
            .collect();
        ids.sort();
        ids
    }

    #[test]
    fn only_the_bin_of_each_finished_place_is_found() {
        let tmp = tempfile::tempdir().unwrap();
        let places = tmp.path().canonicalize().unwrap().join("units");
        make(&places, 0o755);
        for unit in ["tree", "roles", ".new-cap", "open-bin", "open-place"] {
            make(&places.join(unit), 0o755);
            for (dir, mode) in [("bin", 0o755), ("stage", 0o700), ("private", 0o700)] {
                make(&places.join(unit).join(dir), mode);
            }
        }
        make(&places.join("open-bin/bin"), 0o775);
        make(&places.join("open-place"), 0o757);
        make(&places.join("no-bin/stage"), 0o700);
        make(&places.join("linked-bin"), 0o755);
        symlink("../tree/stage", places.join("linked-bin/bin")).unwrap();
        symlink("tree", places.join("linked-place")).unwrap();
        fs::write(places.join("file"), []).unwrap();
        let mut want: Vec<_> = ["tree/bin", "roles/bin"]
            .map(|bin| places.join(bin).metadata().unwrap())
            .map(|m| (m.dev(), m.ino()))
            .into();
        want.sort();
        assert_eq!(ids(&places), want);
    }

    #[test]
    fn places_that_are_a_link_open_to_others_or_absent_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let at = |name: &str| -> PathBuf { root.join(name) };
        make(&at("units/tree/bin"), 0o755);
        make(&at("units/tree"), 0o755);
        make(&at("units"), 0o777);
        assert!(programs(&at("units")).is_err());
        make(&at("units"), 0o755);
        assert_eq!(programs(&at("units")).unwrap().len(), 1);
        assert_eq!(programs(&at("units/")).unwrap().len(), 1);
        symlink("units", at("link")).unwrap();
        symlink(&root, at("parent")).unwrap();
        for refused in ["link", "link/", "parent/units", "parent/units/", "absent"] {
            assert!(programs(&at(refused)).is_err(), "{refused}");
        }
    }
}
