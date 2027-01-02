//! A directory the caller named. It stays open from the overlap check to the
//! grant, and is compared by identity: two spellings can name one directory.
use crate::seatbelt;
use rustix::fs::AtFlags;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

pub(super) struct Root {
    pub path: PathBuf,
    // Linux grants this descriptor; git resolution also opens relative to it.
    pub dir: File,
    // The directory first, then each one above it.
    ids: Vec<(u64, u64)>,
}

impl Root {
    // Never follow a link at the directory itself: a tree could point it at
    // anything the service user can read.
    pub fn open(dir: &Path) -> io::Result<Self> {
        let path = seatbelt::writable_root(&std::path::absolute(dir)?)?;
        let dir = super::agy::directory(&path)?;
        // Seatbelt matches the name the volume holds, not the caller's spelling.
        #[cfg(target_os = "macos")]
        let path = named(&dir)?;
        let ids = chain(&dir)?;
        Ok(Self { path, dir, ids })
    }

    /// Open `dir` without following any symlink at any component, and pin its identity.
    pub fn open_strict(dir: &Path) -> io::Result<Self> {
        let dir_file = super::agy::directory(dir)?;
        // Seatbelt matches the name the volume holds, not the caller's spelling.
        #[cfg(target_os = "macos")]
        let path = named(&dir_file)?;
        #[cfg(not(target_os = "macos"))]
        let path = normalize(dir);
        let ids = chain(&dir_file)?;
        Ok(Self {
            path,
            dir: dir_file,
            ids,
        })
    }

    /// The same open directory once more.
    #[cfg(target_os = "linux")]
    pub fn again(&self) -> io::Result<Self> {
        Ok(Self {
            path: self.path.clone(),
            dir: self.dir.try_clone()?,
            ids: self.ids.clone(),
        })
    }

    /// Whether `dir` is this directory or stands somewhere below it now.
    #[cfg(target_os = "linux")]
    pub fn holds(&self, dir: &File) -> io::Result<bool> {
        Ok(chain(dir)?.contains(&self.ids[0]))
    }

    /// Open `target` relative to this directory (or from `/` if absolute) without
    /// following any symlink at any component, and pin its identity and canonical path.
    pub fn open_no_symlinks(&self, target: &Path) -> io::Result<Self> {
        use rustix::fs::{Mode, OFlags};
        let flags = OFlags::DIRECTORY | OFlags::CLOEXEC;
        #[cfg(target_os = "linux")]
        let fd = rustix::fs::openat2(
            &self.dir,
            target,
            flags | OFlags::PATH,
            Mode::empty(),
            rustix::fs::ResolveFlags::NO_SYMLINKS,
        )?;
        #[cfg(target_os = "macos")]
        let fd = rustix::fs::openat(
            &self.dir,
            target,
            flags | OFlags::NOFOLLOW_ANY,
            Mode::empty(),
        )?;
        let dir: File = fd.into();
        #[cfg(target_os = "macos")]
        let path = named(&dir)?;
        #[cfg(not(target_os = "macos"))]
        let path = normalize(&self.path.join(target));
        let ids = chain(&dir)?;
        Ok(Self { path, dir, ids })
    }

    /// Whether this and `other` name the same directory inode.
    pub fn same(&self, other: &Self) -> bool {
        self.ids[0] == other.ids[0]
    }

    /// Whether this is `other` or stands somewhere below it.
    pub fn within(&self, other: &Self) -> bool {
        self.ids.contains(&other.ids[0])
    }
}

/// The path of an open directory, as the volume holds its name.
#[cfg(target_os = "macos")]
pub(super) fn named(dir: &File) -> io::Result<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let path = rustix::fs::getpath(dir)?.into_bytes();
    Ok(std::ffi::OsString::from_vec(path).into())
}

#[cfg(not(target_os = "macos"))]
fn normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

// The directory first, then each one above it.
fn chain(dir: &File) -> io::Result<Vec<(u64, u64)>> {
    let mut ids = vec![id(dir, Path::new("."))?];
    let mut up = PathBuf::from("..");
    loop {
        let above = id(dir, &up)?;
        // Only the root is its own parent.
        if ids.last() == Some(&above) {
            return Ok(ids);
        }
        ids.push(above);
        up.push("..");
    }
}

#[allow(clippy::unnecessary_cast)] // The field types differ between systems.
fn id(dir: &File, path: &Path) -> io::Result<(u64, u64)> {
    let stat = rustix::fs::statat(dir, path, AtFlags::empty())?;
    Ok((stat.st_dev as u64, stat.st_ino as u64))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::{LaunchOptions, Profile};
    use std::fs;

    // A rename gives one directory two names, as a case-insensitive volume does.
    #[test]
    fn one_directory_under_two_names_overlaps_itself() {
        let tmp = tempfile::tempdir().unwrap();
        let tmp = tmp.path();
        let [old, new, scratch] = ["old", "new", "scratch"].map(|name| tmp.join(name));
        fs::create_dir(&scratch).unwrap();
        fs::create_dir_all(old.join("a/b")).unwrap();
        let program = Path::new("/bin/sh");
        for (read, write, build, fetch) in [
            ("a", "a", false, false),
            ("a/b", "a", false, false),
            ("a", "a/b", true, false),
        ] {
            for (profile, allowed) in [(Profile::Build, build), (Profile::Fetch, fetch)] {
                let read = Root::open(&old.join(read)).unwrap();
                fs::rename(&old, &new).unwrap();
                let mut opts =
                    LaunchOptions::new(profile, &[new.join(write)], program, &[]).unwrap();
                fs::rename(&new, &old).unwrap();
                opts.readable = vec![read];
                let checked = opts.check_readable(&Root::open(&scratch).unwrap());
                assert_eq!(checked.is_ok(), allowed, "{write}");
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_case_alias_is_the_directory_the_volume_names() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().canonicalize().unwrap().join("src");
        let alias = src.with_file_name("Src");
        fs::create_dir(&src).unwrap();
        if !alias.exists() {
            return; // A case-sensitive volume has no such alias.
        }
        let [src, alias] = [src, alias].map(|path| Root::open(&path).unwrap());
        assert!(src.within(&alias) && alias.within(&src));
        assert_eq!(alias.path, src.path);
    }
}
