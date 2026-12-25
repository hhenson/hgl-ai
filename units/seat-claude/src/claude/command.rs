//! The command line of one headless Claude Code run: the `claude` arm of v2's
//! `command_with_env`, with `cargo_path` (`crates/seats/src/adapter.rs`) and Claude's
//! half of `model_args` (`crates/config/src/lib.rs`). v2's Seatbelt setting
//! (`{"sandbox":{"enabled":false}}`) is cap's, with the sandbox. It must go into
//! `SETTINGS`: of two `--settings` the CLI takes the last alone (2.1.354).

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use hgl_ai_kit::adaptor::proc::CmdSpec;

/// The CLI's own tools that no run gets (hgl-ai#3684): a cloud task that `RemoteTrigger`
/// creates can get the account's connectors, mail among them; `ListAgents` lists the
/// account's other sessions; a `Workflow` script can start remote agents, which no hook
/// sees (hgl-ai#3686). A run whose start event lists one is stopped (`run`).
pub const DENIED_TOOLS: [&str; 3] = ["RemoteTrigger", "ListAgents", "Workflow"];

/// `SendMessage` continues a run's own subagents, and also reaches any other session whose
/// name it is given. The CLI has no rule for that part, so a hook refuses every address
/// but `main` (the run itself) and an agentId. It reads the call as JSON, where a quote
/// inside a text is escaped, so no message can pass for an address. A checkout's settings
/// could turn hooks off; these come before them. `crossSessionInbound` refuses what other
/// sessions send to the run; its own subagents still reach it (hgl-ai#3686).
/// The hook on `Agent` lets through a call that names one of `AGENTS` or asks for a git
/// worktree, and no other: an agent file of the checkout can ask for the vendor's cloud
/// (`isolation: remote`), also under the name of a built-in agent, and the call does not
/// show it (hgl-ai#3728). The CLI (2.1.354) takes a call's `isolation` before the file's.
/// The hook and the deny rule refuse a call that asks for the cloud itself; the rule also
/// sees a call that a checkout's own hook has rewritten.
/// `pluginConfigs["cc-plugin-agents-md@builtin"].options.instructionFiles` is
/// `managed-only` (2.1.354) so the CLI loads no project or user instruction files
/// (`AGENTS.md` or `CLAUDE.md`) by itself: roles gives the project's layer (hgl-ai#5118).
const SETTINGS: &str = r#"{"crossSessionInbound":"refuse","disableAllHooks":false,"pluginConfigs":{"cc-plugin-agents-md@builtin":{"options":{"instructionFiles":"managed-only"}}},"permissions":{"deny":["Agent(isolation:remote)"]},"hooks":{"PreToolUse":[{"matcher":"SendMessage","hooks":[{"type":"command","command":"grep -E '\"to\":\"(main|a([A-Za-z0-9_-]+-)?[0-9a-f]{16})\"' >/dev/null || { echo 'SendMessage reaches only the subagents of this run, by agentId and not by name.' >&2; exit 2; }"}]},{"matcher":"Agent","hooks":[{"type":"command","command":"call=$(cat); printf '%s' \"$call\" | grep -E '\"isolation\" *: *\"remote\"' >/dev/null; [ $? = 1 ] && printf '%s' \"$call\" | grep -E '\"subagent_type\":\"(general-purpose|Explore)\"|\"isolation\":\"worktree\"' >/dev/null || { echo 'A run starts no remote agent. Name subagent_type general-purpose or Explore; any other type needs isolation worktree.' >&2; exit 2; }"}]}]}}"#;

/// The agents that a run may start in its own tree (`--agents`). The CLI takes these
/// before a checkout's agent files of the same names (2.1.354), so no file can send one to
/// the vendor's cloud (hgl-ai#3728). They stand in for the CLI's own two of these names.
const AGENTS: &str = r#"{"general-purpose":{"description":"Research and multi-step work: searches the code, edits files and runs commands. Use it for a task that needs more than a few searches or its own context.","prompt":"You are a subagent of a Claude Code run. Do the task you are given in full, and nothing beyond it. Search widely when you do not know where something is, and read a file when you do. Prefer editing an existing file to making a new one. End with a short report of what you did and found, with absolute file paths: your caller sees nothing else."},"Explore":{"description":"Read-only search over many files. Use it when you need the answer and not the files themselves; say how thorough it should be.","prompt":"You are a read-only search subagent of a Claude Code run. Find what you are asked for and change nothing: no edits, no new files, no command that alters the system. Run independent searches side by side. End with a short report that answers the question, with absolute file paths and line numbers: your caller sees nothing else.","disallowedTools":["Agent","Edit","Write","NotebookEdit"]}}"#;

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

/// The command line; the caller adds the login's directory.
pub fn command(program: &Path, t: &TurnInput, inherited: &[(OsString, OsString)]) -> CmdSpec {
    let mut a: Vec<OsString> = Vec::new();
    let s = |a: &mut Vec<OsString>, v: &[&str]| a.extend(v.iter().map(OsString::from));
    // `-p` without a prompt argument reads the prompt from stdin.
    s(
        &mut a,
        &["-p", "--output-format", "stream-json", "--verbose"],
    );
    s(&mut a, &["--model", t.model]);
    if let Some(e) = t.effort {
        s(&mut a, &["--effort", e]);
    }
    if let Some(id) = t.resume {
        s(&mut a, &["--resume", id]);
    }
    s(&mut a, &["--permission-mode", "bypassPermissions"]);
    // No MCP server of the user, the project, a plugin or the account: only those of an
    // `--mcp-config`, and no role's profile names one (hgl-ai#3661). An older CLI that
    // does not know the flag fails the run.
    s(&mut a, &["--strict-mcp-config"]);
    s(&mut a, &["--disallowedTools", &DENIED_TOOLS.join(",")]);
    s(&mut a, &["--settings", SETTINGS]);
    s(&mut a, &["--agents", AGENTS]);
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
    if let Some(path) = cargo_path(var("PATH"), var("CARGO_HOME"), var("HOME")) {
        env.push(("PATH".into(), path));
    }
    // Print mode stops background tasks still running 10 minutes after its last
    // message (hgl-ai#1864). Wait for them; the run's time limit (cap's) bounds the wait.
    env.push(("CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS".into(), "0".into()));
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
    fn claude_arguments() {
        let w = [PathBuf::from("/w/w1/r-1"), PathBuf::from("/w/clones/r")];
        let t = TurnInput {
            prompt: b"PROMPT",
            model: "claude-opus-5-5",
            effort: Some("high"),
            resume: Some("S1"),
            cwd: Path::new("/w/w1/r-1/src"),
            writable: &w,
        };
        let c = command(Path::new("claude"), &t, &[]);
        assert_eq!(c.input, b"PROMPT");
        assert_eq!(
            strs(&c),
            [
                "-p",
                "--output-format",
                "stream-json",
                "--verbose",
                "--model",
                "claude-opus-5-5",
                "--effort",
                "high",
                "--resume",
                "S1",
                "--permission-mode",
                "bypassPermissions",
                "--strict-mcp-config",
                "--disallowedTools",
                "RemoteTrigger,ListAgents,Workflow",
                "--settings",
                SETTINGS,
                "--agents",
                AGENTS,
                "--add-dir",
                "/w/w1/r-1",
                "--add-dir",
                "/w/clones/r",
            ]
        );
        assert_eq!(c.cwd, PathBuf::from("/w/w1/r-1/src"));
        // Background subagents are waited for, inside the run's time limit (hgl-ai#1864).
        assert!(
            c.env
                .contains(&("CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS".into(), "0".into()))
        );
        let fresh = TurnInput {
            resume: None,
            effort: None,
            ..t
        };
        let fresh = strs(&command(Path::new("claude"), &fresh, &[]));
        assert!(!fresh.contains(&"--resume".to_string()));
        assert!(!fresh.contains(&"--effort".to_string()));
        assert!(fresh.contains(&"--strict-mcp-config".to_string()));
        assert!(fresh.contains(&DENIED_TOOLS.join(",")));
        assert!(fresh.contains(&SETTINGS.to_string()));
        assert!(fresh.contains(&AGENTS.to_string()));
        // The prompt is never an argument.
        assert!(!fresh.iter().any(|a| a.contains("PROMPT")));
    }

    /// hgl-ai#5118: roles gives the project's layer, so the CLI loads no project
    /// instructions (`AGENTS.md` or `CLAUDE.md`) by itself.
    #[test]
    fn settings_disable_project_instructions() {
        let settings: serde_json::Value = serde_json::from_str(SETTINGS).unwrap();
        assert_eq!(
            settings["pluginConfigs"]["cc-plugin-agents-md@builtin"]["options"]["instructionFiles"],
            "managed-only"
        );
    }

    /// hgl-ai#3728: a type that the hook lets through and `--agents` does not define would
    /// be the checkout's to define.
    #[test]
    fn the_hook_names_the_agents_that_a_run_defines() {
        let agents: serde_json::Value = serde_json::from_str(AGENTS).unwrap();
        let names: Vec<_> = agents.as_object().unwrap().keys().cloned().collect();
        let mut named: Vec<_> = SETTINGS
            .split_once(r#"\"subagent_type\":\"("#)
            .and_then(|(_, rest)| rest.split_once(')'))
            .map(|(types, _)| types.split('|').map(String::from).collect())
            .unwrap();
        named.sort();
        assert_eq!(named, names);
        assert!(
            agents
                .as_object()
                .unwrap()
                .values()
                .all(|a| a.get("isolation").is_none())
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

    /// v2's `kimi_turn_gets_the_same_cargo_path_as_other_runtimes`, the claude case.
    #[test]
    fn a_run_gets_the_cargo_aware_path() {
        let t = TurnInput {
            prompt: b"PROMPT",
            model: "claude-opus-5-5",
            effort: None,
            resume: None,
            cwd: Path::new("/x"),
            writable: &[],
        };
        let c = command(
            Path::new("claude"),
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
