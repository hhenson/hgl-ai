//! Kimi's arm of v2 `crates/seats/src/adapter.rs` (`command_with_env`, `cargo_path`),
//! `crates/seats/src/adapter/kimi.rs` (`check_prompt`), and `crates/config/src/lib.rs`
//! (`model_args`, `model_env`, `EFFORTS`).

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use hgl_ai_kit::adaptor::proc::CmdSpec;

/// Allowed thinking effort values (v2 `crates/config/src/lib.rs` `EFFORTS`, #2815).
pub const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// Headroom under Linux's 128 KiB per-argument limit and macOS's total limit.
pub const MAX_PROMPT: usize = 100 * 1024;

/// Moved from v2 `crates/seats/src/adapter/kimi.rs`.
pub fn check_prompt(bytes: &[u8]) -> Result<(), &'static str> {
    if bytes.len() > MAX_PROMPT {
        return Err("Kimi print mode accepts prompts up to 100 KiB");
    }
    if bytes.contains(&0) {
        return Err("Kimi print mode cannot accept NUL in a prompt");
    }
    Ok(())
}

/// What one run needs: v2's `TurnInput`, with the model and effort that the request
/// names in place of a seat's resolved binding.
#[derive(Debug, Clone)]
pub struct TurnInput<'a> {
    pub prompt: &'a [u8],
    pub model: &'a str,
    pub effort: Option<&'a str>,
    /// The session to continue.
    pub resume: Option<&'a str>,
    /// The tree's `src/` (or the seat's inbox directory).
    pub cwd: &'a Path,
    /// Writable beyond `cwd`: the task directory and the shared clone (worktree metadata).
    pub writable: &'a [PathBuf],
}

/// The command line of one headless Kimi turn. The prompt is passed as `--prompt=<prompt>`
/// (already bounded and NUL-checked by [`check_prompt`]) with closed stdin. The caller
/// adds the binding's `HOME` and `KIMI_CODE_HOME`. `cargo_home` is the host's `CARGO_HOME`,
/// for its binaries alone: `inherited` leaves it out (#2802).
pub fn command(
    program: &Path,
    t: &TurnInput,
    inherited: &[(OsString, OsString)],
    cargo_home: Option<&OsStr>,
) -> CmdSpec {
    let mut a: Vec<OsString> = Vec::new();
    let s = |a: &mut Vec<OsString>, v: &[&str]| a.extend(v.iter().map(OsString::from));
    s(&mut a, &["--output-format", "stream-json", "-m", t.model]);
    if let Some(id) = t.resume {
        a.push(format!("--session={id}").into());
    }
    for d in t.writable {
        a.push("--add-dir".into());
        a.push(d.into());
    }
    let mut prompt_arg = Vec::with_capacity("--prompt=".len() + t.prompt.len());
    prompt_arg.extend_from_slice(b"--prompt=");
    prompt_arg.extend_from_slice(t.prompt);
    a.push(OsStr::from_bytes(&prompt_arg).to_os_string());

    let var = |key: &str| {
        inherited
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
    };
    let mut env = inherited.to_vec();
    if let Some(path) = cargo_path(var("PATH"), cargo_home, var("HOME")) {
        env.push(("PATH".into(), path));
    }
    if let Some(effort) = t.effort {
        env.push(("KIMI_MODEL_THINKING_EFFORT".into(), effort.into()));
    }
    env.push(("NO_COLOR".into(), "1".into()));

    CmdSpec {
        program: program.to_path_buf(),
        args: a,
        env,
        cwd: t.cwd.to_path_buf(),
        input: Vec::new(),
    }
}

// Supply Cargo before the runtime starts so tool shells can inherit it without
// relying on a login profile. Keep the service's tool search order.
fn cargo_path(
    path: Option<OsString>,
    cargo_home: Option<&OsStr>,
    home: Option<OsString>,
) -> Option<OsString> {
    let cargo_home = cargo_home.map(PathBuf::from).filter(|p| p.is_absolute());
    // With no PATH the tools search the system's directories: keep them
    // beside a configured Cargo.
    let path = path.or_else(|| cargo_home.as_ref().map(|_| "/usr/bin:/bin".into()))?;
    let cargo = cargo_home.or_else(|| {
        // v2's `AccountPaths::cargo_home`: `$HOME`'s `.cargo`.
        home.filter(|p| !p.is_empty())
            .map(|p| Path::new(&p).join(".cargo"))
    })?;
    if !cargo.is_absolute() {
        return None;
    }
    let bin = cargo.join("bin");
    let mut parts: Vec<_> = std::env::split_paths(&path).collect();
    if !parts.contains(&bin) {
        parts.push(bin);
    }
    std::env::join_paths(parts).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strs(c: &CmdSpec) -> Vec<String> {
        c.args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn kimi_bounds_prompt_before_launch() {
        assert!(check_prompt(&vec![b'x'; 100 * 1024]).is_ok());
        assert!(check_prompt(&vec![b'x'; 100 * 1024 + 1]).is_err());
        assert!(check_prompt(b"a\0b").is_err());
    }

    #[test]
    fn kimi_arguments() {
        let w = [PathBuf::from("/w/w1/r-1")];
        let t = TurnInput {
            prompt: b"PROMPT line 1\nline 2\n",
            model: "kimi-code/k3.1-pro",
            effort: Some("high"),
            resume: Some("session_fixture"),
            cwd: Path::new("/x"),
            writable: &w,
        };
        let c = command(Path::new("kimi"), &t, &[], None);
        assert!(c.input.is_empty());
        assert_eq!(
            strs(&c),
            [
                "--output-format",
                "stream-json",
                "-m",
                "kimi-code/k3.1-pro",
                "--session=session_fixture",
                "--add-dir",
                "/w/w1/r-1",
                "--prompt=PROMPT line 1\nline 2\n",
            ]
        );
        assert!(
            c.env
                .contains(&("KIMI_MODEL_THINKING_EFFORT".into(), "high".into()))
        );
        assert!(c.env.contains(&("NO_COLOR".into(), "1".into())));

        let plain = TurnInput {
            effort: None,
            resume: None,
            writable: &[],
            ..t
        };
        let c = command(Path::new("kimi"), &plain, &[], None);
        assert!(!strs(&c).iter().any(|a| a.starts_with("--session=")));
        assert!(
            !c.env
                .iter()
                .any(|(k, _)| k == "KIMI_MODEL_THINKING_EFFORT")
        );
    }

    #[test]
    fn cargo_path_keeps_service_tools_and_adds_cargo() {
        let path = cargo_path(Some("/usr/bin:/bin".into()), None, Some("/user".into())).unwrap();
        assert_eq!(
            std::env::split_paths(&path).collect::<Vec<_>>(),
            [
                PathBuf::from("/usr/bin"),
                PathBuf::from("/bin"),
                PathBuf::from("/user/.cargo/bin")
            ]
        );
        let path =
            cargo_path(Some(path), Some("/opt/rust".as_ref()), Some("/user".into())).unwrap();
        assert!(std::env::split_paths(&path).any(|p| p == Path::new("/opt/rust/bin")));
        for unusable in ["", "rust"] {
            let path = cargo_path(
                Some("/bin".into()),
                Some(unusable.as_ref()),
                Some("/user".into()),
            );
            assert_eq!(path.unwrap(), "/bin:/user/.cargo/bin");
        }
        let path = cargo_path(
            Some("/user/.cargo/bin:/bin".into()),
            None,
            Some("/user".into()),
        )
        .unwrap();
        assert_eq!(std::env::split_paths(&path).count(), 2);
        assert!(cargo_path(None, None, Some("/user".into())).is_none());
        let path = cargo_path(None, Some("/opt/rust".as_ref()), Some("/user".into()));
        assert_eq!(path.unwrap(), "/usr/bin:/bin:/opt/rust/bin");
    }

    /// v2's `kimi_turn_gets_the_same_cargo_path_as_other_runtimes`, the Kimi case.
    #[test]
    fn kimi_turn_gets_the_same_cargo_path_as_other_runtimes() {
        let t = TurnInput {
            prompt: b"PROMPT",
            model: "kimi-code/k3.1-pro",
            effort: None,
            resume: None,
            cwd: Path::new("/x"),
            writable: &[],
        };
        let c = command(
            Path::new("kimi"),
            &t,
            &[
                ("PATH".into(), "/usr/bin:/bin".into()),
                ("HOME".into(), "/user".into()),
            ],
            None,
        );
        assert!(
            c.env
                .contains(&("PATH".into(), "/usr/bin:/bin:/user/.cargo/bin".into()))
        );
    }
}
