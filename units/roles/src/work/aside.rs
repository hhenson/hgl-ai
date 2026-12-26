//! The files that an undo of a merge takes from the checkout (hgl-ai#4879), until it is
//! known that each is still what was checked. They are held in `undo` beside the checkout,
//! on its file system, so that a move is a rename.
//!
//! Anybody can change the checkout meanwhile. Each step opens the directories of a path one
//! by one from the checkout's own and follows no symbolic link, so that none leaves it.
use super::{MAX_LABEL, Prints, os_path, path_key};
use crate::{Result, TreeError, redact::single_line};
use rustix::{
    fd::{AsFd, OwnedFd},
    fs::{
        AtFlags, FileType, Mode, OFlags, RawMode, RenameFlags, linkat, mkdirat, open, openat,
        readlinkat, renameat, renameat_with, statat, unlinkat,
    },
    io::Errno,
};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    ffi::OsStr,
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
};

/// The print of a directory.
const DIRECTORY: &str = "directory";
pub(super) const HELD: &str = "undo";

pub(super) struct Aside<'a> {
    pub(super) src: &'a Path,
    /// What the files held when they were checked.
    pub(super) prints: Prints,
    root: OwnedFd,
    tree: OwnedFd,
    at: PathBuf,
    held: Option<OwnedFd>,
}

fn dir_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

/// Nothing is there, or no directory leads there.
fn absent(e: Errno) -> bool {
    [Errno::NOENT, Errno::NOTDIR, Errno::LOOP].contains(&e)
}

fn sub_dir(at: impl AsFd, name: impl rustix::path::Arg) -> rustix::io::Result<OwnedFd> {
    openat(at, name, dir_flags(), Mode::empty())
}

/// Stream-hash regular file bytes with their exact executable mask (`st_mode & 0o111`).
pub(super) fn stream_print_reader(
    reader: &mut (impl Read + ?Sized),
    mode: RawMode,
) -> std::io::Result<String> {
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buf[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    let exec_mask = mode & 0o111;
    let hash = hasher.finalize();
    if exec_mask == 0 {
        Ok(format!("file {hash:x}"))
    } else {
        Ok(format!("program:{exec_mask:03o} {hash:x}"))
    }
}

/// What `name` in the directory `at` holds, byte for byte, with its kind; `None` where
/// nothing is.
fn print_of(at: impl AsFd, name: &OsStr) -> std::io::Result<Option<String>> {
    let stat = match statat(&at, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(e) if absent(e) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    Ok(Some(match FileType::from_raw_mode(stat.st_mode) {
        FileType::Directory => DIRECTORY.into(),
        FileType::Symlink => {
            let to = readlinkat(&at, name, Vec::<u8>::new())?;
            format!("link {:x}", Sha256::digest(to.as_bytes()))
        }
        FileType::RegularFile => {
            let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
            let mut file = std::fs::File::from(openat(&at, name, flags, Mode::empty())?);
            stream_print_reader(&mut file, stat.st_mode)?
        }
        _ => "other".into(),
    }))
}

impl<'a> Aside<'a> {
    /// That of the tree at `dir`; `begun` is what an undo that did not end had journaled.
    pub(super) fn new(src: &'a Path, dir: &Path, begun: Option<Prints>) -> Result<Aside<'a>> {
        let opened = |path: &Path| {
            open(path, dir_flags(), Mode::empty()).map_err(|e| TreeError::io(path, e.into()))
        };
        let (root, tree, at) = (opened(src)?, opened(dir)?, dir.join(HELD));
        let held = if begun.is_some() {
            match sub_dir(&tree, HELD) {
                Ok(held) => Some(held),
                Err(Errno::NOENT) => None,
                Err(e) => return Err(TreeError::io(&at, e.into())),
            }
        } else {
            match unlinkat(&tree, HELD, AtFlags::REMOVEDIR) {
                Ok(()) | Err(Errno::NOENT) => None,
                Err(_) => {
                    return Err(TreeError::Invalid(format!(
                        "{} keeps files of an earlier undo of a merge, and this one was not undone",
                        at.display()
                    )));
                }
            }
        };
        Ok(Aside {
            src,
            prints: begun.unwrap_or_default(),
            root,
            tree,
            at,
            held,
        })
    }

    /// The directory of `path` in the checkout, and its name there. With `make`, a directory
    /// that is missing is made.
    fn place<'p>(&self, path: &'p Path, make: bool) -> rustix::io::Result<(OwnedFd, &'p OsStr)> {
        let mut at = sub_dir(&self.root, ".")?;
        for dir in path.parent().into_iter().flat_map(Path::components) {
            let dir = dir.as_os_str();
            if make {
                made(mkdirat(&at, dir, Mode::from_raw_mode(0o777)))?;
            }
            at = sub_dir(&at, dir)?;
        }
        Ok((at, path.file_name().ok_or(Errno::INVAL)?))
    }

    /// What the checkout has at `path`.
    fn now(&self, path: &[u8]) -> Result<Option<String>> {
        let path = os_path(path);
        let print = match self.place(&path, false) {
            Ok((dir, name)) => print_of(dir, name),
            Err(e) if absent(e) => Ok(None),
            Err(e) => Err(e.into()),
        };
        print.map_err(|e| TreeError::io(&path, e))
    }

    /// Take the prints of the files `paths` in the checkout.
    pub(super) fn look(&mut self, paths: &BTreeSet<Vec<u8>>) -> Result<()> {
        self.prints.clear();
        for p in paths {
            if let Some(print) = self.now(p)? {
                self.prints.insert(path_key(p), print);
            }
        }
        Ok(())
    }

    fn print(&self, path: &[u8]) -> Option<&String> {
        self.prints.get(&path_key(path))
    }

    /// Move the files `paths` here. Returns what is not as its print says.
    pub(super) fn take(&mut self, paths: &BTreeSet<Vec<u8>>) -> Result<BTreeSet<Vec<u8>>> {
        let failed = |e: Errno| TreeError::io(&self.at, e.into());
        made(mkdirat(&self.tree, HELD, Mode::from_raw_mode(0o700))).map_err(failed)?;
        let held = sub_dir(&self.tree, HELD).map_err(failed)?;
        let mut late = BTreeSet::new();
        for p in paths {
            let print = self.print(p);
            let found = if print.is_none_or(|print| print == DIRECTORY) {
                self.now(p)?
            } else {
                let (path, name) = (os_path(p), name_of(p));
                let moved = self
                    .place(&path, false)
                    .and_then(|(dir, from)| renameat(dir, from, &held, &name));
                match moved {
                    Err(e) if !absent(e) => return Err(TreeError::io(&path, e.into())),
                    _ => {}
                }
                print_of(&held, name.as_ref()).map_err(|e| TreeError::io(&self.at, e))?
            };
            if found.as_ref() != print {
                late.insert(p.clone());
            }
        }
        self.held = Some(held);
        Ok(late)
    }

    /// Remove the files `paths` that still are as their prints say. Returns the others.
    pub(super) fn discard(&self, paths: &BTreeSet<Vec<u8>>) -> Result<BTreeSet<Vec<u8>>> {
        let mut late = BTreeSet::new();
        let Some(held) = &self.held else {
            return Ok(late);
        };
        for p in paths {
            let Some(print) = self.print(p).filter(|print| *print != DIRECTORY) else {
                continue;
            };
            let name = name_of(p);
            let failed = |e| TreeError::io(&self.at.join(&name), e);
            if print_of(held, name.as_ref()).map_err(failed)?.as_ref() == Some(print) {
                unlinkat(held, &name, AtFlags::empty()).map_err(|e| failed(e.into()))?;
            } else {
                late.insert(p.clone());
            }
        }
        Ok(late)
    }

    /// Those of `paths` where the checkout has something else than a directory.
    pub(super) fn taken<'p>(
        &self,
        paths: impl Iterator<Item = &'p Vec<u8>>,
    ) -> Result<BTreeSet<Vec<u8>>> {
        let mut taken = BTreeSet::new();
        for p in paths {
            if self.now(p)?.is_some_and(|print| print != DIRECTORY) {
                taken.insert(p.clone());
            }
        }
        Ok(taken)
    }

    /// Paths among `paths` whose journaled `restoring` print disagrees with either the held
    /// copy (if still in `undo`) or the checkout slot (if the held copy was already restored).
    pub(super) fn mismatched_restoring(
        &self,
        paths: &BTreeSet<Vec<u8>>,
    ) -> Result<BTreeSet<Vec<u8>>> {
        let mut out = BTreeSet::new();
        for p in paths {
            let Some(expected) = self.print(p) else {
                continue;
            };
            let found = if let Some(held) = &self.held {
                let name = name_of(p);
                let failed = |e| TreeError::io(&self.at.join(&name), e);
                match print_of(held, name.as_ref()).map_err(failed)? {
                    Some(found) => Some(found),
                    None => self.now(p)?,
                }
            } else {
                self.now(p)?
            };
            if found.as_ref() != Some(expected) {
                out.insert(p.clone());
            }
        }
        Ok(out)
    }

    /// Put what is here of `paths` back where nothing took its place. Any restored path whose
    /// bytes or executable mask differed from its recorded print is added to `mismatched`.
    /// Else it goes if it is as its print says, and stays here if not.
    pub(super) fn give_back(
        &self,
        paths: &BTreeSet<Vec<u8>>,
        mismatched: &mut BTreeSet<Vec<u8>>,
    ) -> Result<()> {
        let Some(held) = &self.held else {
            return Ok(());
        };
        let mut kept = vec![];
        for p in paths {
            let name = name_of(p);
            let failed = |e| TreeError::io(&self.at.join(&name), e);
            let Some(found) = print_of(held, name.as_ref()).map_err(failed)? else {
                continue;
            };
            let path = os_path(p);
            let put = self.place(&path, true).and_then(|(dir, to)| {
                if found == DIRECTORY {
                    return renameat_with(held, &name, dir, to, RenameFlags::NOREPLACE);
                }
                linkat(held, &name, dir, to, AtFlags::empty())?;
                unlinkat(held, &name, AtFlags::empty())
            });
            match put.map_err(std::io::Error::from) {
                Ok(()) => {
                    if self.print(p) != Some(&found) {
                        mismatched.insert(p.clone());
                    }
                    continue;
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        ErrorKind::AlreadyExists
                            | ErrorKind::NotADirectory
                            | ErrorKind::DirectoryNotEmpty
                    ) || e.raw_os_error() == Some(Errno::LOOP.raw_os_error()) => {}
                Err(e) => return Err(TreeError::io(&path, e)),
            }
            let same = found != DIRECTORY && self.now(p)?.as_ref() == Some(&found);
            if same || self.print(p) == Some(&found) {
                unlinkat(held, &name, AtFlags::empty()).map_err(|e| failed(e.into()))?;
            } else {
                let path = single_line(&path.to_string_lossy(), MAX_LABEL);
                kept.push(format!("{path} is in {}", self.at.join(&name).display()));
            }
        }
        if !kept.is_empty() {
            return Err(TreeError::Invalid(format!(
                "somebody changed files while a merge of main was undone, and others took their places: {}",
                kept.join(", ")
            )));
        }
        let _ = unlinkat(&self.tree, HELD, AtFlags::REMOVEDIR);
        Ok(())
    }

    /// Remove a submodule's directory at `path` in the checkout and each directory above it,
    /// where it is empty.
    pub(super) fn remove_empty(&self, path: &Path) {
        let remove = |path: &Path| -> rustix::io::Result<()> {
            let (dir, name) = self.place(path, false)?;
            unlinkat(dir, name, AtFlags::REMOVEDIR)
        };
        let _ = remove(path);
        for dir in path.ancestors().skip(1) {
            if dir.as_os_str().is_empty() || remove(dir).is_err() {
                break;
            }
        }
    }

    /// Make the directory `path` in the checkout where nothing is.
    pub(super) fn make_dir(&self, path: &Path) -> Result<()> {
        self.place(path, true)
            .and_then(|(dir, name)| made(mkdirat(dir, name, Mode::from_raw_mode(0o777))))
            .map_err(|e| TreeError::io(path, e.into()))
    }
}

/// Another's directory does as well.
fn made(made: rustix::io::Result<()>) -> rustix::io::Result<()> {
    match made {
        Err(Errno::EXIST) => Ok(()),
        made => made,
    }
}

/// The name here of the file at `path`.
pub(super) fn name_of(path: &[u8]) -> String {
    format!("{:x}", Sha256::digest(path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    /// A tree with `src/dir/item`, and `outside` beside the checkout.
    fn tree() -> (tempfile::TempDir, PathBuf, BTreeSet<Vec<u8>>) {
        let tree = tempfile::tempdir().unwrap();
        let src = tree.path().join("src");
        fs::create_dir_all(src.join("dir")).unwrap();
        fs::create_dir(tree.path().join("outside")).unwrap();
        fs::write(src.join("dir/item"), "merged\n").unwrap();
        (tree, src, BTreeSet::from([b"dir/item".to_vec()]))
    }

    #[test]
    fn nothing_is_put_back_through_a_link() {
        for text in ["merged\n", "mine\n"] {
            let (tree, src, paths) = tree();
            let mut aside = Aside::new(&src, tree.path(), None).unwrap();
            aside.look(&paths).unwrap();
            assert!(aside.take(&paths).unwrap().is_empty());
            let held = tree.path().join(HELD).join(name_of(b"dir/item"));
            fs::write(&held, text).unwrap();
            fs::remove_dir(src.join("dir")).unwrap();
            symlink("../outside", src.join("dir")).unwrap();

            // The role died, and the next one goes on.
            let begun = Some(aside.prints.clone());
            let aside = Aside::new(&src, tree.path(), begun).unwrap();
            let back = aside.give_back(&paths, &mut BTreeSet::new());
            let outside = fs::read_dir(tree.path().join("outside")).unwrap();
            assert_eq!(outside.count(), 0);
            assert!(src.join("dir").is_symlink());
            // The merge's own bytes are in Git. Anybody else's stay.
            if text == "merged\n" {
                back.unwrap();
                assert!(!tree.path().join(HELD).exists());
            } else {
                let why = back.unwrap_err().to_string();
                assert!(why.contains("dir/item is in "), "{why}");
                assert_eq!(fs::read_to_string(&held).unwrap(), text);
            }
        }
    }

    #[test]
    fn a_checkout_that_became_a_link_is_not_opened() {
        let (tree, src, paths) = tree();
        let mut aside = Aside::new(&src, tree.path(), None).unwrap();
        aside.look(&paths).unwrap();
        assert!(aside.take(&paths).unwrap().is_empty());
        fs::rename(&src, tree.path().join("moved")).unwrap();
        symlink("outside", &src).unwrap();

        let begun = Some(aside.prints.clone());
        assert!(Aside::new(&src, tree.path(), begun.clone()).is_err());
        let linked = tree.path().join("linked");
        symlink(tree.path(), &linked).unwrap();
        assert!(Aside::new(&tree.path().join("moved"), &linked, begun).is_err());
        let outside = fs::read_dir(tree.path().join("outside")).unwrap();
        assert_eq!(outside.count(), 0);
        let held = tree.path().join(HELD).join(name_of(b"dir/item"));
        assert_eq!(fs::read_to_string(held).unwrap(), "merged\n");
    }

    #[test]
    fn nothing_is_taken_or_removed_through_a_link() {
        let (tree, src, paths) = tree();
        let mut aside = Aside::new(&src, tree.path(), None).unwrap();
        aside.look(&paths).unwrap();
        let outside = tree.path().join("outside");
        fs::rename(src.join("dir/item"), outside.join("item")).unwrap();
        fs::create_dir(outside.join("empty")).unwrap();
        fs::remove_dir(src.join("dir")).unwrap();
        symlink("../outside", src.join("dir")).unwrap();

        assert_eq!(aside.take(&paths).unwrap(), paths);
        aside.remove_empty(Path::new("dir/empty"));
        aside.make_dir(Path::new("dir/new")).unwrap_err();
        aside.give_back(&paths, &mut BTreeSet::new()).unwrap();
        let text = fs::read_to_string(outside.join("item")).unwrap();
        assert_eq!(text, "merged\n");
        assert!(outside.join("empty").is_dir() && !outside.join("new").exists());
    }
}
