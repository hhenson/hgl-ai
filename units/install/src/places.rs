//! The bridge owns the place registry. Further users can traverse the
//! registry and work in task directories, without access to either home.
use crate::{
    client::Host,
    sys::{Cmd, RealSystem, System},
};
use anyhow::{Context, Result, ensure};
use rustix::fs::{Mode, OFlags, mkdirat, open, openat};
use std::{
    fs::{self, File},
    io::{Read, Write},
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

fn has_mode(path: &Path, gid: u32, mode: u32) -> Result<bool> {
    let m = path
        .symlink_metadata()
        .with_context(|| format!("cannot inspect task places: {}", path.display()))?;
    Ok(m.is_dir()
        && m.uid() == unsafe { libc::geteuid() }
        && m.gid() == gid
        && m.mode() & 0o7777 == mode)
}

fn directory(path: &Path, gid: u32, mode: u32) -> Result<()> {
    ensure!(
        has_mode(path, gid, mode)?,
        "unsafe task places: {}",
        path.display()
    );
    Ok(())
}

// What an interrupted `registry` leaves of a directory it had just made:
// empty, private and, on Linux, with the setgid bit of its parent.
fn unfinished(path: &Path, gid: u32) -> Result<bool> {
    Ok(
        has_mode(path, gid, 0o700 | REGISTRY_MODE & 0o2000)?
            && fs::read_dir(path)?.next().is_none(),
    )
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
        let missing = create && !parent.try_exists()?;
        if missing {
            fs::DirBuilder::new().mode(0o700).create(&parent)?;
        }
        if missing || create && unfinished(&parent, gid)? {
            fs::set_permissions(&parent, fs::Permissions::from_mode(REGISTRY_MODE))?;
        }
        directory(&parent, gid, REGISTRY_MODE)?;
    }
    Ok(())
}

const DIR: OFlags = OFlags::DIRECTORY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

// The other login controls entries below the probe. Pin the directory,
// refuse links and special files, and never write to an existing file.
pub(crate) fn check_source(dir: &File, gid: u32, content: &[u8]) -> Result<()> {
    let m = dir.metadata()?;
    ensure!(
        m.gid() == gid && m.mode() & 0o7777 == TASK_MODE,
        "unshared directory"
    );
    let file = File::from(openat(
        dir,
        "source",
        OFlags::RDWR | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    let m = file.metadata()?;
    ensure!(
        m.is_file() && m.nlink() == 1 && m.gid() == gid && m.mode() & 0o7777 == 0o660,
        "unshared source"
    );
    let mut bytes = Vec::new();
    file.take(64).read_to_end(&mut bytes)?;
    ensure!(bytes == content, "handoff mismatch");
    Ok(())
}

// Both logins must be able to reopen the other's work for editing.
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
        let dir = File::from(open(&path, DIR, Mode::empty())?);
        let mut source = File::create_new(path.join("source"))?;
        source.write_all(b"bridge")?;
        source.set_permissions(fs::Permissions::from_mode(0o660))?;
        dir.set_permissions(fs::Permissions::from_mode(TASK_MODE))?;
        let out = RealSystem.run(&cmd.clone().args(["places", &name]))?;
        ensure!(
            out.ok() && out.stdout == "shared\n",
            "further user cannot share task places"
        );
        let nested = File::from(openat(&dir, "nested", DIR, Mode::empty())?);
        check_source(&nested, group()?, b"turn")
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
    let dir = File::from(open(&path, DIR, Mode::empty())?);
    check_source(&dir, group()?, b"bridge")?;
    mkdirat(&dir, "nested", Mode::RWXU | Mode::RWXG)?;
    let nested = openat(&dir, "nested", DIR, Mode::empty())?;
    let mut file = File::from(openat(
        &nested,
        "source",
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR | Mode::RGRP | Mode::WGRP,
    )?);
    file.write_all(b"turn")?;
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

    #[test]
    fn registry_finishes_only_an_empty_directory_that_it_left() -> Result<()> {
        let temp = hgl_ai_kit::testing::hub_process::OwnedDir::new("unfinished")?;
        let root = temp.path();
        let gid = unsafe { libc::getegid() };
        std::os::unix::fs::chown(root, None, Some(gid))?;
        let mode = |path: &Path, mode| fs::set_permissions(path, fs::Permissions::from_mode(mode));
        mode(root, REGISTRY_MODE)?;
        let left = 0o700 | REGISTRY_MODE & 0o2000;
        for name in [".tasks", ".main"] {
            // The first step alone, as a killed run leaves it.
            let dir = root.join(name);
            if dir.try_exists()? {
                fs::remove_dir(&dir)?;
            }
            fs::DirBuilder::new().mode(0o700).create(&dir)?;
            assert_eq!(dir.metadata()?.mode() & 0o7777, left);
            let refused = |create| -> bool {
                let e = registry(root, gid, create).unwrap_err().to_string();
                e == format!("unsafe task places: {}", dir.display())
            };
            // A check alone changes nothing.
            assert!(refused(false));
            fs::write(dir.join("file"), "")?;
            assert!(refused(true));
            fs::remove_file(dir.join("file"))?;
            for other in [0o2755, 0o2770, 0o1700, 0o500] {
                mode(&dir, other)?;
                assert!(refused(true), "{other:o}");
            }
            fs::remove_dir(&dir)?;
            let target = root.join("target");
            fs::DirBuilder::new().mode(0o700).create(&target)?;
            std::os::unix::fs::symlink(&target, &dir)?;
            assert!(refused(true));
            fs::remove_file(&dir)?;
            fs::remove_dir(&target)?;
            fs::DirBuilder::new().mode(0o700).create(&dir)?;
            registry(root, gid, true)?;
            registry(root, gid, false)?;
        }
        assert!(!unfinished(root, gid.wrapping_add(1))?);
        Ok(())
    }

    // The owner's script needs root. Run its own lines for the places with
    // stand-ins for the account commands and a scratch directory.
    #[test]
    fn root_script_finishes_only_an_empty_directory_that_it_left() -> Result<()> {
        let temp = hgl_ai_kit::testing::hub_process::OwnedDir::new("root-places")?;
        let places = temp.path().join("places");
        let script = include_str!("further-user.sh");
        let start = script.find("bridge=$(id").context("places")?;
        let end = script.find("publish() {").context("publish")?;
        let lines = script[start..end]
            .replace("@BRIDGE@", "worker")
            .replace("@REGISTRY_MODE@", "750");
        let run_with = |owner: &str, group: &str, tools: &str| -> Result<(bool, String)> {
            let text = format!(
                r#"set -efu
umask 077
places=$1 owner=$2 group=$3
id() {{ echo 501; }}
chown() {{ [ "$1 $2" = "worker:hgl-v3-places $places" ]; owner=501 group=hgl-v3-places; }}
owner_mode() {{ echo "$owner $(command stat -c %a "$1" 2>/dev/null || command stat -f %Lp "$1")"; }}
stat() {{ echo "$group"; }}
{tools}
{lines}
echo "$owner $group""#
            );
            let out = std::process::Command::new("/bin/sh")
                .env_clear()
                .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
                .args(["-c", &text, "sh"])
                .arg(&places)
                .args([owner, group])
                .output()?;
            let error = String::from_utf8(out.stderr)?;
            if !out.status.success() {
                ensure!(
                    error == format!("unsafe task places: {}\n", places.display()),
                    "{error}"
                );
            }
            Ok((out.status.success(), String::from_utf8(out.stdout)?))
        };
        // The state that each step of the script leaves.
        let run = |owner: &str| {
            let group = if owner == "501" {
                "hgl-v3-places"
            } else {
                "root"
            };
            run_with(owner, group, "")
        };
        let done = (true, "501 hgl-v3-places\n".to_owned());
        let mode = || -> Result<u32> { Ok(places.metadata()?.mode() & 0o777) };
        let set = |mode| fs::set_permissions(&places, fs::Permissions::from_mode(mode));
        assert_eq!(run("0")?, done);
        assert_eq!((run("501")?, mode()?), (done.clone(), 0o750));
        // Left before the chown, and between it and the chmod.
        for owner in ["0", "501"] {
            set(0o700)?;
            assert_eq!((run(owner)?, mode()?), (done.clone(), 0o750));
        }
        for (owner, other) in [("502", 0o700), ("0", 0o755), ("0", 0o750), ("501", 0o770)] {
            set(other)?;
            assert!(!run(owner)?.0, "{owner} {other:o}");
            assert_eq!(mode()?, other);
        }
        set(0o700)?;
        fs::write(places.join("file"), "")?;
        assert!(!run("0")?.0 && !run("501")?.0);
        fs::remove_file(places.join("file"))?;
        // A name of newlines alone, a listing that fails, and another group.
        fs::write(places.join("\n"), "")?;
        assert!(!run("0")?.0 && !run("501")?.0);
        fs::remove_file(places.join("\n"))?;
        assert!(!run_with("0", "root", "ls() { return 1; }")?.0);
        assert!(!run_with("501", "staff", "")?.0);
        assert_eq!(mode()?, 0o700);
        assert_eq!(run("501")?, done);
        fs::remove_dir(&places)?;
        let target = temp.path().join("target");
        fs::DirBuilder::new().mode(0o700).create(&target)?;
        std::os::unix::fs::symlink(&target, &places)?;
        assert!(!run("0")?.0);
        Ok(())
    }
}
