//! A refusal of a file or a folder: its path, and each condition that it does not meet.
//! The caller gives the owner as a value. No check in here asks who runs it.
use anyhow::{Context, Result, bail};
use std::{
    fs::Metadata,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

/// Who root is on this host, and where root keeps what this installer reads. The entry point
/// gives it (`root_of`): the program the real root, a fixture its own login and folders.
#[derive(Clone)]
pub struct Root {
    pub uid: u32,
    /// Where root keeps the public keys and the logins that are set apart.
    pub kept: PathBuf,
    /// The last folder above a file of root's that is checked.
    pub top: PathBuf,
}

/// Collects what is wrong. Each step adds its words if its condition fails.
#[must_use]
pub struct Found<'a> {
    m: &'a Metadata,
    wrong: Vec<String>,
}

impl<'a> Found<'a> {
    pub fn new(m: &'a Metadata) -> Self {
        Self { m, wrong: vec![] }
    }

    pub fn also(mut self, ok: bool, why: impl Into<String>) -> Self {
        if !ok {
            self.wrong.push(why.into());
        }
        self
    }

    pub fn folder(self) -> Self {
        let ok = self.m.is_dir();
        self.also(ok, "it is not a folder")
    }

    pub fn file(self) -> Self {
        let ok = self.m.is_file();
        self.also(ok, "it is no plain file")
    }

    pub fn owner(self, uid: u32) -> Self {
        let has = self.m.uid();
        self.also(has == uid, format!("UID {has} owns it, not {uid}"))
    }

    pub fn group(self, gid: u32) -> Self {
        let has = self.m.gid();
        self.also(has == gid, format!("its group is GID {has}, not {gid}"))
    }

    /// Only the owner can write it.
    pub fn closed(self) -> Self {
        let mode = self.m.mode() & 0o7777;
        let why = format!("its mode {mode:04o} lets others write it");
        self.also(mode & 0o022 == 0, why)
    }

    /// The permissions are `wanted`. The bits above 0777 do not count.
    pub fn mode(self, wanted: u32) -> Self {
        let mode = self.m.mode() & 0o777;
        let why = format!("its mode is {mode:04o}, not {wanted:04o}");
        self.also(mode == wanted, why)
    }

    /// The same, and the bits above 0777 count.
    pub fn exactly(self, wanted: u32) -> Self {
        let mode = self.m.mode() & 0o7777;
        let why = format!("its mode is {mode:04o}, not {wanted:04o}");
        self.also(mode == wanted, why)
    }

    /// At least one of `bits` is set, which lets somebody do `what`.
    pub fn any(self, bits: u32, what: &str) -> Self {
        let mode = self.m.mode() & 0o7777;
        let why = format!("its mode {mode:04o} does not let {what}");
        self.also(mode & bits != 0, why)
    }

    pub fn one_link(self) -> Self {
        let ok = self.m.nlink() == 1;
        self.also(ok, "it has another hard link")
    }

    pub fn device(self, dev: u64) -> Self {
        let ok = self.m.dev() == dev;
        self.also(ok, "it is on another file system")
    }

    pub fn filled(self) -> Self {
        let ok = self.m.len() > 0;
        self.also(ok, "it is empty")
    }

    pub fn at_most(self, limit: u64) -> Self {
        let has = self.m.len();
        let why = format!("it has {has} bytes, more than {limit}");
        self.also(has <= limit, why)
    }

    /// What is wrong, in words.
    pub fn wrong(self) -> Option<String> {
        (!self.wrong.is_empty()).then(|| self.wrong.join(", and "))
    }

    /// Refuse `path`, named as `what`, if anything is wrong.
    pub fn accept(self, what: &str, path: &Path) -> Result<()> {
        if let Some(wrong) = self.wrong() {
            bail!("{what} {}: {wrong}", path.display());
        }
        Ok(())
    }
}

/// Each folder above `path`, up to `top`, is one of `uid` that nobody else can write.
pub fn above(path: &Path, top: &Path, uid: u32, what: &str) -> Result<()> {
    for dir in path.ancestors().skip(1) {
        let m = look(dir)?;
        let found = Found::new(&m).folder().owner(uid).closed();
        found.accept(what, dir)?;
        if dir == top {
            break;
        }
    }
    Ok(())
}

/// What is at `path` itself, and not where a link leads.
pub fn look(path: &Path) -> Result<Metadata> {
    path.symlink_metadata()
        .with_context(|| format!("cannot look at {}", path.display()))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use hgl_ai_kit::testing::hub_process::OwnedDir;
    use std::{fs, os::unix::fs::PermissionsExt};

    pub fn chmod(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    /// A folder of this login with mode 0700, by its real path, and the login.
    pub fn place() -> (OwnedDir, PathBuf, u32) {
        let dir = OwnedDir::new("refusal").unwrap();
        let path = dir.path().canonicalize().unwrap();
        chmod(&path, 0o700);
        let uid = path.metadata().unwrap().uid();
        (dir, path, uid)
    }

    pub fn file(path: &Path, text: &str, mode: u32) {
        fs::write(path, text).unwrap();
        chmod(path, mode);
    }

    /// What stands for root in a test: this login, its folder in `home`, and nothing above the
    /// folder that holds `home`.
    pub fn root_of(home: &Path) -> Root {
        Root {
            uid: unsafe { libc::geteuid() },
            kept: home.join("by-root"),
            top: home.parent().unwrap_or(home).into(),
        }
    }

    /// What the refusal says, with its causes.
    pub fn why<T>(result: Result<T>) -> String {
        format!("{:#}", result.err().expect("not refused"))
    }

    #[test]
    fn each_condition_has_its_words() {
        let (_dir, root, uid) = place();
        let path = root.join("f");
        file(&path, "text", 0o664);
        let m = path.symlink_metadata().unwrap();
        let (gid, other) = (m.gid(), uid + 1);
        let found = || Found::new(&m);
        let fine = found().file().owner(uid).group(gid).mode(0o664);
        let fine = fine.exactly(0o664).one_link().filled().at_most(4);
        let fine = fine.device(m.dev()).any(0o400, "its owner read it");
        assert_eq!(fine.wrong(), None);
        for (found, words) in [
            (found().folder(), "it is not a folder".into()),
            (
                found().owner(other),
                format!("UID {uid} owns it, not {other}"),
            ),
            (
                found().group(gid + 1),
                format!("its group is GID {gid}, not {}", gid + 1),
            ),
            (
                found().closed(),
                "its mode 0664 lets others write it".into(),
            ),
            (found().mode(0o600), "its mode is 0664, not 0600".into()),
            (found().exactly(0o600), "its mode is 0664, not 0600".into()),
            (
                found().any(0o100, "its owner run it"),
                "its mode 0664 does not let its owner run it".into(),
            ),
            (
                found().device(m.dev() + 1),
                "it is on another file system".into(),
            ),
            (found().at_most(3), "it has 4 bytes, more than 3".into()),
        ] {
            assert_eq!(found.wrong(), Some(words));
        }
        assert_eq!(
            why(found().folder().closed().accept("unsafe x", &path)),
            format!(
                "unsafe x {}: it is not a folder, and its mode 0664 lets others write it",
                path.display()
            )
        );
        let says = |path: &Path, check: fn(Found) -> Found| {
            let m = path.symlink_metadata().unwrap();
            check(Found::new(&m)).wrong().unwrap()
        };
        fs::hard_link(&path, root.join("g")).unwrap();
        assert_eq!(says(&path, |f| f.one_link()), "it has another hard link");
        assert_eq!(says(&root, |f| f.file()), "it is no plain file");
        file(&path, "", 0o600);
        assert_eq!(says(&path, |f| f.filled()), "it is empty");
        // A link is neither, wherever it leads.
        std::os::unix::fs::symlink(&root, root.join("link")).unwrap();
        assert!(says(&root.join("link"), |f| f.folder()).contains("not a folder"));
    }

    #[test]
    fn each_folder_above_is_checked_up_to_the_top() {
        let (_dir, root, uid) = place();
        let inner = root.join("a/b");
        fs::create_dir_all(&inner).unwrap();
        chmod(&root.join("a"), 0o755);
        chmod(&inner, 0o755);
        let file = inner.join("file");
        let check = |uid| above(&file, &root, uid, "unsafe parent");
        check(uid).unwrap();
        assert_eq!(
            why(check(uid + 1)),
            format!(
                "unsafe parent {}: UID {uid} owns it, not {}",
                inner.display(),
                uid + 1
            )
        );
        for dir in [root.join("a"), root.clone()] {
            chmod(&dir, 0o775);
            assert_eq!(
                why(check(uid)),
                format!(
                    "unsafe parent {}: its mode 0775 lets others write it",
                    dir.display()
                )
            );
            chmod(&dir, 0o755);
        }
        // Above the top nothing is asked.
        above(&file, &inner, uid, "unsafe parent").unwrap();
        let gone = why(above(&root.join("x/y"), &root, uid, "unsafe parent"));
        let at = format!("cannot look at {}: ", root.join("x").display());
        assert!(
            gone.starts_with(&at) && gone.contains("os error 2"),
            "{gone}"
        );
    }
}
