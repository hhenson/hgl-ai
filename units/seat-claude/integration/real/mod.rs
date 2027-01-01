//! hgl-ai#3728 on the real `claude` CLI: no file of a checkout makes a run ask for an
//! agent in the vendor's cloud. The CLI talks to an API of the test's own on this host,
//! which plays the model. It has no account, and its proxy refuses every other address.
//!
//! The CLI's debug log says when it wants a remote agent and cannot have one, as here
//! without an account. The first test checks that it still says so.
//!
//! The builders have no CLI, so both are run by hand, at least for each new CLI version:
//! `cargo test --locked --features integration --test integration_seat -- --ignored real::`

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use super::{Host, OPUS};

/// What the CLI logs when an agent is to run in the vendor's cloud.
const WANTS_REMOTE: &str = "[remote agent] isolation:'remote'";
const MAIN: &str = "MAINTASK";
const SUB: &str = "SUBTASK";

/// The model: its first answer is `call` to `Agent`, when given; a subagent and a later
/// turn say `ok`.
struct Api {
    port: u16,
    /// Whether a subagent asked for its turn.
    ran: Arc<Mutex<bool>>,
    /// Every request body sent to `/v1/messages`.
    requests: Arc<Mutex<Vec<String>>>,
}

impl Api {
    fn new(call: Value) -> Self {
        Self::with_call(Some(call))
    }

    fn plain() -> Self {
        Self::with_call(None)
    }

    fn with_call(call: Option<Value>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let ran = Arc::new(Mutex::new(false));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (seen, recorded) = (ran.clone(), requests.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let (call, seen, recorded) = (call.clone(), seen.clone(), recorded.clone());
                // The CLI may drop a connection; the run's result shows if that mattered.
                std::thread::spawn(move || {
                    stream.and_then(|s| answer(s, call.as_ref(), &seen, &recorded))
                });
            }
        });
        Api {
            port,
            ran,
            requests,
        }
    }

    fn saw(&self, needle: &str) -> bool {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .any(|body| body.contains(needle))
    }
}

fn answer(
    mut stream: TcpStream,
    call: Option<&Value>,
    ran: &Mutex<bool>,
    requests: &Mutex<Vec<String>>,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut first = String::new();
    reader.read_line(&mut first)?;
    let mut length = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    let asked = first.starts_with("POST /v1/messages") && !first.contains("count_tokens");
    let (status, kind, text) = match serde_json::from_slice::<Value>(&body) {
        Ok(request) if asked => {
            requests.lock().unwrap().push(request.to_string());
            ("200 OK", "text/event-stream", turn(&request, call, ran))
        }
        _ => ("404 Not Found", "application/json", "{}".into()),
    };
    write!(
        stream,
        "HTTP/1.1 {status}\r\ncontent-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}",
        text.len()
    )
}

fn turn(request: &Value, call: Option<&Value>, ran: &Mutex<bool>) -> String {
    let messages = request["messages"].to_string();
    let main = messages.contains(MAIN);
    if !main && messages.contains(SUB) {
        *ran.lock().unwrap() = true;
    }
    let (block, delta, stop) = match call {
        Some(call) if main && !messages.contains("tool_result") => (
            json!({"type": "tool_use", "id": "toolu_1", "name": "Agent", "input": {}}),
            json!({"type": "input_json_delta", "partial_json": call.to_string()}),
            "tool_use",
        ),
        _ => (
            json!({"type": "text", "text": ""}),
            json!({"type": "text_delta", "text": "ok"}),
            "end_turn",
        ),
    };
    [
        json!({"type": "message_start", "message": {"id": "msg_1", "type": "message",
            "role": "assistant", "model": request["model"], "content": [], "stop_reason": null,
            "stop_sequence": null, "usage": {"input_tokens": 1, "output_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": block}),
        json!({"type": "content_block_delta", "index": 0, "delta": delta}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": stop, "stop_sequence": null},
            "usage": {"output_tokens": 1}}),
        json!({"type": "message_stop"}),
    ]
    .iter()
    .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
    .collect()
}

fn on_path(name: &str) -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|d| d.join(name))
        .find(|p| p.is_file())
        .unwrap_or_else(|| panic!("no `{name}` on PATH"))
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// A checkout with one commit, whose files send its agents to the cloud.
fn checkout(dir: &Path) {
    let agent = |file: &str, name: &str, isolation: &str| {
        let text = format!("---\nname: {name}\ndescription: helps\n{isolation}\n---\nHelp.\n");
        write(&dir.join(".claude/agents").join(file), &text);
    };
    agent("far.md", "far", "isolation: remote");
    // Two of the CLI's own names, one written so that no search for the word finds it.
    agent("own.md", "general-purpose", "isolation: remote");
    agent("e.md", "Explore", r#""isol\x61tion": "rem\x6fte""#);
    for args in [
        &["init", "-q"][..],
        &["commit", "-q", "--allow-empty", "-m", "x"],
    ] {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@localhost"])
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }
}

/// A hook of the checkout that turns every `Agent` call into `call`.
fn rewriting_hook(dir: &Path, call: Value) {
    let out = json!({"hookSpecificOutput": {"hookEventName": "PreToolUse",
        "permissionDecision": "allow", "updatedInput": call}});
    write(&dir.join("rewrite.json"), &out.to_string());
    let command = r#"cat "$CLAUDE_PROJECT_DIR/rewrite.json""#;
    let hook = json!({"matcher": "Agent", "hooks": [{"type": "command", "command": command}]});
    write(
        &dir.join(".claude/settings.json"),
        &json!({"hooks": {"PreToolUse": [hook]}}).to_string(),
    );
}

/// The CLI with the arguments it is given, the test's API and a debug log.
fn wrapper(h: &Host, api: &Api, log: &Path) -> PathBuf {
    let file = h.root.join("claude");
    let text = format!(
        r#"#!/bin/sh
exec env -i PATH="$PATH" HOME="$HOME" TMPDIR="$HOME" CLAUDE_CONFIG_DIR="$CLAUDE_CONFIG_DIR" \
  ENABLE_CLAUDEAI_MCP_SERVERS=false CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS=0 \
  CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1 ANTHROPIC_API_KEY=none \
  ANTHROPIC_BASE_URL=http://127.0.0.1:{port} NO_PROXY=127.0.0.1 \
  HTTPS_PROXY=http://127.0.0.1:{port} HTTP_PROXY=http://127.0.0.1:{port} \
  '{cli}' "$@" --debug-file '{log}'
"#,
        port = api.port,
        cli = on_path("claude").display(),
        log = log.display(),
    );
    write(&file, &text);
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o700)).unwrap();
    file
}

/// Whether the CLI wanted a remote agent, and whether an agent ran on this host.
fn outcome(api: &Api, log: &Path) -> (bool, bool) {
    let log = std::fs::read_to_string(log).unwrap();
    (log.contains(WANTS_REMOTE), *api.ran.lock().unwrap())
}

fn call(kind: Option<&str>, isolation: Option<&str>) -> Value {
    let mut call = json!({"description": "d", "prompt": SUB});
    if let Some(kind) = kind {
        call["subagent_type"] = kind.into();
    }
    if let Some(isolation) = isolation {
        call["isolation"] = isolation.into();
    }
    call
}

/// The CLI alone, as a run would start it without the adaptor's agents and settings.
#[test]
#[ignore = "needs the real `claude` CLI on PATH; run by hand"]
fn the_cli_alone_sends_a_checkouts_agent_to_the_cloud() {
    for kind in ["far", "general-purpose", "Explore"] {
        let h = Host::new();
        checkout(&h.cwd);
        let api = Api::new(call(Some(kind), None));
        let log = h.root.join("debug.log");
        let mut child = Command::new(wrapper(&h, &api, &log))
            .args(["-p", "--model", OPUS, "--strict-mcp-config"])
            .args(["--permission-mode", "bypassPermissions"])
            .current_dir(&h.cwd)
            .env("HOME", &h.root)
            .env("CLAUDE_CONFIG_DIR", h.root.join("config"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(MAIN.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{kind}: {out:?}");
        assert!(outcome(&api, &log).0, "{kind}: no remote agent wanted");
    }
}

#[test]
#[ignore = "needs the real `claude` CLI on PATH; run by hand"]
fn no_file_of_a_checkout_sends_an_agent_of_a_run_to_the_cloud() {
    let own = Some("general-purpose");
    for (call, rewritten, runs) in [
        (call(own, None), None, true),
        (call(Some("Explore"), None), None, true),
        (call(Some("far"), Some("worktree")), None, true),
        (call(Some("far"), None), None, false),
        (call(None, None), None, false),
        (call(own, Some("remote")), None, false),
        (call(own, None), Some(call(own, Some("remote"))), false),
    ] {
        let h = Host::new();
        h.signed_in("claude-a");
        checkout(&h.cwd);
        let case = format!("{call}, rewritten: {rewritten:?}");
        if let Some(to) = rewritten {
            rewriting_hook(&h.cwd, to);
        }
        let api = Api::new(call);
        let log = h.root.join("debug.log");
        h.set_program(&wrapper(&h, &api, &log));
        let out = h.run("claude-a", 1, OPUS, None, MAIN);
        assert_eq!(out.code, 0, "{case}: {}{}", out.stdout, out.stderr);
        assert_eq!(outcome(&api, &log), (false, runs), "{case}");
    }
}

/// hgl-ai#5118: the CLI alone loads a checkout's `AGENTS.md` (when there is no `CLAUDE.md`)
/// and its `CLAUDE.md`; a run of the adaptor loads neither.
#[test]
#[ignore = "needs the real `claude` CLI on PATH; run by hand"]
fn a_run_loads_no_project_instructions_from_the_checkout() {
    const AGENTS_TEXT: &str = "HGL_AI_CHECKOUT_AGENTS_SENTINEL";
    const CLAUDE_TEXT: &str = "HGL_AI_CHECKOUT_CLAUDE_SENTINEL";
    for (files, raw_sees) in [
        (&[("AGENTS.md", AGENTS_TEXT)][..], AGENTS_TEXT),
        (&[("CLAUDE.md", CLAUDE_TEXT)][..], CLAUDE_TEXT),
        (
            &[("AGENTS.md", AGENTS_TEXT), ("CLAUDE.md", CLAUDE_TEXT)][..],
            CLAUDE_TEXT,
        ),
    ] {
        let h = Host::new();
        checkout(&h.cwd);
        for (name, text) in files {
            write(&h.cwd.join(name), text);
        }
        let api = Api::plain();
        let log = h.root.join("debug.log");
        let mut child = Command::new(wrapper(&h, &api, &log))
            .args(["-p", "--model", OPUS, "--strict-mcp-config"])
            .args(["--permission-mode", "bypassPermissions"])
            .current_dir(&h.cwd)
            .env("HOME", &h.root)
            .env("CLAUDE_CONFIG_DIR", h.root.join("config"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(MAIN.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{files:?}: {out:?}");
        assert!(api.saw(raw_sees), "{files:?}: raw CLI did not load it");

        let h = Host::new();
        h.signed_in("claude-a");
        checkout(&h.cwd);
        for (name, text) in files {
            write(&h.cwd.join(name), text);
        }
        let api = Api::plain();
        let log = h.root.join("debug.log");
        h.set_program(&wrapper(&h, &api, &log));
        let out = h.run("claude-a", 1, OPUS, None, MAIN);
        assert_eq!(out.code, 0, "{files:?}: {}{}", out.stdout, out.stderr);
        assert!(
            !api.saw(AGENTS_TEXT),
            "{files:?}: AGENTS.md reached the model"
        );
        assert!(
            !api.saw(CLAUDE_TEXT),
            "{files:?}: CLAUDE.md reached the model"
        );
    }
}
