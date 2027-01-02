//! The bridge owns the place registry. Further users can traverse the
//! registry and work in task directories, without access to either home.
use crate::{
    client::Host,
    refusal::{Cause, Found, Part, Told, above, part},
    sys::{Cmd, Output, System},
};
use anyhow::{Context, Result, ensure};
use rustix::fs::{Mode, OFlags, mkdirat, open, openat};
use std::{
    fs::{self, File},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, PermissionsExt},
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
            Told::new(
                "missing places group",
                "missing places group",
                Cause::Missing
            )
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

fn inspect(path: &Path) -> Result<fs::Metadata> {
    path.symlink_metadata()
        .with_context(|| format!("cannot inspect task places: {}", path.display()))
}

fn of_mode(m: &fs::Metadata, gid: u32, mode: u32) -> Found {
    let found = Found::new(m).folder().owner(unsafe { libc::geteuid() });
    found.group(gid).exactly(mode)
}

fn has_mode(path: &Path, gid: u32, mode: u32) -> Result<bool> {
    Ok(of_mode(&inspect(path)?, gid, mode).wrong().is_none())
}

fn directory(path: &Path, gid: u32, mode: u32) -> Result<()> {
    of_mode(&inspect(path)?, gid, mode).accept("unsafe task places:", path)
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
    above(root, Path::new("/"), 0, "unsafe places parent")?;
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
pub(crate) fn check_source(dir: &File, at: &Path, gid: u32, content: &[u8]) -> Result<()> {
    let m = dir.metadata()?;
    let found = Found::new(&m).group(gid).exactly(TASK_MODE);
    part(Part::Shared, found.accept("unshared directory", at))?;
    let at = at.join("source");
    let file = openat(
        dir,
        "source",
        OFlags::RDWR | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    );
    let file = file.with_context(|| format!("cannot open {}", at.display()));
    let file = File::from(part(Part::Source, file)?);
    let m = file.metadata()?;
    let found = Found::new(&m).file().group(gid).exactly(0o660).one_link();
    part(Part::Source, found.accept("unshared source", &at))?;
    let mut bytes = Vec::new();
    file.take(64).read_to_end(&mut bytes)?;
    let same = bytes == content;
    let wrong = || Told::of("handoff mismatch:", &at, "it has other bytes", Cause::Bytes);
    part(Part::Source, same.then_some(()).ok_or_else(wrong))
}

/// Why the helper of the further user refused the probe, by its codes, or else how it ended.
/// No text of its stderr is shown.
fn answered(out: &Output) -> Result<()> {
    if out.ok() && out.stdout == "shared\n" {
        return Ok(());
    }
    let why = match (out.code, crate::further::heard(&out.stderr)) {
        (Some(0), _) => "its helper gave another answer".into(),
        (_, Some(why)) => why,
        (Some(code), None) => format!("its helper gave no reason, and ended with exit code {code}"),
        (None, None) if out.timed_out => "its helper ran out of time".into(),
        (None, None) => "its helper gave no reason, and was ended by a signal".into(),
    };
    anyhow::bail!("further user cannot share task places: {why}")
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
        let ask = cmd.clone().args(["places", &name]).keep_stderr();
        let out = host.system().run(&ask);
        answered(&out.context("cannot run the helper of the further user")?)?;
        let nested = File::from(openat(&dir, "nested", DIR, Mode::empty())?);
        check_source(&nested, &path.join("nested"), group()?, b"turn")
    })();
    let removed = fs::remove_dir_all(path);
    // Why the probe failed says more than what it left.
    result?;
    removed.context("cannot remove the probe of the task places")
}

pub fn probe(name: &str) -> Result<()> {
    ensure!(
        name.strip_prefix(".check-")
            .is_some_and(|id| id.len() == 32 && id.bytes().all(|v| v.is_ascii_hexdigit())),
        Told::from(Cause::Probe)
    );
    let path = Path::new(ROOT).join(".tasks").join(name);
    let dir = File::from(part(Part::Shared, open(&path, DIR, Mode::empty()))?);
    check_source(&dir, &path, part(Part::Group, group())?, b"bridge")?;
    let made = mkdirat(&dir, "nested", Mode::RWXU | Mode::RWXG);
    let nested = made.and_then(|()| openat(&dir, "nested", DIR, Mode::empty()));
    let nested = part(Part::New, nested)?;
    let file = openat(
        &nested,
        "source",
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR | Mode::RGRP | Mode::WGRP,
    );
    let mut file = File::from(part(Part::NewSource, file)?);
    part(Part::NewSource, file.write_all(b"turn"))?;
    println!("shared");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::refusal::tests::{chmod, file, place, why};
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn a_failed_probe_says_the_helpers_reason_or_how_it_ended() {
        let said = |code, stdout: &str, stderr: &str| {
            let (stdout, stderr) = (stdout.into(), stderr.into());
            let out = Output {
                code,
                stdout,
                stderr,
                ..Output::default()
            };
            why(answered(&out))
        };
        let what = "further user cannot share task places";
        let reason = "hgl-v3-seat: refused bin mode: s3cret";
        assert_eq!(
            said(Some(1), "", &format!("sudo: s3cret\n{reason}\n")),
            format!("{what}: bin of the account home: its mode is wrong")
        );
        let none = format!("{what}: its helper gave no reason, and ended with exit code 1");
        for other in ["", "sudo: s3cret\n", "hgl-v3-seat: refused s3cret mode\n"] {
            assert_eq!(said(Some(1), "shared\n", other), none, "{other}");
        }
        assert_eq!(
            said(Some(0), "s3cret\n", reason),
            format!("{what}: its helper gave another answer")
        );
        assert!(said(None, "", "").ends_with("was ended by a signal"));
        assert!(why(answered(&Output::expired())).ends_with("ran out of time"));
        answered(&Output::success("shared\n")).unwrap();
    }

    #[test]
    fn a_refused_place_is_named_with_what_is_wrong() {
        let (_dir, root, _) = place();
        let gid = root.metadata().unwrap().gid();
        let at = root.display();
        assert_eq!(
            why(directory(&root, gid, 0o750)),
            format!("unsafe task places: {at}: its mode is 0700, not 0750")
        );
        let source = root.join("source");
        file(&source, "text", 0o600);
        let check = || {
            why(check_source(
                &File::open(&root).unwrap(),
                &root,
                gid,
                b"other",
            ))
        };
        assert_eq!(
            check(),
            format!("unshared directory {at}: its mode is 0700, not {TASK_MODE:04o}")
        );
        chmod(&root, TASK_MODE);
        let source_at = source.display();
        assert_eq!(
            check(),
            format!("unshared source {source_at}: its mode is 0600, not 0660")
        );
        chmod(&source, 0o660);
        assert_eq!(
            check(),
            format!("handoff mismatch: {source_at}: it has other bytes")
        );
        fs::remove_file(&source).unwrap();
        let said = check();
        assert!(
            said.starts_with(&format!("cannot open {source_at}: ")) && said.contains("os error 2"),
            "{said}"
        );
    }
}

crate::integration_items!("src_places.rs");
