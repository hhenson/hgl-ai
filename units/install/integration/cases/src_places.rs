#[cfg(all(test, feature = "integration"))]
mod fixtures {
    use super::*;
    use std::os::unix::fs::MetadataExt as _;
    #[test]
    fn the_helpers_reason_comes_over_the_real_transport() {
        use crate::{refusal::tests::why, sys::RealSystem};
        let asked = |script: &str| {
            let cmd = Cmd::new("sh").args(["-c", script]).keep_stderr();
            why(answered(&RealSystem.run(&cmd).unwrap()))
        };
        let said = asked(
            "echo 'sudo: s3cret' >&2; echo 'hgl-v3-seat: refused bin mode: s3cret' >&2; exit 1",
        );
        assert_eq!(
            said,
            "further user cannot share task places: bin of the account home: its mode is wrong"
        );
        let said = asked("echo 'hgl-v3-seat: refused bin s3cret: s3cret' >&2; exit 1");
        assert!(said.ends_with("gave no reason, and ended with exit code 1"));
        let said = asked("echo 'sudo: s3cret' >&2; exit 1");
        assert!(
            said.ends_with("gave no reason, and ended with exit code 1"),
            "{said}"
        );
    }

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
                e.starts_with(&format!("unsafe task places: {}: ", dir.display()))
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
        let script = include_str!("../../src/further-user.sh");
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
                // What is wrong, after the path.
                let at = format!("unsafe task places: {}: ", places.display());
                let wrong = error.strip_prefix(&at).and_then(|w| w.strip_suffix('\n'));
                return Ok((false, wrong.with_context(|| error.clone())?.to_owned()));
            }
            Ok((true, String::from_utf8(out.stdout)?))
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
        let group = "its group is root, not hgl-v3-places, and UID";
        for (owner, other, wrong) in [
            (
                "502",
                0o700,
                format!("{group} 502 owns it, not 501, and its mode is 700, not 750"),
            ),
            (
                "0",
                0o755,
                format!("{group} 0 owns it, not 501, and its mode is 755, not 750"),
            ),
            ("0", 0o750, format!("{group} 0 owns it, not 501")),
            ("501", 0o770, "its mode is 770, not 750".into()),
        ] {
            set(other)?;
            assert_eq!(run(owner)?, (false, wrong), "{owner} {other:o}");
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
        assert_eq!(
            run_with("501", "staff", "")?,
            (
                false,
                "its group is staff, not hgl-v3-places, and its mode is 700, not 750".into()
            )
        );
        assert_eq!(mode()?, 0o700);
        assert_eq!(run("501")?, done);
        fs::remove_dir(&places)?;
        let target = temp.path().join("target");
        fs::DirBuilder::new().mode(0o700).create(&target)?;
        std::os::unix::fs::symlink(&target, &places)?;
        let (done, wrong) = run("0")?;
        assert!(!done && wrong.starts_with("it is a link, and "), "{wrong}");
        fs::remove_file(&places)?;
        fs::write(&places, "")?;
        let (done, wrong) = run("501")?;
        assert!(
            !done && wrong.starts_with("it is not a folder, and its mode is "),
            "{wrong}"
        );
        Ok(())
    }
}
