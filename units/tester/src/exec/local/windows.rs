//! Handle-based access to packed files and reports.
use super::{Input, Workspace};
use hgl_ai_kit::windows::{Directory, identity};
use std::{fs::File, io, os::windows::fs::MetadataExt, path::Path};

pub(super) type ArtifactDir = Directory;

pub(super) fn artifact_directory(ws: &Workspace, path: &Path) -> io::Result<Directory> {
    if ![&ws.src, &ws.build, &ws.tmp]
        .iter()
        .any(|root| path.starts_with(root))
    {
        return Err(io::Error::other("outside workspace"));
    }
    Directory::open(path, false)
}

pub(super) fn read(path: &Path) -> io::Result<File> {
    let invalid = || io::Error::other("invalid pack path");
    let parent = Directory::open(path.parent().ok_or_else(invalid)?, false)?;
    parent.read(
        path.file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(invalid)?,
    )
}

pub(super) fn version(file: &File) -> io::Result<crate::exec::FileVersion> {
    let (volume, index) = identity(file)?;
    let meta = file.metadata()?;
    Ok((
        volume.into(),
        index,
        meta.len(),
        meta.last_write_time() as i64,
        0,
    ))
}

impl Input {
    pub fn freeze(root: &Path, path: &Path, digest: [u8; 32]) -> io::Result<Self> {
        let input = Self { digest };
        if !input.unchanged(root, path) {
            return Err(io::Error::other("invalid packed file"));
        }
        Ok(input)
    }

    pub(super) fn unchanged(&self, root: &Path, path: &Path) -> bool {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        path.starts_with(root)
            && read(path)
                .and_then(|mut f| io::copy(&mut f, &mut hash))
                .is_ok()
            && hash.finalize().as_slice() == self.digest
    }
}

pub(super) fn has_tool(tool: &str) -> bool {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).any(|dir| {
        ["", ".exe", ".cmd", ".bat"]
            .iter()
            .any(|ext| dir.join(format!("{tool}{ext}")).is_file())
    })
}
