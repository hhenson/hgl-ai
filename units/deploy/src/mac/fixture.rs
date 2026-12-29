//! What install supplies, shared by the scripted and login-domain fixtures.
use super::*;
use std::os::unix::fs::PermissionsExt as _;

/// Whether the rehearsal can use the login's launchd domain.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Access {
    Usable,
    /// The sandbox around this process withholds the domain. This says nothing about the pair.
    Withheld,
}

/// Read the answer to `launchctl print DOMAIN`. Only a denial inside a sandbox, of the answer
/// or of the start of launchctl (EPERM), is a missing prerequisite. Every other failure is an
/// error, also a denial without a sandbox.
pub(super) fn access(domain: &str, confined: bool, probe: Result<Output>) -> Result<Access> {
    let probe = match probe {
        Ok(probe) => probe,
        Err(error) => {
            let cause = error.downcast_ref::<std::io::Error>();
            if confined && cause.and_then(|e| e.raw_os_error()) == Some(libc::EPERM) {
                return Ok(Access::Withheld);
            }
            return Err(error.context(format!("cannot ask launchd for {domain}")));
        }
    };
    if probe.ok() {
        return Ok(Access::Usable);
    }
    if confined && probe.code == Some(1) && probe.stderr.contains("Operation not permitted") {
        return Ok(Access::Withheld);
    }
    bail!(
        "no usable launchd domain {domain}: {:?} {}",
        probe.code,
        probe.stderr
    )
}

pub(super) fn write(path: &Path, bytes: impl AsRef<[u8]>, mode: u32) -> Result<()> {
    fs::write(path, bytes)?;
    Ok(fs::set_permissions(path, fs::Permissions::from_mode(mode))?)
}

pub(super) fn bootstrap(
    root: &Path,
    user: &str,
    more: &str,
    version: &str,
    mut first: impl std::io::Read,
) -> Result<Place> {
    for name in [
        "bin",
        "boot",
        "unit",
        "stage",
        "unit/private",
        "unit/private/a",
        "unit/private/a/new",
    ] {
        let path = root.join(name);
        fs::create_dir(&path)?;
        let mode = if matches!(name, "bin" | "boot" | "unit") {
            0o755
        } else {
            0o700
        };
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    }
    let base = root.join("unit");
    let binary = root.join("bin/program");
    let profile = base.join("profile");
    let live = base.join("private/a");
    let new = live.join("new");
    let policy = format!(
        "deploy_user {user}\nstage {}\nbinary {}\n{more}",
        root.join("stage").display(),
        binary.display()
    );
    write(&profile, policy, 0o644)?;
    std::io::copy(&mut first, &mut File::create(&binary)?)?;
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755))?;
    fs::copy(&binary, new.join("program"))?;
    let digests = format!(
        "{}  {}\n{}  {}\n",
        hash(&profile)?,
        profile.display(),
        hash(&binary)?,
        binary.display()
    );
    write(&new.join("digests"), digests, 0o600)?;
    write(
        &live.join("journal"),
        format!("bootstrap {version} over none\n"),
        0o600,
    )?;
    write(&live.join("phase"), "complete\n", 0o600)?;
    std::os::unix::fs::symlink("a", base.join("private/live"))?;
    Ok(Place {
        base,
        root: root.into(),
        boot: root.join("boot"),
        // SAFETY: the call has no precondition.
        owner: unsafe { libc::geteuid() },
    })
}

pub(super) fn pair(place: &Place, labels: [&str; 2], role: &str, uid: u32) -> Result<()> {
    write(
        &place.base.join("labels"),
        format!("{}\n", labels.join(" ")),
        0o644,
    )?;
    write(
        &place.base.join("service-user"),
        format!("{role} {uid}\n"),
        0o644,
    )?;
    write(&place.base.join("private/slot"), "a\n", 0o600)
}

/// Even on a broken journal or an unrecognised plist, try both labels.
pub(super) fn cleanup(sys: &dyn System, labels: &[String; 2]) -> Result<()> {
    let mut failures = Vec::new();
    for label in labels {
        let target = format!("{}/{label}", sys.domain());
        if let Err(error) = unload(sys, &target) {
            failures.push(format!("{target}: {error:#}"));
        }
    }
    ensure!(failures.is_empty(), "{}", failures.join(", "));
    Ok(())
}

fn unload(sys: &dyn System, target: &str) -> Result<()> {
    use launchd::{LAUNCHCTL, REQUEST};
    let loaded = |most| {
        let out = sys.run(LAUNCHCTL, &["print", target], most)?;
        launchd::loaded(&out, target)
    };
    if matches!(loaded(REQUEST), Ok(false)) {
        return Ok(());
    }

    // A lost request can leave KeepAlive in force. Never kill until launchd
    // acknowledges bootout or says it is already in progress.
    let bootout = || -> Result<()> {
        let out = sys.run(LAUNCHCTL, &["bootout", target], REQUEST)?;
        ensure!(
            matches!(out.code, Some(0 | 36 | 37)),
            "bootout: {:?} {}",
            out.code,
            out.stderr
        );
        Ok(())
    };
    if let Err(first) = bootout() {
        if matches!(loaded(REQUEST), Ok(false)) {
            return Ok(());
        }
        if let Err(second) = bootout() {
            if !matches!(loaded(REQUEST), Ok(false)) {
                bail!("unconfirmed unload: {first:#}, {second:#}");
            }
            return Ok(());
        }
    }
    if matches!(loaded(REQUEST), Ok(false)) {
        return Ok(());
    }
    let kill = sys.run(LAUNCHCTL, &["kill", "SIGKILL", target], REQUEST);
    let end = sys.now() + REQUEST;
    launchd::wait_until_gone(sys, || {
        let left = end.saturating_sub(sys.now());
        ensure!(!left.is_zero(), "still loaded");
        loaded(left)
    })
    .with_context(|| format!("cannot confirm removal after SIGKILL: {kill:?}"))
}
