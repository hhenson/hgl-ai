//! Mac scratch setup, following install's client/mac.rs (hgl-ai#5563).
//! Run in the blocking startup task that holds the root through shutdown.
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs,
    io::ErrorKind,
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::Path,
};

const DISK: &str = "/usr/sbin/diskutil";
const IMAGE: &str = "/usr/bin/hdiutil";
type Mount = fn(&fs::File, &str) -> Result<Option<String>>;
type Device = fn(&fs::File) -> Result<String>;
type Run<'a> = dyn Fn(&str, &[&str]) -> Result<String> + 'a;

#[cfg(target_os = "macos")]
pub(super) fn prepare(cfg: &super::Settings) {
    let Some(path) = cfg.scratch.as_deref() else {
        return;
    };
    if let Err(e) = setup(path, cfg.figures.scratch_memory_gib, mounted, &helper) {
        tracing::warn!(scratch = %path.display(), error = %format!("{e:#}"), "cannot make scratch disk in memory");
    }
}

/// The GiB of the disk in memory that is mounted at the scratch directory, 0 without one.
#[cfg(target_os = "macos")]
#[cfg_attr(test, allow(dead_code))]
pub(super) fn size(cfg: &super::Settings) -> Result<u32> {
    match cfg.scratch.as_deref() {
        Some(path) => size_at(path, device, &helper),
        None => Ok(0),
    }
}

#[cfg(target_os = "macos")]
fn helper(tool: &str, args: &[&str]) -> Result<String> {
    let mut cmd = std::process::Command::new(tool);
    cmd.args(args).env("LC_ALL", "C");
    let (status, out) = crate::exec::apple::bounded_output(&mut cmd, 1 << 20)
        .inspect_err(|e| tracing::warn!(tool, action = args[0], %e, "scratch helper failed"))
        .with_context(|| format!("running {tool} {}", args[0]))?;
    ensure!(status.success(), "{tool} {}: {status}", args[0]);
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// An image in a file looks the same and counts too. A volume of a real disk takes no memory.
/// It is the disk of the directory that the runs get, by whatever path that is set.
fn size_at(path: &Path, device: Device, run: &Run<'_>) -> Result<u32> {
    let open = fs::File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(path);
    let dir = match open {
        Ok(dir) => dir,
        // No run gets it.
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(0);
        }
        Err(e) => return Err(e).context("cannot open the scratch directory"),
    };
    let volume = device(&dir)?;
    // Such as a share of another host.
    if !volume.starts_with("/dev/") {
        return Ok(0);
    }
    let disk = store(&volume, run)?;
    let info = run(DISK, &["info", &format!("/dev/{disk}")])?;
    if field(&info, "Protocol").context("diskutil gives no protocol")? != "Disk Image" {
        return Ok(0);
    }
    let bytes: u64 = field(&info, "Disk Size")
        .and_then(|size| {
            size.split_once('(')?
                .1
                .split_once(" Bytes)")?
                .0
                .parse()
                .ok()
        })
        .context("diskutil gives no disk size")?;
    Ok(u32::try_from(bytes.div_ceil(1 << 30))?)
}

fn name(path: &str) -> Option<&str> {
    path.strip_prefix("/Volumes/").filter(|n| {
        (1..=255).contains(&n.len())
            && !n.starts_with(['.', '-', ' '])
            && !n.ends_with(' ')
            && n.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._- ".contains(&b))
    })
}

fn setup(path: &Path, gib: u32, mount_at: Mount, run: &Run<'_>) -> Result<()> {
    if gib == 0 {
        return Ok(());
    }
    let path = path.to_str().context("scratch path is not UTF-8")?;
    match directory(path) {
        Ok(dir) if mount_at(&dir, path)?.is_some() => return Ok(()),
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let label = name(path).context("automatic memory disk requires /Volumes/<name>")?;
    create(path, label, gib, mount_at, run)
}

fn directory(path: &str) -> std::io::Result<fs::File> {
    fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(path)
}

/// Ask the kernel about the open directory itself. Looking up the path again
/// could report a new mount while the descriptor still points at the old one.
#[cfg(target_os = "macos")]
fn mounted(dir: &fs::File, path: &str) -> Result<Option<String>> {
    let (on, from) = mount_of(dir)?;
    Ok((on == path).then_some(from))
}

#[cfg(target_os = "macos")]
#[cfg_attr(test, allow(dead_code))]
fn device(dir: &fs::File) -> Result<String> {
    Ok(mount_of(dir)?.1)
}

/// Where the file system of `dir` is mounted, and from what.
#[cfg(target_os = "macos")]
fn mount_of(dir: &fs::File) -> Result<(String, String)> {
    use std::os::fd::AsRawFd;
    let mut info = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: dir stays open and the result buffer holds one statfs.
    if unsafe { libc::fstatfs(dir.as_raw_fd(), info.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: fstatfs succeeded and initialized the structure.
    let info = unsafe { info.assume_init() };
    let text = |field: &[libc::c_char]| -> Result<String> {
        let end = field
            .iter()
            .position(|&c| c == 0)
            .context("unterminated mount name")?;
        Ok(String::from_utf8(
            field[..end].iter().map(|&c| c as u8).collect(),
        )?)
    };
    Ok((text(&info.f_mntonname)?, text(&info.f_mntfromname)?))
}

fn create(path: &str, label: &str, gib: u32, mount_at: Mount, run: &Run<'_>) -> Result<()> {
    let existing = match fs::remove_dir(path) {
        Ok(()) => false,
        Err(e) if e.kind() == ErrorKind::NotFound => false,
        Err(_) => {
            ensure!(fs::symlink_metadata(path)?.is_dir(), "expected a directory");
            ensure!(fs::read_dir(path)?.next().is_none(), "scratch is not empty");
            true
        }
    };
    let before = run(DISK, &["list"]).unwrap_or_default();
    let sectors = u64::from(gib) << 21;
    let raw = run(IMAGE, &["attach", "-nomount", &format!("ram://{sectors}")])?;
    let dev = raw.trim();
    if !dev.strip_prefix("/dev/").is_some_and(whole) {
        return unexpected(&raw, &before, u64::from(gib) << 30, run);
    }
    ensure!(
        !before
            .lines()
            .any(|line| line.split_whitespace().next() == Some(dev)),
        "hdiutil named an existing disk"
    );
    let mount = || -> Result<()> {
        let erased = run(DISK, &["erasevolume", "APFS", label, dev])?;
        if existing {
            let volume = find_volume(dev, &erased, run).context("cannot find new APFS volume")?;
            run(DISK, &["unmount", &volume])?;
            run(DISK, &["mount", "-mountPoint", path, &volume])?;
        }
        // Pin the directory while checking ownership so a later path
        // replacement cannot redirect chmod to another volume or a symlink.
        let dir = directory(path)?;
        let volume = mount_at(&dir, path)?.context("volume did not mount at scratch")?;
        ensure!(owns(dev, &volume, run), "foreign volume at scratch");
        let pinned = dir.metadata()?;
        let current = fs::symlink_metadata(path)?;
        ensure!(
            (current.dev(), current.ino()) == (pinned.dev(), pinned.ino()),
            "scratch changed during volume verification"
        );
        dir.set_permissions(fs::Permissions::from_mode(0o700))?;
        Ok(())
    };
    if let Err(e) = mount() {
        if run(IMAGE, &["detach", dev]).is_err() && run(IMAGE, &["detach", "-force", dev]).is_err()
        {
            return Err(e.context(format!("failed to detach {dev}")));
        }
        return Err(e);
    }
    Ok(())
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}
fn whole(s: &str) -> bool {
    s.strip_prefix("disk").is_some_and(digits)
}
fn base(s: &str) -> Option<&str> {
    if whole(s) {
        return Some(s);
    }
    let (disk, slice) = s.rsplit_once('s')?;
    (whole(disk) && digits(slice)).then_some(disk)
}

fn field<'a>(info: &'a str, key: &str) -> Option<&'a str> {
    info.lines().find_map(|line| {
        let (k, v) = line.split_once(':')?;
        (k.trim() == key)
            .then(|| v.trim())
            .filter(|v| !v.is_empty())
    })
}

fn owns(dev: &str, volume: &str, run: &Run<'_>) -> bool {
    let disk = &dev[5..];
    volume.strip_prefix("/dev/").and_then(base) == Some(disk)
        || store(volume, run).is_ok_and(|store| store == disk)
}

/// The whole disk that `volume` is on. APFS can put the physical store on the container
/// instead of the volume. Another file system has none.
fn store(volume: &str, run: &Run<'_>) -> Result<String> {
    // A snapshot, as of the system's own volume, has one more part.
    let id = volume
        .strip_prefix("/dev/")
        .and_then(|v| base(v).or_else(|| base(v.rsplit_once('s')?.0)));
    let id = id.context("the scratch is on no disk")?;
    let mut info = run(DISK, &["info", volume])?;
    if field(&info, "APFS Physical Store").is_none() {
        let container = field(&info, "APFS Container").or_else(|| field(&info, "Part of Whole"));
        let Some(container) = container.filter(|c| whole(c)) else {
            return Ok(id.to_owned());
        };
        info = run(DISK, &["info", &format!("/dev/{container}")])?;
    }
    match field(&info, "APFS Physical Store") {
        Some(store) => Ok(base(store).context("unexpected APFS store")?.to_owned()),
        None => Ok(id.to_owned()),
    }
}

fn find_volume(dev: &str, erased: &str, run: &Run<'_>) -> Option<String> {
    let list = run(DISK, &["apfs", "list"]).unwrap_or_default();
    let mut ours = false;
    let from_list = list.lines().find(|line| {
        if line.contains("Container disk") || line.contains("APFS Container Reference:") {
            ours = false;
        }
        if line.contains("APFS Physical Store Disk:") {
            ours = line.split_whitespace().last().and_then(base) == dev.strip_prefix("/dev/");
        }
        ours && line.contains("APFS Volume Disk")
    });
    let line = from_list.or_else(|| erased.lines().find(|l| l.contains("Formatting disk")))?;
    let id = line
        .split_whitespace()
        .find(|s| !whole(s) && base(s).is_some())?;
    let volume = format!("/dev/{id}");
    owns(dev, &volume, run).then_some(volume)
}

/// Malformed attach output must never lead to formatting. Even a non-forced
/// detach needs one new, unmounted image of exactly the requested size.
fn unexpected(raw: &str, before: &str, bytes: u64, run: &Run<'_>) -> Result<()> {
    let old: Vec<_> = before
        .lines()
        .filter_map(|line| {
            let disk = line.strip_prefix("/dev/")?.split_whitespace().next()?;
            whole(disk).then_some(disk)
        })
        .collect();
    let mut candidates = raw.split_whitespace().filter_map(|word| {
        let id = word.strip_prefix("/dev/")?;
        base(id.strip_prefix('r').unwrap_or(id))
    });
    let Some(id) = candidates.next() else {
        bail!("unexpected hdiutil output, memory disk may remain attached");
    };
    let dev = format!("/dev/{id}");
    if candidates.all(|other| other == id)
        && !old.is_empty()
        && !old.contains(&id)
        && let Ok(info) = run(DISK, &["info", &dev])
        && field(&info, "Whole") == Some("Yes")
        && field(&info, "Protocol") == Some("Disk Image")
        && field(&info, "Disk Size").is_some_and(|size| size.contains(&format!("({bytes} Bytes)")))
        && field(&info, "Mounted").is_some_and(|v| {
            matches!(v, "No" | "Not applicable")
                || (v.starts_with("Not applicable (") && v.ends_with(')'))
        })
    {
        run(IMAGE, &["detach", &dev])
            .with_context(|| format!("unexpected hdiutil output, failed to detach {dev}"))?;
        bail!("unexpected hdiutil output (detached {dev})");
    }
    bail!("unexpected hdiutil output, memory disk may remain attached")
}

#[cfg(test)]
mod tests;
