//! The bridge owns the place registry. Further users can traverse the
//! registry and work in task directories, without access to either home.
use crate::{
    client::Host,
    sys::{Cmd, RealSystem, System},
};
use anyhow::{Result, ensure};
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::Path,
};

pub const ROOT: &str = "/opt/hgl-v3/places";

// Darwin inherits the parent group and can clear setgid on directories.
// Linux needs the bit on every ancestor for the same inheritance.
pub const REGISTRY_MODE: u32 = if cfg!(target_os = "macos") {
    0o750
} else {
    0o2750
};
const TASK_MODE: u32 = REGISTRY_MODE | 0o020;

fn group() -> Result<u32> {
    let mut buf = vec![0u8; 65536];
    let mut record = std::mem::MaybeUninit::<libc::group>::uninit();
    let mut found = std::ptr::null_mut();
    // SAFETY: the result points into record and buf until the gid is copied.
    unsafe {
        ensure!(
            libc::getgrnam_r(
                c"hgl-v3-places".as_ptr(),
                record.as_mut_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                &mut found
            ) == 0
                && found == record.as_mut_ptr(),
            "missing places group"
        );
        Ok((*found).gr_gid)
    }
}

pub fn shared(host: &Host) -> bool {
    host.tables
        .get("tree")
        .and_then(|t| t.get("work_root"))
        .and_then(|s| s.as_str())
        == Some(ROOT)
}

fn directory(path: &Path, gid: u32, mode: u32) -> Result<()> {
    let m = path.symlink_metadata()?;
    ensure!(
        m.is_dir()
            && m.uid() == unsafe { libc::geteuid() }
            && m.gid() == gid
            && m.mode() & 0o7777 == mode,
        "unsafe task places"
    );
    Ok(())
}

pub fn verify(create: bool) -> Result<()> {
    let root = Path::new(ROOT);
    for dir in root.ancestors().skip(1) {
        let m = dir.symlink_metadata()?;
        ensure!(
            m.is_dir() && m.uid() == 0 && m.mode() & 0o022 == 0,
            "unsafe places parent"
        );
    }
    registry(root, group()?, create)
}

fn registry(root: &Path, gid: u32, create: bool) -> Result<()> {
    directory(root, gid, REGISTRY_MODE)?;
    for name in [".tasks", ".main"] {
        let parent = root.join(name);
        if create && !parent.try_exists()? {
            fs::DirBuilder::new().mode(0o700).create(&parent)?;
            fs::set_permissions(&parent, fs::Permissions::from_mode(REGISTRY_MODE))?;
        }
        directory(&parent, gid, REGISTRY_MODE)?;
    }
    Ok(())
}

// Verify an actual write by the selected user, not just group membership.
pub fn check(host: &Host, cmd: &Cmd) -> Result<()> {
    ensure!(
        shared(host),
        "stage tree.shared_places before adding a further user"
    );
    verify(false)?;
    let root = Path::new(ROOT).join(".tasks");
    let name = format!(".check-{}", hgl_ai_kit::hub::new_id());
    let path = root.join(&name);
    fs::DirBuilder::new().mode(0o700).create(&path)?;
    let result = (|| -> Result<()> {
        fs::set_permissions(&path, fs::Permissions::from_mode(TASK_MODE))?;
        let out = RealSystem.run(&cmd.clone().args(["places", &name]))?;
        ensure!(
            out.ok() && out.stdout == "shared\n",
            "further user cannot share task places"
        );
        Ok(())
    })();
    fs::remove_dir_all(path)?;
    result
}

pub fn probe(name: &str) -> Result<()> {
    ensure!(
        name.strip_prefix(".check-")
            .is_some_and(|id| id.len() == 32 && id.bytes().all(|v| v.is_ascii_hexdigit())),
        "invalid probe"
    );
    let path = Path::new(ROOT).join(".tasks").join(name);
    let m = path.symlink_metadata()?;
    ensure!(
        m.is_dir() && m.gid() == group()? && m.mode() & 0o7777 == TASK_MODE,
        "invalid probe directory"
    );
    let marker = path.join(hgl_ai_kit::hub::new_id());
    fs::File::create_new(&marker)?;
    fs::remove_file(marker)?;
    println!("shared");
    Ok(())
}

#[cfg(all(test, feature = "integration"))]
mod fixtures {
    use super::*;
    #[test]
    fn registry_inherits_group_without_opening_private_homes() -> Result<()> {
        let temp = hgl_ai_kit::testing::hub_process::OwnedDir::new("registry")?;
        let root = temp.path();
        // The scratch parent can belong to a group outside this login.
        let gid = unsafe { libc::getegid() };
        std::os::unix::fs::chown(root, None, Some(gid))?;
        fs::set_permissions(root, fs::Permissions::from_mode(REGISTRY_MODE))?;
        registry(root, gid, true)?;
        registry(root, gid, false)?;
        fs::set_permissions(root.join(".tasks"), fs::Permissions::from_mode(TASK_MODE))?;
        assert!(registry(root, gid, false).is_err());
        assert!(probe("../bad").is_err());
        Ok(())
    }
}
