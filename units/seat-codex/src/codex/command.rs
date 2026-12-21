//! Codex arm of v2 command_with_env, model_args and the named permission profile.
//! The outer sandbox belongs to cap. Never request a bypass here.

use std::ffi::OsString;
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
    pub capture: bool,
    /// Writable beyond `cwd`: the task directory and the shared clone (worktree metadata).
    pub writable: &'a [PathBuf],
}

/// The command line; the caller adds the login's directory.
pub fn command(program: &Path, t: &TurnInput, inherited: &[(OsString, OsString)]) -> CmdSpec {
    let mut a: Vec<OsString> = Vec::new();
    let s = |a: &mut Vec<OsString>, v: &[&str]| a.extend(v.iter().map(OsString::from));
    s(&mut a, &["exec"]);
    if t.resume.is_some() {
        s(&mut a, &["resume"]);
    }
    // `--strict-config`: a CLI that does not know `default_permissions` or
    // `permissions` (no profiles) fails the turn instead of ignoring them and
    // running read-only, without network (hgl-ai#59). `doctor` probes both.
    s(&mut a, &["--json", "--strict-config"]);
    s(&mut a, &["-m", t.model]);
    s(&mut a, &["-c", super::FILE_STORE]);
    if let Some(e) = t.effort {
        s(&mut a, &["-c", &format!("model_reasoning_effort={e}")]);
    }
    if t.capture {
        // Ask for the reasoning summary the turn record keeps (hgl-ai#728);
        // without it the stream may carry a reasoning item with no summary text.
        // Seats outside the capture scope keep their configured setting.
        s(&mut a, &["-c", "model_reasoning_summary=concise"]);
    }
    for c in codex_profile(t.writable) {
        s(&mut a, &["-c", &c]);
    }
    s(&mut a, &["--skip-git-repo-check"]);
    // `exec resume` takes no `-C`; the cwd is the process's.
    match t.resume {
        Some(id) => s(&mut a, &[id]),
        None => {
            a.push("-C".into());
            a.push(t.cwd.into());
        }
    }
    a.push("-".into());
    let var = |key: &str| {
        inherited
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
    };
    let mut env = inherited.to_vec();
    if let Some(path) = cargo_path(var("PATH"), var("CARGO_HOME"), var("HOME")) {
        env.push(("PATH".into(), path));
    }
    CmdSpec {
        program: program.to_path_buf(),
        args: a,
        env,
        cwd: t.cwd.to_path_buf(),
        input: t.prompt.to_vec(),
    }
}

// Supply Cargo before the runtime starts so tool shells can inherit it without
// relying on a login profile. Keep the service's tool search order.
fn cargo_path(
    path: Option<OsString>,
    cargo_home: Option<OsString>,
    home: Option<OsString>,
) -> Option<OsString> {
    let path = path?;
    let cargo = cargo_home
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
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

/// The Codex permission profile a turn runs under ([`codex_profile`]).
pub const CODEX_PROFILE: &str = "hgl_task";

/// The `-c` overrides that select [`CODEX_PROFILE`]: the whole disk readable, `writable`
/// (the task directory and the clone) writable, and the network on.
///
/// A named profile, not `sandbox_mode = "workspace-write"` with
/// `sandbox_workspace_write.writable_roots`: that legacy policy makes the `.git` of every
/// writable root read-only and, where `.git` is a `gitdir:` pointer (a worktree), its target
/// too. A task's `src/.git` points into the clone's `worktrees/`, so `index.lock` could not
/// be created even with the clone writable (hgl-ai#29, codex-cli 0.172.0). A profile's
/// paths are taken as given. `exec resume` honours it too, also for a session started
/// under the legacy policy. Shared by the bridge's turns and `doctor`'s probe of them.
pub fn codex_profile(writable: &[PathBuf]) -> Vec<String> {
    let mut fs = vec![format!("{}=\"read\"", toml_str(":root"))];
    fs.extend(
        writable
            .iter()
            .map(|p| format!("{}=\"write\"", toml_str(&p.to_string_lossy()))),
    );
    vec![
        format!("default_permissions={}", toml_str(CODEX_PROFILE)),
        format!(
            "permissions.{CODEX_PROFILE}.filesystem={{{}}}",
            fs.join(",")
        ),
        format!("permissions.{CODEX_PROFILE}.network.enabled=true"),
    ]
}

/// A TOML basic string.
fn toml_str(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\t' => o.push_str("\\t"),
            '\r' => o.push_str("\\r"),
            c if c.is_control() => o.push_str(&format!("\\u{:04X}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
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
    fn codex_arguments() {
        let w = [PathBuf::from("/w/w1/r-1"), PathBuf::from("/w/clones/r")];
        let t = TurnInput {
            prompt: b"PROMPT",
            model: "gpt-6.1-sol",
            effort: Some("high"),
            resume: None,
            cwd: Path::new("/w/w1/r-1/src"),
            writable: &w,
            capture: true,
        };
        let profile = [
            "-c",
            "default_permissions=\"hgl_task\"",
            "-c",
            "permissions.hgl_task.filesystem={\":root\"=\"read\",\"/w/w1/r-1\"=\"write\",\"/w/clones/r\"=\"write\"}",
            "-c",
            "permissions.hgl_task.network.enabled=true",
        ];
        let c = command(Path::new("codex"), &t, &[]);
        assert_eq!(c.input, b"PROMPT");
        let fresh = strs(&c);
        let want: Vec<&str> = [
            "exec",
            "--json",
            "--strict-config",
            "-m",
            "gpt-6.1-sol",
            "-c",
            r#"cli_auth_credentials_store="file""#,
            "-c",
            "model_reasoning_effort=high",
            "-c",
            "model_reasoning_summary=concise",
        ]
        .into_iter()
        .chain(profile)
        .chain(["--skip-git-repo-check", "-C", "/w/w1/r-1/src", "-"])
        .collect();
        assert_eq!(fresh, want);
        let r = TurnInput {
            resume: Some("T1"),
            effort: None,
            ..t
        };
        let want: Vec<&str> = [
            "exec",
            "resume",
            "--json",
            "--strict-config",
            "-m",
            "gpt-6.1-sol",
            "-c",
            r#"cli_auth_credentials_store="file""#,
            "-c",
            "model_reasoning_summary=concise",
        ]
        .into_iter()
        .chain(profile)
        .chain(["--skip-git-repo-check", "T1", "-"])
        .collect();
        let resumed = strs(&command(Path::new("codex"), &r, &[]));
        assert_eq!(resumed, want);
        // The legacy policy protects a worktree's gitdir (hgl-ai#29); it must not come back.
        for a in fresh.iter().chain(&resumed) {
            assert!(
                !a.contains("sandbox") && !a.contains("writable_roots"),
                "{a}"
            );
        }
    }

    /// hgl-ai#728 r6: the concise-summary override belongs to captured turns only. A
    /// seat outside `[turns]` keeps its configured setting on fresh and resumed commands.
    #[test]
    fn codex_reasoning_summary_is_only_requested_for_captured_turns() {
        let w = [PathBuf::from("/w/w1/r-1")];
        let captured = TurnInput {
            prompt: b"PROMPT",
            model: "gpt-6.1-sol",
            effort: Some("high"),
            resume: None,
            cwd: Path::new("/x"),
            writable: &w,
            capture: true,
        };
        let args = strs(&command(Path::new("codex"), &captured, &[]));
        assert!(
            args.windows(2)
                .any(|w| w[0] == "-c" && w[1] == "model_reasoning_summary=concise"),
            "{args:?}"
        );
        for resume in [None, Some("T1")] {
            let plain = TurnInput {
                resume,
                capture: false,
                ..captured.clone()
            };
            let args = strs(&command(Path::new("codex"), &plain, &[]));
            assert!(
                !args.iter().any(|a| a.contains("model_reasoning_summary")),
                "{resume:?}: {args:?}"
            );
        }
    }

    #[test]
    fn codex_profile_quotes_paths() {
        let w = [PathBuf::from("/a b/\"q\"\\x")];
        assert_eq!(
            codex_profile(&w)[1],
            r#"permissions.hgl_task.filesystem={":root"="read","/a b/\"q\"\\x"="write"}"#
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
        let path = cargo_path(Some(path), Some("/opt/rust".into()), Some("/user".into())).unwrap();
        assert!(std::env::split_paths(&path).any(|p| p == Path::new("/opt/rust/bin")));
        let path = cargo_path(
            Some("/user/.cargo/bin:/bin".into()),
            None,
            Some("/user".into()),
        )
        .unwrap();
        assert_eq!(std::env::split_paths(&path).count(), 2);
        assert!(cargo_path(None, None, Some("/user".into())).is_none());
    }

    /// v2's `kimi_turn_gets_the_same_cargo_path_as_other_runtimes`, the codex case.
    #[test]
    fn a_run_gets_the_cargo_aware_path() {
        let t = TurnInput {
            prompt: b"PROMPT",
            model: "gpt-5",
            effort: None,
            resume: None,
            cwd: Path::new("/x"),
            writable: &[],
            capture: false,
        };
        let c = command(
            Path::new("codex"),
            &t,
            &[
                ("PATH".into(), "/usr/bin:/bin".into()),
                ("HOME".into(), "/user".into()),
            ],
        );
        assert!(
            c.env
                .contains(&("PATH".into(), "/usr/bin:/bin:/user/.cargo/bin".into()))
        );
    }
}
