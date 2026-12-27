//! Agy's arm of v2 command_with_env, and config's model_args.
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use hgl_ai_kit::adaptor::proc::CmdSpec;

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

/// Query the enclosing profile as in cap's seatbelt/probe.rs. Only a
/// positive answer warrants v2's override for a nested vendor sandbox.
#[cfg(target_os = "macos")]
pub fn seatbelt() -> bool {
    #[link(name = "sandbox")]
    unsafe extern "C" {
        fn sandbox_check(
            pid: libc::pid_t,
            op: *const libc::c_char,
            kind: libc::c_int,
            ...
        ) -> libc::c_int;
    }
    // SAFETY: null operation, no filter, our own PID.
    unsafe { sandbox_check(libc::getpid(), std::ptr::null(), 0) == 1 }
}

#[cfg(not(target_os = "macos"))]
pub fn seatbelt() -> bool {
    false
}

/// The command line; the caller adds the login's directory. `cargo_home` is the
/// host's `CARGO_HOME`, for its binaries alone: `inherited` leaves it out (#2802).
pub fn command(
    program: &Path,
    t: &TurnInput,
    inherited: &[(OsString, OsString)],
    cargo_home: Option<&OsStr>,
) -> CmdSpec {
    command_with_policy(program, t, inherited, cargo_home, seatbelt())
}

fn command_with_policy(
    program: &Path,
    t: &TurnInput,
    inherited: &[(OsString, OsString)],
    cargo_home: Option<&OsStr>,
    confined: bool,
) -> CmdSpec {
    // Checked on agy 1.6.4 (1.5.x not checked): the CLI loads the checkout's AGENTS.md
    // on its own and has no flag, setting or env var to turn that off without replacing
    // the default agent (#5119).
    let mut a: Vec<OsString> = Vec::new();
    let s = |a: &mut Vec<OsString>, v: &[&str]| a.extend(v.iter().map(OsString::from));
    s(
        &mut a,
        &[
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
        ],
    );
    s(&mut a, &["--model", &agy_model(t.model, t.effort)]);
    if let Some(e) = t.effort {
        s(&mut a, &["--effort", e]);
    }
    if let Some(id) = t.resume {
        s(&mut a, &["--conversation", id]);
    }
    a.push("--dangerously-skip-permissions".into());
    if confined {
        a.push("--sandbox=false".into());
    }
    for d in t.writable {
        a.push("--add-dir".into());
        a.push(d.into());
    }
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

    CmdSpec {
        program: program.to_path_buf(),
        args: a,
        env,
        cwd: t.cwd.to_path_buf(),
        input: agy_input(&String::from_utf8_lossy(t.prompt)),
    }
}

pub const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
/// Antigravity names a model with its effort: `SLUG-EFFORT`, unless the slug has one.
pub fn agy_model(model: &str, effort: Option<&str>) -> String {
    match effort {
        Some(e) if !EFFORTS.iter().any(|x| model.ends_with(&format!("-{x}"))) => {
            format!("{model}-{e}")
        }
        _ => model.to_string(),
    }
}

/// agy's `stream-json` input: one user message holding the prompt, on one line.
fn agy_input(prompt: &str) -> Vec<u8> {
    let msg = serde_json::json!({
        "event": "user",
        "message": {"role": "user", "content": prompt},
    });
    let mut line = msg.to_string().into_bytes();
    line.push(b'\n');
    line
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
    fn agy_arguments() {
        let w = [PathBuf::from("/w/w1/r-1")];
        let t = TurnInput {
            prompt: "PROMPT line 1\n\"quoted\" \\ é\n".as_bytes(),
            model: "gemini-4-carbon",
            effort: Some("high"),
            resume: Some("C1"),
            cwd: Path::new("/x"),
            writable: &w,
        };
        let c = command_with_policy(Path::new("agy"), &t, &[], None, false);
        let confined = command_with_policy(Path::new("agy"), &t, &[], None, true);
        let mut expected = strs(&c);
        expected.insert(11, "--sandbox=false".into());
        assert_eq!(strs(&confined), expected);
        let line = std::str::from_utf8(&c.input).unwrap();
        assert!(line.ends_with('\n') && line.lines().count() == 1);
        let v: serde_json::Value = serde_json::from_str(line).unwrap();
        assert_eq!(v["event"], "user");
        assert_eq!(
            v["message"]["content"].as_str().unwrap().as_bytes(),
            t.prompt
        );
        assert_eq!(
            strs(&c),
            [
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--model",
                "gemini-4-carbon-high",
                "--effort",
                "high",
                "--conversation",
                "C1",
                "--dangerously-skip-permissions",
                "--add-dir",
                "/w/w1/r-1",
            ]
        );

        let t = TurnInput {
            model: "claude-opus-5-5-high",
            effort: None,
            resume: None,
            ..t
        };
        let a = strs(&command(Path::new("agy"), &t, &[], None));
        assert_eq!(a[4..6], ["--model", "claude-opus-5-5-high"]);
        assert_eq!(agy_model(t.model, Some("high")), t.model);
        assert!(!a.iter().any(|x| x.contains("PROMPT")));
        assert!(!a.contains(&"--effort".to_string()));
        assert!(super::super::UNATTENDED.contains(&("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1")));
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

    /// v2's `kimi_turn_gets_the_same_cargo_path_as_other_runtimes`, the agy case.
    #[test]
    fn a_run_gets_the_cargo_aware_path() {
        let t = TurnInput {
            prompt: b"PROMPT",
            model: "gemini-4-neon",
            effort: None,
            resume: None,
            cwd: Path::new("/x"),
            writable: &[],
        };
        let c = command(
            Path::new("agy"),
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
