//! Codex arm of v2 command_with_env and model_args, as v2 runs it under an outer sandbox.
//! cap confines the run and names what it may write. Codex's own sandbox cannot start
//! there, so every command would fail (hgl-ai#3018).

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
}

/// For every start of the CLI that could load them: not the account's apps, mail among
/// them, nor a plugin's MCP servers (hgl-ai#3661, hgl-ai#3687).
pub(super) const NO_APPS: &[&str] = &["--disable", "apps", "--disable", "plugins"];
/// With [`NO_APPS`], a run has no MCP server but the CLI's own: none of the binding's
/// `config.toml` either. That file also holds the trust without which a project's servers
/// do not start. `app-server` does not take this flag.
const NO_USER_CONFIG: &str = "--ignore-user-config";
/// The role gives `AGENTS.md` as the project's layer, so the CLI does not load the
/// working directory's again (hgl-ai#5112).
const NO_PROJECT_DOC: &str = "project_doc_max_bytes=0";

/// The command line; the caller adds the login's directory.
pub fn command(program: &Path, t: &TurnInput, inherited: &[(OsString, OsString)]) -> CmdSpec {
    let mut a: Vec<OsString> = Vec::new();
    let s = |a: &mut Vec<OsString>, v: &[&str]| a.extend(v.iter().map(OsString::from));
    s(&mut a, &["exec"]);
    if t.resume.is_some() {
        s(&mut a, &["resume"]);
    }
    // `--strict-config`: a CLI that does not know a setting below fails the turn
    // instead of ignoring it.
    s(&mut a, &["--json", "--strict-config"]);
    s(&mut a, NO_APPS);
    s(&mut a, &[NO_USER_CONFIG]);
    s(&mut a, &["-m", t.model]);
    s(&mut a, &["-c", super::FILE_STORE]);
    s(&mut a, &["-c", NO_PROJECT_DOC]);
    // Keep login profiles such as macOS's path_helper from reordering the seat's PATH.
    s(&mut a, &["-c", "allow_login_shell=false"]);
    if let Some(e) = t.effort {
        s(&mut a, &["-c", &format!("model_reasoning_effort={e}")]);
    }
    if t.capture {
        // Ask for the reasoning summary the turn record keeps (hgl-ai#728);
        // without it the stream may carry a reasoning item with no summary text.
        // Seats outside the capture scope keep their configured setting.
        s(&mut a, &["-c", "model_reasoning_summary=concise"]);
    }
    // Also turns approvals off: an unattended run has nobody to answer one.
    s(&mut a, &["--dangerously-bypass-approvals-and-sandbox"]);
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
        let t = TurnInput {
            prompt: b"PROMPT",
            model: "gpt-6.1-sol",
            effort: Some("high"),
            resume: None,
            cwd: Path::new("/w/w1/r-1/src"),
            capture: true,
        };
        let c = command(Path::new("codex"), &t, &[]);
        assert_eq!(c.input, b"PROMPT");
        let fresh = strs(&c);
        let want = [
            "exec",
            "--json",
            "--strict-config",
            "--disable",
            "apps",
            "--disable",
            "plugins",
            "--ignore-user-config",
            "-m",
            "gpt-6.1-sol",
            "-c",
            r#"cli_auth_credentials_store="file""#,
            "-c",
            "project_doc_max_bytes=0",
            "-c",
            "allow_login_shell=false",
            "-c",
            "model_reasoning_effort=high",
            "-c",
            "model_reasoning_summary=concise",
            "--dangerously-bypass-approvals-and-sandbox",
            "--skip-git-repo-check",
            "-C",
            "/w/w1/r-1/src",
            "-",
        ];
        assert_eq!(fresh, want);
        let r = TurnInput {
            resume: Some("T1"),
            effort: None,
            ..t
        };
        let want = [
            "exec",
            "resume",
            "--json",
            "--strict-config",
            "--disable",
            "apps",
            "--disable",
            "plugins",
            "--ignore-user-config",
            "-m",
            "gpt-6.1-sol",
            "-c",
            r#"cli_auth_credentials_store="file""#,
            "-c",
            "project_doc_max_bytes=0",
            "-c",
            "allow_login_shell=false",
            "-c",
            "model_reasoning_summary=concise",
            "--dangerously-bypass-approvals-and-sandbox",
            "--skip-git-repo-check",
            "T1",
            "-",
        ];
        let resumed = strs(&command(Path::new("codex"), &r, &[]));
        assert_eq!(resumed, want);
        // An inner sandbox cannot start under cap, so no part of one is configured.
        for a in fresh.iter().chain(&resumed) {
            assert!(
                !a.contains("permissions") && !a.contains("sandbox_") && !a.contains("writable"),
                "{a}"
            );
        }
    }

    /// hgl-ai#728 r6: the concise-summary override belongs to captured turns only. A
    /// seat outside `[turns]` keeps its configured setting on fresh and resumed commands.
    #[test]
    fn codex_reasoning_summary_is_only_requested_for_captured_turns() {
        let captured = TurnInput {
            prompt: b"PROMPT",
            model: "gpt-6.1-sol",
            effort: Some("high"),
            resume: None,
            cwd: Path::new("/x"),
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
