use crate::{Result, other};
use rustix::fs::{Mode, OFlags, mkdirat, openat};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::Path;

pub(super) fn directory(path: &Path, create: bool) -> Result<File> {
    if create {
        match fs::DirBuilder::new().mode(0o700).create(path) {
            Ok(()) => (),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => (),
            Err(_) => return Err(other("cannot create the private stack directory")),
        }
    }
    let dir = File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .map_err(|_| other("expected a private stack directory"))?;
    let m = dir
        .metadata()
        .map_err(|_| other("cannot inspect stack directory"))?;
    if m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o777 != 0o700 {
        return Err(other(
            "stack directories must be owned by the login user with mode 0700",
        ));
    }
    Ok(dir)
}

pub(super) fn private_file(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let invalid =
        || other("expected a nonempty private regular file owned by the login user, mode 0600");
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| invalid())?;
    read_private(file, limit)
}

pub(super) fn read_private(file: File, limit: u64) -> Result<Vec<u8>> {
    let invalid = || other("invalid private stack file (expected mode 0600)");
    let m = file.metadata().map_err(|_| invalid())?;
    if !m.is_file()
        || m.uid() != unsafe { libc::geteuid() }
        || m.nlink() != 1
        || m.mode() & 0o777 != 0o600
        || m.len() > limit
    {
        return Err(invalid());
    }
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| invalid())?;
    if bytes.is_empty() || bytes.len() as u64 > limit {
        return Err(invalid());
    }
    Ok(bytes)
}

pub(super) fn child_dir(parent: &File, name: &str, create: bool) -> Result<File> {
    if create {
        match mkdirat(parent, name, Mode::RWXU) {
            Ok(()) | Err(rustix::io::Errno::EXIST) => (),
            Err(_) => return Err(other("cannot create stack CLI directory")),
        }
    }
    let dir = File::from(
        openat(
            parent,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(|_| other("expected a private stack CLI directory"))?,
    );
    let m = dir
        .metadata()
        .map_err(|_| other("cannot inspect stack CLI directory"))?;
    if m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o777 != 0o700 {
        return Err(other("expected stack CLI directory mode 0700"));
    }
    Ok(dir)
}

pub(super) fn read_at(parent: &File, name: &str, limit: u64) -> Result<Vec<u8>> {
    let file = openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(|_| other("missing stack CLI file"))?;
    read_private(file.into(), limit)
}

pub(super) fn initialize_codex(home: &File) -> Result<()> {
    let dir = child_dir(
        home,
        &hgl_ai_config::account_paths::runtime(hgl_ai_proto::Runtime::Codex).home,
        true,
    )?;
    put_file(
        &dir,
        "config.toml",
        b"cli_auth_credentials_store = \"file\"\n",
        false,
    )
}

pub(super) fn install_skill(home: &File, runtime: hgl_ai_proto::Runtime) -> Result<()> {
    let native = hgl_ai_config::account_paths::runtime(runtime);
    let parent = std::iter::once(native.home.as_str())
        .chain(native.skills.split('/'))
        .chain(["hgl-ai"])
        .try_fold(
            home.try_clone()
                .map_err(|_| other("cannot open stack home"))?,
            |parent, component| child_dir(&parent, component, true),
        )?;
    let bytes = crate::skill::SKILL.as_bytes();
    if read_at(&parent, "SKILL.md", 256 * 1024).is_ok_and(|b| b == bytes) {
        return Ok(());
    }
    put_file(&parent, "SKILL.md", bytes, true)
}

/// The installer lock serializes writers. Keep the directory descriptor across
/// publication so a CLI cannot redirect supervisor writes through a renamed path.
fn put_file(dir: &File, dest: &str, bytes: &[u8], replace: bool) -> Result<()> {
    use rustix::fs::{AtFlags, linkat, renameat, unlinkat};
    let stage = ".hgl-ai-installing";
    let _ = unlinkat(dir, stage, AtFlags::empty());
    let fd = openat(
        dir,
        stage,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )
    .map_err(|_| other("cannot stage CLI configuration"))?;
    File::from(fd)
        .write_all(bytes)
        .map_err(|_| other("cannot write CLI configuration"))?;
    if replace {
        return renameat(dir, stage, dir, dest).map_err(|_| other("cannot publish the CLI skill"));
    }
    match linkat(dir, stage, dir, dest, AtFlags::empty()) {
        Ok(()) | Err(rustix::io::Errno::EXIST) => (),
        Err(_) => return Err(other("cannot initialize CLI configuration")),
    }
    unlinkat(dir, stage, AtFlags::empty())
        .map_err(|_| other("cannot remove staged CLI configuration"))
}
