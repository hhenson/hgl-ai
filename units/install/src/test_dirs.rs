use std::{
    fs, io,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
};

pub(crate) fn private_dir(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new().mode(0o700).create(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

pub(crate) fn linux_host_dirs(home: &Path) -> io::Result<PathBuf> {
    let base = home.join(".local/share/hgl-v3");
    for path in [home.join(".local"), home.join(".local/share"), base.clone()] {
        private_dir(&path)?;
    }
    for name in ["bin", "logins", "bridge", "nats"] {
        private_dir(&base.join(name))?;
    }
    Ok(base)
}
