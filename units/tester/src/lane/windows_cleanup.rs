//! Windows remove_dir_all does not follow directory reparse points.
//! Pin the ancestors separately so the removal itself cannot be redirected.
use hgl_ai_kit::windows::Directory;
use std::{
    fs,
    io::{self, ErrorKind},
    path::Path,
};

pub(crate) fn task(root: &Path) -> io::Result<()> {
    let parent = root.parent().ok_or(ErrorKind::InvalidInput)?;
    let _pin = match Directory::open(parent, false) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        result => result?,
    };
    match fs::remove_dir_all(root) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

pub(super) fn runs(root: &Path, ids: &[String]) -> io::Result<()> {
    for id in ids {
        crate::build::check_build_id(id).map_err(io::Error::other)?;
        task(&root.join(id))?;
    }
    Ok(())
}
