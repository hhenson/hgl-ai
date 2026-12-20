// Keep the directories checked at preflight open. Walk from the service home
// without following links and reject a different directory on subsequent use.
use anyhow::{Result, ensure};
use hgl_ai_kit::hub::new_id;
use rustix::{
    fs::{
        Access, AtFlags, Dir, FileType, Mode, OFlags, RenameFlags, accessat, mkdirat, open, openat,
        renameat_with, statat, unlinkat,
    },
    io::Errno,
};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    fs::File,
    io::{Read, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

const DIRECTORY: OFlags = OFlags::DIRECTORY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

pub struct Managed {
    home: PathBuf,
    uid: u32,
    pinned: RefCell<BTreeMap<PathBuf, File>>,
}

impl Managed {
    pub fn new(home: &Path, uid: u32) -> Self {
        Self {
            home: home.into(),
            uid,
            pinned: RefCell::default(),
        }
    }

    pub fn dir(&self, path: &Path) -> Result<File> {
        let mut file = File::from(open(&self.home, DIRECTORY, Mode::empty())?);
        let mut current = self.home.clone();
        self.check(&current, &file)?;
        for part in path.strip_prefix(&self.home)?.iter() {
            current.push(part);
            file = File::from(openat(file, part, DIRECTORY, Mode::empty())?);
            self.check(&current, &file)?;
        }
        Ok(file)
    }

    fn check(&self, path: &Path, file: &File) -> Result<()> {
        let m = file.metadata()?;
        ensure!(
            m.uid() == self.uid && m.mode() & 0o022 == 0 && m.mode() & 0o100 != 0,
            "unsafe directory"
        );
        let mut pinned = self.pinned.borrow_mut();
        if let Some(old) = pinned.get(path) {
            let before = old.metadata()?;
            ensure!(
                before.ino() == m.ino() && before.dev() == m.dev(),
                "directory replaced"
            );
        } else {
            pinned.insert(path.into(), file.try_clone()?);
        }
        Ok(())
    }

    pub fn destination(&self, path: &Path) -> Result<File> {
        let dir = self.dir(path)?;
        ensure!(
            dir.metadata()?.mode() & 0o700 == 0o700,
            "destination requires owner rwx"
        );
        accessat(
            &dir,
            ".",
            Access::WRITE_OK | Access::EXEC_OK,
            AtFlags::EACCESS,
        )?;
        Ok(dir)
    }

    pub fn mkdir(&self, path: &Path) -> Result<()> {
        let dir = self.destination(path.parent().unwrap())?;
        mkdirat(&dir, path.file_name().unwrap(), Mode::RWXU)?;
        dir.sync_all()?;
        self.destination(path)?;
        Ok(())
    }

    pub fn read(&self, path: &Path) -> Result<Option<String>> {
        let dir = self.dir(path.parent().unwrap())?;
        let file = match openat(
            dir,
            path.file_name().unwrap(),
            OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        ) {
            Ok(fd) => File::from(fd),
            Err(Errno::NOENT) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let m = file.metadata()?;
        ensure!(
            m.is_file() && m.uid() == self.uid && m.mode() & 0o777 == 0o600 && m.nlink() == 1,
            "unsafe managed file"
        );
        let mut text = String::new();
        file.take(16 * 1024 * 1024 + 1).read_to_string(&mut text)?;
        ensure!(text.len() <= 16 * 1024 * 1024, "oversized managed file");
        Ok(Some(text))
    }

    pub fn write(&self, path: &Path, data: &str, previous: Option<&str>) -> Result<()> {
        let parent = path.parent().unwrap();
        let dir = self.destination(parent)?;
        // A torn first write must leave the unclaimed store empty.
        let stage = if path.ends_with("admin.cred") {
            self.destination(parent.parent().unwrap())?
        } else {
            dir.try_clone()?
        };
        let tmp = format!(".hgl-v3-{}", new_id());
        let mut file = File::from(openat(
            &stage,
            tmp.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?);
        let result = (|| -> Result<()> {
            file.write_all(data.as_bytes())?;
            file.sync_all()?;
            let flags = if let Some(expected) = previous {
                ensure!(
                    self.read(path)?.as_deref() == Some(expected),
                    "managed file changed"
                );
                RenameFlags::empty()
            } else {
                RenameFlags::NOREPLACE
            };
            renameat_with(&stage, tmp.as_str(), &dir, path.file_name().unwrap(), flags)?;
            dir.sync_all()?;
            Ok(())
        })();
        if result.is_err() {
            let _ = unlinkat(&stage, tmp.as_str(), AtFlags::empty());
        }
        result
    }

    pub fn remove_temp(&self, path: &Path) -> Result<()> {
        unlinkat(
            self.dir(path.parent().unwrap())?,
            path.file_name().unwrap(),
            AtFlags::empty(),
        )?;
        Ok(())
    }

    pub fn store_bytes(&self, root: &Path) -> Result<u64> {
        let parent = self.dir(root)?;
        let dir = match openat(&parent, "store", DIRECTORY, Mode::empty()) {
            Ok(fd) => File::from(fd),
            Err(Errno::NOENT) => return Ok(0),
            Err(e) => return Err(e.into()),
        };
        self.check(&root.join("store"), &dir)?;
        tree_bytes(&dir, self.uid, parent.metadata()?.dev(), 0)
    }
}

fn tree_bytes(dir: &File, uid: u32, device: u64, depth: u32) -> Result<u64> {
    let m = dir.metadata()?;
    ensure!(
        depth < 64 && m.uid() == uid && m.dev() == device && m.mode() & 0o722 == 0o700,
        "unsafe store directory"
    );
    accessat(
        dir,
        ".",
        Access::WRITE_OK | Access::EXEC_OK,
        AtFlags::EACCESS,
    )?;
    let device_id = rustix::fs::fstat(dir)?.st_dev;
    let mut total = 0;
    for entry in Dir::read_from(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        let stat = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
        ensure!(
            stat.st_uid == uid && stat.st_dev == device_id && stat.st_mode & 0o022 == 0,
            "foreign store entry"
        );
        match FileType::from_raw_mode(stat.st_mode) {
            FileType::Directory => {
                let child = File::from(openat(dir, name, DIRECTORY, Mode::empty())?);
                total += tree_bytes(&child, uid, device, depth + 1)?;
            }
            FileType::RegularFile if stat.st_nlink == 1 => {
                total += u64::try_from(stat.st_blocks)? * 512
            }
            _ => anyhow::bail!("redirected or special store entry"),
        }
    }
    Ok(total)
}
