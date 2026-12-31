//! Apple's real compiler for a seat (hgl-ai#7300). `/usr/bin/cc` and Apple's other
//! starters keep a cache in the account's Darwin temporary directory and set `TMPDIR` to
//! it. No profile grants that directory, as all runs of the account share it.
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::{Command, Stdio};

use hgl_ai_kit::apple::{self, Tools};

use super::Launch;

/// The tools below the directory that `xcode-select -p` names: that of `DEVELOPER_DIR`, else
/// the selected one, else Apple's default. A run that needs no compiler starts without them.
pub fn find() -> Option<Tools> {
    let out = Command::new("/usr/bin/xcode-select")
        .arg("-p")
        .current_dir("/")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    named(&out.stdout)
}

/// The tools of the directory in `answer`, the output of `xcode-select -p`.
fn named(answer: &[u8]) -> Option<Tools> {
    let dir = Path::new(OsStr::from_bytes(answer.strip_suffix(b"\n")?));
    if !dir.is_absolute() {
        return None;
    }
    apple::at(dir).ok()
}

impl Launch {
    /// Let the run read `tools`, and return `path` with them right before `/usr/bin`.
    /// `sdkroot` is the caller's own `SDKROOT`, which wins.
    pub fn compiler(
        &mut self,
        tools: &Tools,
        path: &OsStr,
        sdkroot: Option<&OsStr>,
    ) -> io::Result<OsString> {
        let path = tools.path(path).map_err(io::Error::other)?;
        self.grant(&tools.root, false)?;
        if sdkroot.is_none_or(OsStr::is_empty) {
            self.set_env("SDKROOT", &tools.sdk);
        }
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Mode, Network, Role};
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    fn developer(dir: PathBuf) -> PathBuf {
        let bin = dir.join("usr/bin");
        fs::create_dir_all(&bin).unwrap();
        for name in ["cc", "clang"] {
            fs::write(bin.join(name), []).unwrap();
            fs::set_permissions(bin.join(name), fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::create_dir_all(dir.join("SDKs/MacOSX.sdk")).unwrap();
        dir
    }

    #[test]
    fn the_directory_that_xcode_select_names_gives_the_tools() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let dir = developer(root.join("developer tools"));
        let found = |answer: String| named(answer.as_bytes()).map(|tools| tools.root);
        assert_eq!(found(format!("{}\n", dir.display())), Some(dir));
        // A choice that is of no use is not replaced by another compiler.
        let missing = root.join("missing");
        assert_eq!(found(format!("{}\n", missing.display())), None);
        assert_eq!(found("\n".into()), None);
        assert_eq!(found("developer tools\n".into()), None);
    }

    #[test]
    fn a_seat_reads_the_real_tools_and_gains_no_write() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let tools = apple::at(&developer(root.join("tools"))).unwrap();
        let work = root.join("work");
        fs::create_dir(&work).unwrap();
        let run = |sdkroot: Option<&str>| {
            let network = Network::LoopbackSeat(443);
            let mode = Mode::MultiUser;
            let mut run =
                Launch::prepare(Role::Seat, network, mode, &work, &work, &work, None).unwrap();
            let (params, at) = (run.params.len(), run.profile.len());
            let rules = run.final_rules.clone();
            let path = OsStr::new("/v3/bin:/usr/bin:/bin");
            let path = run.compiler(&tools, path, sdkroot.map(OsStr::new)).unwrap();
            let bin = tools.root.join("usr/bin");
            let want = format!("/v3/bin:{}:/usr/bin:/bin", bin.display());
            assert_eq!(path, OsString::from(want));
            // One more root, to read only.
            let added: Vec<_> = run.params[params..].iter().map(|(_, v)| v).collect();
            assert_eq!(added, [tools.root.as_os_str()]);
            let text = &run.profile[at..];
            assert!(text.contains("(allow file-read* (subpath"), "{text}");
            assert!(!text.contains("file-write"), "{text}");
            assert_eq!(run.final_rules, rules);
            let sdk = run.env.iter().find(|(k, _)| k == "SDKROOT");
            sdk.map(|(_, v)| v.clone())
        };
        assert_eq!(run(None), Some(tools.sdk.clone().into()));
        assert_eq!(run(Some("")), Some(tools.sdk.clone().into()));
        assert_eq!(run(Some("/own.sdk")), None);
    }
}
