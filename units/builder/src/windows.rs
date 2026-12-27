//! Local Windows builder storage. Keep each checked directory open without
//! delete sharing for as long as a caller uses a path below it.
use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Read},
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::{Component, Path, PathBuf, Prefix},
    process::ExitStatus,
};

use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_SHARE_READ, FILE_SHARE_WRITE,
};

fn invalid(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("unsafe builder path: {}", path.display()),
    )
}

// Win32 recognizes a device even with an extension or a superscript digit.
fn device(name: &str) -> bool {
    let stem = name.split_once('.').map_or(name, |(stem, _)| stem);
    let stem = stem.trim_end_matches(' ').to_ascii_uppercase();
    match stem.as_str() {
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" => true,
        other => matches!(
            other
                .strip_prefix("COM")
                .or_else(|| other.strip_prefix("LPT")),
            Some("1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
        ),
    }
}

// No device namespace, drive-relative names, streams or components Win32
// might trim to a different name (including a parent directory).
fn validate(path: &Path) -> io::Result<()> {
    for part in path.components() {
        match part {
            Component::Prefix(p)
                if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
                    && path.is_absolute() => {}
            Component::RootDir if path.is_absolute() => {}
            Component::CurDir => {}
            Component::Normal(name) => {
                let name = name.to_string_lossy();
                if name.ends_with([' ', '.']) || name.contains([':', '/', '\\']) || device(&name) {
                    return Err(invalid(path));
                }
            }
            _ => return Err(invalid(path)),
        }
    }
    Ok(())
}

// Open the final component itself. Inspect the handle, never a second
// lookup by name. In particular, a junction can look like a directory.
fn checked(path: &Path, options: &mut OpenOptions, directory: bool) -> io::Result<File> {
    let file = options
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let meta = file.metadata()?;
    let expected = if directory {
        meta.is_dir()
    } else {
        meta.is_file()
    };
    if !expected || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(invalid(path));
    }
    Ok(file)
}

struct Directory {
    path: PathBuf,
    pins: Vec<File>,
}

impl Directory {
    fn open(path: &Path, create: bool) -> io::Result<Self> {
        validate(path)?;
        let absolute = std::path::absolute(path)?;
        validate(&absolute)?;
        let mut dir = Self {
            path: PathBuf::new(),
            pins: Vec::new(),
        };
        for part in absolute.components() {
            dir.path.push(part);
            if matches!(part, Component::Normal(_)) {
                dir.pin(create)?;
            }
        }
        Ok(dir)
    }

    fn pin(&mut self, create: bool) -> io::Result<()> {
        let open = || {
            checked(
                &self.path,
                File::options().share_mode(FILE_SHARE_READ),
                true,
            )
        };
        let file = match open() {
            Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
                match fs::create_dir(&self.path) {
                    Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
                    _ => {}
                }
                open()?
            }
            file => file?,
        };
        self.pins.push(file);
        Ok(())
    }

    fn try_lock(&self, name: &str) -> io::Result<Option<File>> {
        // Never truncate or unlink a lock file. Contenders open the same
        // file, including over a crash. Only the OS lock denotes ownership.
        let file = checked(
            &self.path.join(name),
            File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE),
            false,
        )?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(e)) => Err(e),
        }
    }

    fn claim(&self, name: &str) -> io::Result<Option<Claim<'_>>> {
        Ok(self.try_lock(name)?.map(|file| Claim {
            _file: file,
            _dir: self,
        }))
    }
}

/// Root leadership and individual build ownership have independent lifetimes
/// (#4955). A draining builder retains each build until publication and
/// checkout release, even after giving up intake.
pub struct BuilderRoot {
    root: Directory,
    live: Directory,
}

#[must_use]
pub struct Claim<'a> {
    _file: File,
    _dir: &'a Directory,
}

impl BuilderRoot {
    pub fn open(root: &Path) -> io::Result<Self> {
        let root = Directory::open(root, true)?;
        let live = Directory::open(&root.path.join("live"), true)?;
        Ok(Self { root, live })
    }

    pub fn try_lead(&self) -> io::Result<Option<Claim<'_>>> {
        self.root.claim("builder.lock")
    }

    pub fn try_build(&self, id: &str) -> io::Result<Option<Claim<'_>>> {
        crate::build::check_build_id(id).map_err(io::Error::other)?;
        self.live.claim(id)
    }
}

/// A prepared tree can also be used outside a service root by build-one.
/// Lock in the tree so aliases and different roots agree on the same file.
pub struct Checkout {
    _lock: File,
    tree: Directory,
}

impl Checkout {
    pub fn try_open(tree: &Path) -> io::Result<Option<Self>> {
        let tree = Directory::open(tree, false)?;
        Ok(tree
            .try_lock(".hgl-ai-checkout.lock")?
            .map(|file| Self { _lock: file, tree }))
    }

    /// Run in the caller's job. Pin the step directory through command exit.
    pub fn run(&mut self, name: &str) -> anyhow::Result<ExitStatus> {
        let path = self.tree.path.join("recipe.toml");
        let mut text = String::new();
        checked(&path, File::options().share_mode(FILE_SHARE_READ), false)?
            .read_to_string(&mut text)?;
        let mut cmd = crate::powershell::plan(&self.tree.path, &text, name)?;
        let cwd = cmd.get_current_dir().expect("PowerShell plan sets cwd");
        anyhow::ensure!(cwd.starts_with(&self.tree.path), "cwd outside checkout");
        let _cwd = Directory::open(cwd, false)?;
        Ok(cmd.status()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRST: &str = "20261227-010203-abcdef";
    const SECOND: &str = "20261227-010204-123456";

    #[test]
    fn handover_leaves_build_and_checkout_with_the_draining_builder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("build root").join("lane");
        let tree = dir.path().join("prepared tree");
        fs::create_dir(&tree).unwrap();
        let old = BuilderRoot::open(&path).unwrap();
        let lead = old.try_lead().unwrap().unwrap();
        let build = old.try_build(FIRST).unwrap().unwrap();
        let checkout = Checkout::try_open(&tree).unwrap().unwrap();

        let next = BuilderRoot::open(&path).unwrap();
        assert!(next.try_lead().unwrap().is_none());
        drop(lead);
        let _new_lead = next.try_lead().unwrap().unwrap();
        let _other = next.try_build(SECOND).unwrap().unwrap();
        assert!(next.try_build(FIRST).unwrap().is_none());
        assert!(Checkout::try_open(&tree).unwrap().is_none());
        assert!(fs::remove_file(path.join("live").join(FIRST)).is_err());
        assert!(fs::rename(&tree, dir.path().join("moved")).is_err());

        drop(checkout);
        let _again = Checkout::try_open(&tree).unwrap().unwrap();
        assert!(next.try_build(FIRST).unwrap().is_none());
        drop(build);
        let _recovered = next.try_build(FIRST).unwrap().unwrap();
    }

    #[test]
    fn rejects_ambiguous_names_before_opening_or_creating_anything() {
        for name in [
            r"C:relative",
            r"\rooted",
            r"\\host\share",
            r"\\.\C:\path",
            r"..\outside",
            "trailing.",
            "trailing ",
            "file:stream",
            r"sub\Nul.txt",
            "Com¹",
        ] {
            assert!(validate(Path::new(name)).is_err(), "{name}");
        }
        let dir = tempfile::tempdir().unwrap();
        let root = BuilderRoot::open(dir.path()).unwrap();
        for id in [r"..\builder.lock", "CON", "bad:stream", "process.1.1"] {
            assert!(root.try_build(id).is_err(), "{id}");
        }
        assert_eq!(fs::read_dir(dir.path().join("live")).unwrap().count(), 0);
    }
}
