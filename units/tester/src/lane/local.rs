//! Pin the source read-only. Only a checked private copy enters the test tree.
use super::*;
use rustix::fs::{Mode, OFlags};
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::MetadataExt;

#[derive(Debug)]
pub(super) struct Source {
    file: File,
    pub size: u64,
    mode: u32,
}

impl Source {
    pub fn open(root: &Path, v: &Value, build: &Value, step: &str) -> Result<Self> {
        let id = match &build["reused"] {
            Value::Null => field(build, "id")?,
            owner => field(owner, "from")?,
        };
        check_build_id(id)?;
        let name = step
            .strip_prefix("artifacts/")
            .context("invalid artifact")?;
        ensure!(
            name.split('/').all(|s| !matches!(s, "" | "." | "..")),
            "invalid artifact"
        );
        let path = root.join("artifacts").join(id).join(name);
        ensure!(
            path.as_os_str() == std::ffi::OsStr::new(field(v, "path")?),
            "wrong artifact path"
        );
        // Check every component in the open itself. We need search permission
        // on ancestors, but a confined tester need not be able to list them.
        let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC;
        #[cfg(target_os = "linux")]
        let fd = rustix::fs::openat2(
            rustix::fs::CWD,
            path,
            flags,
            Mode::empty(),
            rustix::fs::ResolveFlags::NO_SYMLINKS,
        )?;
        #[cfg(target_os = "macos")]
        let fd = rustix::fs::open(path, flags | OFlags::NOFOLLOW_ANY, Mode::empty())?;
        let file = File::from(fd);
        let meta = file.metadata()?;
        ensure!(
            meta.is_file()
                && Some(meta.dev()) == v["dev"].as_u64()
                && Some(meta.ino()) == v["ino"].as_u64(),
            "artifact replaced"
        );
        let size = v["size"].as_u64().context("missing size")?;
        let mode = v["mode"]
            .as_u64()
            .filter(|m| *m <= 0o777)
            .context("invalid mode")? as u32;
        let source = Self { file, size, mode };
        source.check()?;
        Ok(source)
    }

    fn check(&self) -> Result<()> {
        let meta = self.file.metadata()?;
        ensure!(meta.len() == self.size, "artifact size changed");
        ensure!(meta.mode() & 0o777 == self.mode, "artifact mode changed");
        Ok(())
    }

    pub fn recipe(&self) -> Result<Vec<u8>> {
        ensure!(
            self.size <= crate::recipe::MAX_BYTES,
            "oversized tests.toml"
        );
        let mut text = Vec::new();
        (&self.file).take(self.size).read_to_end(&mut text)?;
        ensure!(text.len() as u64 == self.size, "short recipe");
        self.check()?;
        Ok(text)
    }

    pub fn copy(&self, target: &Path, cancel: &Cancel, progress: &Progress) -> Result<[u8; 32]> {
        let dir = tempfile::tempdir_in(target.parent().unwrap())?;
        let path = dir.path().join("copy");
        let (dest, cloned) = snapshot(&self.file, &path)?;
        let mut input = if cloned { &dest } else { &self.file };
        let mut hash = Sha256::new();
        let mut buffer = vec![0; self.size.min(1 << 20) as usize];
        let mut done = 0;
        while done < self.size {
            ensure!(!cancel.is_cancelled(), "ended");
            let n = (self.size - done).min(buffer.len() as u64) as usize;
            let bytes = &mut buffer[..n];
            input.read_exact(bytes)?;
            if !cloned {
                (&dest).write_all(bytes)?;
            }
            hash.update(bytes);
            done += n as u64;
            progress.bytes(done, self.size);
        }
        self.check()?;
        ensure!(dest.metadata()?.len() == self.size, "incomplete copy");
        dest.set_permissions(fs::Permissions::from_mode(self.mode))?;
        ensure!(!cancel.is_cancelled(), "ended");
        tempfile::TempPath::try_from_path(path)?.persist_noclobber(target)?;
        Ok(hash.finalize().into())
    }
}

/// Try a copy-on-write clone. Across devices or without clone support,
/// stream from the same descriptor.
fn snapshot(source: &File, path: &Path) -> Result<(File, bool)> {
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        use std::os::unix::ffi::OsStrExt;
        let name = std::ffi::CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: the source descriptor and NUL-terminated destination live through the call.
        if unsafe { libc::fclonefileat(source.as_raw_fd(), libc::AT_FDCWD, name.as_ptr(), 0) } == 0
        {
            return Ok((File::open(path)?, true));
        }
    }
    let file = File::create_new(path)?;
    #[cfg(target_os = "linux")]
    if rustix::fs::ioctl_ficlone(&file, source).is_ok() {
        return Ok((file, true));
    }
    Ok((file, false))
}
