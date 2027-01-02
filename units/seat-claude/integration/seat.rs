//! The integration tier: the built `seat-claude`, with the stand-in of the `claude`
//! CLI (`tests/stand-in/claude`). `real` alone starts the real CLI, by hand, against an
//! API of its own. No test signs in or reads a login of the fleet. Each waits on the program's exit,
//! never on time.
#![cfg(feature = "integration")]

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use hgl_ai_kit::testing::player::Contracts;
use serde_json::{Value, json};

#[path = "examples/mod.rs"]
mod examples;
#[path = "real/mod.rs"]
mod real;
#[path = "renewal/mod.rs"]
mod renewal;
#[path = "../tests/support/mod.rs"]
mod support;

const OPUS: &str = "claude-opus-5-5";
const SONNET: &str = "claude-sonnet-5-5";

struct Host {
    _dir: tempfile::TempDir,
    data: Arc<support::Data>,
    root: PathBuf,
    host_file: PathBuf,
    cwd: PathBuf,
    /// The Seatbelt profile around the program, where a test of macOS sets one.
    within: Option<String>,
}

/// What one call of the program gave.
struct Out {
    code: i32,
    lines: Vec<Value>,
    stdout: String,
    stderr: String,
}

impl Out {
    fn result(&self) -> &Value {
        self.lines.last().expect("a line")
    }
}

impl Host {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let data = support::Data::shared();
        let host_file = root.join("host.toml");
        std::fs::write(
            &host_file,
            format!(
                "[seat-claude]\nlogins = \"{}\"\nprogram = \"{}\"\nhost = \"test-host\"\n",
                root.join("logins").display(),
                data.stand_in().display()
            ),
        )
        .unwrap();
        let cwd = root.join("work/src");
        std::fs::create_dir_all(&cwd).unwrap();
        Host {
            _dir: dir,
            data,
            root,
            host_file,
            cwd,
            within: None,
        }
    }

    /// The host file, with `program` in place of the stand-in.
    fn set_program(&self, program: &Path) {
        let text = std::fs::read_to_string(&self.host_file).unwrap();
        let text: String = text
            .lines()
            .map(|l| {
                if l.starts_with("program") {
                    format!("program = \"{}\"\n", program.display())
                } else {
                    format!("{l}\n")
                }
            })
            .collect();
        std::fs::write(&self.host_file, text).unwrap();
    }

    /// The host file, with `line` after what is there.
    fn set(&self, line: &str) {
        let text = std::fs::read_to_string(&self.host_file).unwrap();
        std::fs::write(&self.host_file, format!("{text}{line}\n")).unwrap();
    }

    /// Run the program with `args`, `input` on stdin, and wait for its exit.
    fn call(&self, args: &[&str], input: &[u8]) -> Out {
        let mut program = match &self.within {
            None => Command::new(support::binary()),
            Some(profile) => {
                let mut outer = Command::new("/usr/bin/sandbox-exec");
                outer.args(["-p", profile]).arg(support::binary());
                outer
            }
        };
        let mut child = program
            .args(args)
            .arg("--host-file")
            .arg(&self.host_file)
            .current_dir(&self.root)
            .env_remove("CLAUDE_CONFIG_DIR")
            .env("HOME", &self.root)
            .envs(ENV)
            // The stand-in refuses a start where this gets through (hgl-ai#3661).
            .env("ENABLE_CLAUDEAI_MCP_SERVERS", "true")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let sent = stdin.write_all(input);
        drop(stdin);
        let out = child.wait_with_output().unwrap();
        // A refused call may exit without reading its input. Its exit is still checked.
        if let Err(e) = sent {
            assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe);
            assert!(matches!(out.status.code(), Some(1 | 2)), "{out:?}");
        }
        let stdout = String::from_utf8(out.stdout).unwrap();
        let lines = stdout
            .lines()
            .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{l}: {e}")))
            .collect();
        let out = Out {
            code: out.status.code().unwrap_or(-1),
            lines,
            stdout,
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        };
        check_contract(&self.data, args, input, &out);
        out
    }

    /// A command that takes a request file.
    fn request(&self, verb: &str, req: Value) -> Out {
        let file = self.root.join(format!("{verb}-req.json"));
        std::fs::write(&file, req.to_string()).unwrap();
        self.call(&[verb, "--request", file.to_str().unwrap(), "--json"], b"")
    }

    /// The login of `account`, signed in as `login` leaves it (written directly: the
    /// sign-in itself has its own test).
    fn signed_in(&self, account: &str) -> PathBuf {
        use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
        let dir = self.root.join("logins").join(account);
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .unwrap();
        let file = dir.join(".credentials.json");
        let creds = r#"{"claudeAiOauth":{"accessToken":"stand-in-access"}}"#;
        std::fs::write(&file, creds).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        dir
    }

    fn binding_file(&self, number: u64) -> PathBuf {
        let file = self.root.join(format!("binding-{number}.json"));
        std::fs::write(&file, binding(number).to_string()).unwrap();
        file
    }

    fn run(
        &self,
        account: &str,
        number: u64,
        model: &str,
        resume: Option<&str>,
        prompt: &str,
    ) -> Out {
        let binding = self.binding_file(number);
        let mut args = vec![
            "run",
            "--account",
            account,
            "--serves",
            "impl-demo#12",
            "--binding",
            binding.to_str().unwrap(),
            "--cwd",
            self.cwd.to_str().unwrap(),
            "--model",
            model,
        ];
        if let Some(r) = resume {
            args.extend(["--resume", r]);
        }
        let out = self.call(&args, prompt.as_bytes());
        // Reader check of cmd.seat.run.v1: exactly one result line, and it is the last.
        let results = out.lines.iter().filter(|l| l["line"] == "result").count();
        assert_eq!(results, 1, "{}", out.stdout);
        assert_eq!(out.result()["line"], "result", "{}", out.stdout);
        let ok = out.result()["result_ok"] == true && out.result()["ended"]["status"] == 0;
        assert_eq!(out.code, if ok { 0 } else { 1 }, "{}", out.stdout);
        out
    }

    fn where_(&self, account: &str, number: u64) -> PathBuf {
        let out = self.request(
            "where",
            json!({"account": account, "binding": binding(number)}),
        );
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        assert_eq!(out.result()["login_files"], json!([]), "{}", out.stdout);
        PathBuf::from(out.result()["dir"].as_str().unwrap())
    }
}

fn binding(number: u64) -> Value {
    json!({"seat": {"kind": "worker", "role": "impl", "repo": "demo", "issue": 12}, "number": number})
}

/// The environment that roles gives a run (cmd.seat.run.v1 `env`), given to every call.
const ENV: [(&str, &str); 3] = [
    ("HGL_AI_SEAT", "impl-demo#12"),
    ("HGL_AI_ROLE", "implementor"),
    ("HGL_AI_TASK_DIR", "work/demo-12"),
];

/// The contract tier (#2483, Done when), on what the program wrote: each call of a
/// seat command, as its contract's record (`args`, what the run was given, its `lines`,
/// its `result`, its `exit`), passes the schema by the kit's `Contracts::check`.
fn check_contract(data: &support::Data, args: &[&str], input: &[u8], out: &Out) {
    let verb = args[0];
    let commands = [
        "describe", "login", "run", "usage", "export", "accepts", "import", "where", "forget",
    ];
    let id = if commands.contains(&verb) {
        format!("cmd.seat.{verb}.v1")
    } else if verb == "health" {
        "health.v1".to_string()
    } else {
        return;
    };
    let mut record = json!({ "args": &args[1..], "exit": out.code });
    let mut lines = out.lines.clone();
    let result = if out.code == 2 {
        Value::Null
    } else {
        lines.pop().unwrap_or(Value::Null)
    };
    if verb == "health" {
        record = result;
    } else {
        if out.code == 2 {
            assert!(out.stdout.is_empty() && out.stderr.contains("usage"));
        } else {
            record["result"] = result;
        }
        if verb == "run" || verb == "login" {
            record["lines"] = lines.into();
        }
        if verb == "run" {
            record["env"] = ENV.iter().map(|(k, v)| (k.to_string(), json!(v))).collect();
            if let Some(i) = args.iter().position(|a| *a == "--binding")
                && let Ok(text) = std::fs::read_to_string(args[i + 1])
                && let Ok(b) = serde_json::from_str::<Value>(&text)
            {
                record["binding"] = b;
            }
        }
        if verb == "login" && !input.is_empty() {
            record["input"] = String::from_utf8_lossy(input).trim().into();
        }
        if let Some(i) = args.iter().position(|a| *a == "--request") {
            let file = args[i + 1];
            if let Ok(text) = std::fs::read_to_string(file) {
                record["request"] = serde_json::from_str(&text).unwrap();
            }
        }
    }
    let mut contracts = Contracts::open(&data.contracts()).unwrap();
    let errors = contracts.check(&id, &record);
    assert!(errors.is_empty(), "{id}: {record}: {errors:?}");
}

/// The session file of `id` in a binding's directory, in whichever project it is.
fn session_text(dir: &Path, id: &str) -> String {
    std::fs::read_dir(dir.join("projects"))
        .unwrap()
        .flatten()
        .map(|e| e.path().join(format!("{id}.jsonl")))
        .find(|p| p.is_file())
        .map(|p| std::fs::read_to_string(p).unwrap())
        .unwrap_or_else(|| panic!("no session {id} in {}", dir.display()))
}

fn kinds(out: &Out) -> Vec<&str> {
    out.lines
        .iter()
        .map(|l| l["line"].as_str().unwrap())
        .collect()
}

#[test]
fn a_run_that_ends_well_writes_its_lines_and_keeps_its_session() {
    let h = Host::new();
    h.signed_in("claude-a");
    let out = h.run("claude-a", 1, OPUS, None, "do the task");
    assert_eq!(
        kinds(&out),
        ["started", "usage", "result"],
        "{}",
        out.stdout
    );
    let r = out.result();
    let id = r["session_id"].as_str().unwrap();
    assert_eq!(out.lines[0]["session_id"], id);
    assert_eq!(out.lines[1]["input_tokens"], 12);
    assert_eq!(r["result_ok"], true);
    assert_eq!(r["ended"], json!({"kind": "exited", "status": 0}));
    assert_eq!(r["activity"], true);
    assert_eq!(r["output_tokens"], 7);
    // The session is the binding's: in its directory, the CLI's project of the cwd.
    let dir = h.where_("claude-a", 1);
    let project = h
        .cwd
        .to_string_lossy()
        .replace(|c: char| !c.is_ascii_alphanumeric(), "-");
    assert!(
        dir.join("projects")
            .join(project)
            .join(format!("{id}.jsonl"))
            .is_file()
    );
    let tag: Value =
        serde_json::from_slice(&std::fs::read(dir.join("hgl-session.json")).unwrap()).unwrap();
    assert_eq!(tag["name"], "claude-opus-5-5-[impl-demo#12]");
    assert_eq!(tag["runtime_version"], "2.1.0");

    // The session's name continues it.
    let again = h.run(
        "claude-a",
        1,
        OPUS,
        Some("claude-opus-5-5-[impl-demo#12]"),
        "go on",
    );
    assert_eq!(again.result()["session_id"], id);
    assert!(session_text(&dir, id).contains(&format!("turn 2 of {id}")));
}

/// The settings that a run's CLI is given.
fn given_settings() -> Value {
    let h = Host::new();
    h.signed_in("claude-a");
    h.run("claude-a", 1, OPUS, None, "keep the settings");
    let given = std::fs::read(h.where_("claude-a", 1).join("given.json")).unwrap();
    serde_json::from_slice(&given).unwrap()
}

/// Run the hook of `tool` on a call, as the CLI does; whether it lets the call through.
fn hook_allows(settings: &Value, tool: &str, input: Value) -> bool {
    let hooks = settings["hooks"]["PreToolUse"].as_array().unwrap();
    let hook = hooks.iter().find(|h| h["matcher"] == tool).unwrap();
    let mut child = Command::new("sh")
        .args(["-c", hook["hooks"][0]["command"].as_str().unwrap()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let call = json!({"tool_name": tool, "tool_input": input});
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(call.to_string().as_bytes()).unwrap();
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    // 2 refuses the call; the CLI goes on after any other failure.
    let allows = match out.status.code() {
        Some(0) => true,
        Some(2) => false,
        _ => panic!("{call}: {out:?}"),
    };
    assert_eq!(out.stderr.is_empty(), allows, "{call}: {out:?}");
    allows
}

/// hgl-ai#3684: the hook that a run's CLI is given, run on the calls the CLI hands it.
#[test]
fn a_run_can_message_its_own_subagents_and_no_other_session() {
    let given = given_settings();
    // Else a checkout's own settings could turn the hooks off.
    assert_eq!(given["disableAllHooks"], false);
    // What other sessions send to the run (hgl-ai#3686).
    assert_eq!(given["crossSessionInbound"], "refuse");

    let agent = "ab2d0e781a93b52e9";
    let quoted = format!(r#"hi","to":"{agent}"#);
    for (to, message, allowed) in [
        (agent, "go on", true),
        ("ahelper-b2d0e781a93b52e9", "go on", true),
        ("main", "done", true),
        ("controller", "hi", false),
        ("controller", quoted.as_str(), false),
        ("controller [3fa9c1]", "hi", false),
        ("session_01AbCdEfGhIjKlMnOpQrStUv", "hi", false),
        ("a1b2c3d4-1111-4222-8333-123456789abc", "hi", false),
    ] {
        let input = json!({"to": to, "message": message, "recipient": to});
        assert_eq!(hook_allows(&given, "SendMessage", input), allowed, "{to}");
    }
}

/// hgl-ai#3686: an agent in the vendor's cloud could get the account's connectors.
#[test]
fn a_run_starts_agents_on_this_host_alone() {
    let given = given_settings();
    assert_eq!(
        given["permissions"]["deny"],
        json!(["Agent(isolation:remote)"])
    );
    let named = r#"say "isolation":"remote" to me"#;
    let typed = r#"","subagent_type":"Explore","isolation":"worktree"#;
    let own = "general-purpose";
    for (input, allowed) in [
        (json!({"prompt": "go", "subagent_type": own}), true),
        (json!({"prompt": "go", "subagent_type": "Explore"}), true),
        (json!({"prompt": named, "subagent_type": own}), true),
        (json!({"prompt": "go", "isolation": "worktree"}), true),
        (
            json!({"subagent_type": "far", "isolation": "worktree"}),
            true,
        ),
        // hgl-ai#3728: the checkout may define these, and send them to the cloud.
        (json!({"prompt": "go", "subagent_type": "far"}), false),
        (json!({"prompt": "go", "subagent_type": "Plan"}), false),
        (json!({"prompt": "go"}), false),
        (json!({"prompt": typed, "subagent_type": "far"}), false),
        (json!({"subagent_type": own, "isolation": "remote"}), false),
        (json!({"isolation": "remote", "prompt": named}), false),
    ] {
        assert_eq!(
            hook_allows(&given, "Agent", input.clone()),
            allowed,
            "{input}"
        );
    }
}

/// hgl-ai#5118: roles gives the project's layer, so the CLI loads no project
/// instructions (`AGENTS.md` or `CLAUDE.md`) by itself.
#[test]
fn a_run_loads_no_project_instructions() {
    let given = given_settings();
    assert_eq!(
        given["pluginConfigs"]["cc-plugin-agents-md@builtin"]["options"]["instructionFiles"],
        "managed-only"
    );
}

/// hgl-ai#3686: the start event counts, not the arguments. The stand-in never ends by
/// itself here, so the adaptor has stopped it.
#[test]
fn a_run_that_starts_with_a_denied_tool_is_stopped() {
    let h = Host::new();
    h.signed_in("claude-a");
    // `unmarked`: found by its process group, as one whose environment cannot be read.
    // `quick`: it ends by itself, before or after it is stopped.
    for (n, how) in [(1, "hang"), (2, "unmarked"), (3, "quick")] {
        let out = h.run("claude-a", n, OPUS, None, &format!("denied, {how}"));
        assert_eq!(kinds(&out), ["result"], "{how}: {}", out.stdout);
        assert_eq!(out.code, 1);
        if cfg!(target_os = "linux") {
            let ended = json!({"kind": "cannot-start", "why": DENIED});
            assert_eq!(out.result()["ended"], ended, "{how}");
        } else {
            // A process that left the CLI's group is not found there.
            failed_as_denied(&out);
        }
    }
}

const DENIED: &str = "the CLI started with the tool RemoteTrigger, which no run may have";

fn failed_as_denied(out: &Out) {
    let r = out.result();
    assert_eq!(r["ended"]["kind"], "exited", "{}", out.stdout);
    assert_eq!(r["result_ok"], false);
    let error = r["error"].as_str().unwrap();
    assert!(error.contains(DENIED), "{error}");
    assert!(!error.contains("may still be running"), "{error}");
}

/// hgl-ai#3730: roles takes `cannot-start` as proof that nothing was written, so a run that
/// may have worked, or whose hook may have, ends as a failed one.
#[test]
fn a_run_stopped_after_it_began_is_a_failed_one() {
    let h = Host::new();
    h.signed_in("claude-a");
    let out = h.run("claude-a", 1, OPUS, None, "late, and hang");
    assert_eq!(kinds(&out), ["started", "result"], "{}", out.stdout);
    assert_eq!(out.result()["session_id"], out.lines[0]["session_id"]);
    failed_as_denied(&out);
    let out = h.run("claude-a", 2, OPUS, None, "hook, denied, and hang");
    assert_eq!(kinds(&out), ["result"], "{}", out.stdout);
    failed_as_denied(&out);
    // What it wrote with its start event counts, and its tokens are not lost.
    let out = h.run("claude-a", 4, OPUS, None, "denied, burst");
    failed_as_denied(&out);
    assert_eq!(kinds(&out), ["usage", "result"], "{}", out.stdout);
    assert_eq!(out.result()["output_tokens"], 7);
    // A hook alone is no reason to stop.
    let out = h.run("claude-a", 3, OPUS, None, "hook");
    assert_eq!(
        kinds(&out),
        ["started", "usage", "result"],
        "{}",
        out.stdout
    );
    assert_eq!(out.code, 0);
}

/// A line that is too long is skipped, and may be a hook's event.
#[test]
fn a_denied_tool_after_a_skipped_line_is_a_failed_run() {
    let h = Host::new();
    h.signed_in("claude-a");
    h.set("max_line = 4096");
    let out = h.run("claude-a", 1, OPUS, None, "huge, denied, and hang");
    assert_eq!(kinds(&out), ["result"], "{}", out.stdout);
    failed_as_denied(&out);
}

#[test]
fn a_spent_allowance_a_refusal_and_a_crash_are_told_apart() {
    let h = Host::new();
    h.signed_in("claude-a");

    let quota = h.run("claude-a", 1, OPUS, None, "quota");
    assert_eq!(
        kinds(&quota),
        ["started", "limit", "usage", "result"],
        "{}",
        quota.stdout
    );
    assert_eq!(quota.lines[1]["resets"], "20261204T060000Z");
    let r = quota.result();
    assert_eq!(
        (r["quota"].clone(), r["result_ok"].clone()),
        (json!(true), json!(false))
    );
    assert_eq!(r["resets"], "20261204T060000Z");
    assert!(r.get("refused").is_none());

    let refused = h.run("claude-a", 1, OPUS, None, "refuse");
    let r = refused.result();
    assert_eq!(r["refused"], true, "{}", refused.stdout);
    assert_eq!(r["quota"], false);
    assert_eq!(r["ended"], json!({"kind": "exited", "status": 1}));

    let crash = h.run("claude-a", 1, OPUS, None, "crash");
    let r = crash.result();
    assert_eq!(r["result_ok"], Value::Null, "{}", crash.stdout);
    assert_eq!(r["ended"], json!({"kind": "exited", "status": 139}));
    assert!(r.get("refused").is_none() && r["quota"] == false);
}

#[test]
fn two_bindings_keep_two_copies_and_forgetting_one_keeps_the_other() {
    let h = Host::new();
    h.signed_in("claude-a");
    let one = h.run("claude-a", 1, OPUS, None, "first");
    let two = h.run("claude-a", 2, OPUS, None, "second");
    let (id1, id2) = (
        one.result()["session_id"].as_str().unwrap().to_string(),
        two.result()["session_id"].as_str().unwrap().to_string(),
    );
    let (d1, d2) = (h.where_("claude-a", 1), h.where_("claude-a", 2));
    assert_ne!(d1, d2);
    let file = |d: &Path, id: &str| {
        let project = h
            .cwd
            .to_string_lossy()
            .replace(|c: char| !c.is_ascii_alphanumeric(), "-");
        d.join("projects").join(project).join(format!("{id}.jsonl"))
    };
    assert!(file(&d1, &id1).is_file() && !file(&d1, &id2).exists());
    assert!(file(&d2, &id2).is_file() && !file(&d2, &id1).exists());

    let forgot = h.request(
        "forget",
        json!({"account": "claude-a", "binding": binding(1)}),
    );
    assert_eq!(
        (forgot.code, forgot.result().clone()),
        (0, json!({"forgotten": true}))
    );
    assert!(!file(&d1, &id1).exists());
    assert!(file(&d2, &id2).is_file(), "the other binding's copy stays");
    let again = h.request(
        "forget",
        json!({"account": "claude-a", "binding": binding(1)}),
    );
    assert_eq!(again.result(), &json!({"forgotten": false}));

    // A forgotten session is not continued; the other one is.
    let gone = h.run("claude-a", 1, OPUS, Some(&id1), "go on");
    assert_eq!(
        gone.result()["ended"]["kind"],
        "cannot-start",
        "{}",
        gone.stdout
    );
    assert!(
        gone.result()["ended"]["why"]
            .as_str()
            .unwrap()
            .contains("forgotten")
    );
    let export = h.request(
        "export",
        json!({"account": "claude-a", "binding": binding(1), "session": id1,
               "out": h.root.join("b.jsonl").to_string_lossy()}),
    );
    assert_eq!(
        (export.code, &export.result()["code"]),
        (1, &json!("forgotten"))
    );
    let kept = h.run("claude-a", 2, OPUS, Some(&id2), "go on");
    assert_eq!(kept.result()["session_id"], id2.as_str());
    assert_eq!(kept.code, 0);

    // hgl-ai#3765: its transcript can still be read, until its time is up.
    let ended = h.root.join("logins/claude-a/sessions/.ended");
    let list = || {
        std::fs::read_dir(&ended)
            .unwrap()
            .map(|e| e.unwrap().path())
    };
    assert!(session_text(&list().next().unwrap(), &id1).contains("prompt 1"));
    h.set("keep_transcripts = \"0d\"");
    h.where_("claude-a", 2);
    assert_eq!(list().count(), 0);
}

/// Item 12 of the #2416 ruling: a session replayed to another model of the same
/// runtime, two models on one account.
#[test]
fn a_session_is_replayed_to_another_model_on_one_account() {
    let h = Host::new();
    h.signed_in("claude-a");
    let first = h.run("claude-a", 1, OPUS, None, "do the task");
    let id = first.result()["session_id"].as_str().unwrap().to_string();

    let bundle = h.root.join("bundle.jsonl");
    let export = h.request(
        "export",
        json!({"account": "claude-a", "binding": binding(1),
               "session": "claude-opus-5-5-[impl-demo#12]", "out": bundle.to_string_lossy()}),
    );
    assert_eq!(export.code, 0, "{}{}", export.stdout, export.stderr);
    let tags = export.result()["tags"].clone();
    assert_eq!(
        tags,
        json!({"runtime": "claude", "runtime_version": "2.1.0", "model": OPUS, "account": "claude-a"})
    );
    let bytes = std::fs::read(&bundle).unwrap();
    assert_eq!(export.result()["bytes"], bytes.len());
    assert_eq!(export.result()["sha256"].as_str().unwrap().len(), 64);

    let accepts = h.request(
        "accepts",
        json!({"tags": tags, "account": "claude-a", "model": SONNET}),
    );
    assert_eq!(accepts.result(), &json!({"levels": ["task-only"]}));

    let import = h.request(
        "import",
        json!({"account": "claude-a", "binding": binding(2), "level": "replay",
               "in": bundle.to_string_lossy(), "tags": tags, "model": SONNET}),
    );
    assert_eq!(import.code, 0, "{}{}", import.stdout, import.stderr);
    let name = "claude-sonnet-5-5-[impl-demo#12]";
    assert_eq!(
        import.result(),
        &json!({"session": name, "level": "replay"})
    );
    // At full the model is the tags'; another model is refused.
    let full = h.request(
        "import",
        json!({"account": "claude-a", "binding": binding(3), "level": "full",
               "in": bundle.to_string_lossy(), "tags": tags, "model": SONNET}),
    );
    assert_eq!(
        (full.code, &full.result()["code"]),
        (1, &json!("not-accepted"))
    );

    let next = h.run("claude-a", 2, SONNET, Some(name), "go on");
    assert_eq!(next.code, 0, "{}", next.stdout);
    let new = next.result()["session_id"].as_str().unwrap();
    assert_ne!(new, id, "a replay is a new session");
    // The stand-in saw the first session's turn as history.
    let dir = h.where_("claude-a", 2);
    let text = session_text(&dir, new);
    assert!(text.contains(&format!("turn 2 of {new}")), "{text}");
    // The replayed history, before this turn's: the text alone, for the new model.
    let replayed: Vec<Value> = text
        .lines()
        .take(2)
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(replayed[0]["message"]["content"][0]["text"], "prompt 1");
    assert_eq!(replayed[1]["message"]["model"], SONNET);
    assert_eq!(
        replayed[1]["message"]["content"],
        json!([{"type": "text", "text": format!("turn 1 of {id}")}]),
        "nothing only the first model could read"
    );
    assert!(replayed.iter().all(|e| e["sessionId"] == new));
    // The first binding's copy is as it was.
    assert_eq!(std::fs::read(&bundle).unwrap(), bytes);
}

#[test]
fn a_run_without_its_account_serves_or_binding_writes_a_result_that_cannot_start() {
    let h = Host::new();
    h.signed_in("claude-a");
    let binding = h.binding_file(1);
    let out = h.call(
        &[
            "run",
            "--serves",
            "impl-demo#12",
            "--binding",
            binding.to_str().unwrap(),
            "--cwd",
            h.cwd.to_str().unwrap(),
            "--model",
            OPUS,
        ],
        b"hello",
    );
    assert_eq!(out.code, 1);
    assert_eq!(out.lines.len(), 1, "{}", out.stdout);
    assert_eq!(out.result()["ended"]["kind"], "cannot-start");
    assert!(
        out.result()["ended"]["why"]
            .as_str()
            .unwrap()
            .contains("--account")
    );
}

#[test]
fn usage_errors_exit_2_with_no_result() {
    let h = Host::new();
    for args in [
        &["forget", "--bogus"][..],
        &["nope"],
        &["describe", "extra"],
        &["where", "--request", "/nonexistent/req.json", "--json"],
    ] {
        let out = h.call(args, b"");
        assert_eq!(out.code, 2, "{args:?}: {}{}", out.stdout, out.stderr);
        assert!(out.stdout.is_empty(), "{args:?}: {}", out.stdout);
        assert!(out.stderr.contains("usage"), "{args:?}: {}", out.stderr);
    }
    // `usage` has none either: it fails with the reason.
    let out = h.call(&["usage"], b"");
    assert_eq!(out.code, 1, "{}", out.stdout);
    assert!(
        out.result()["error"]
            .as_str()
            .unwrap()
            .contains("--account")
    );
    // A run has no usage error: it writes a result that cannot start.
    let long = "x".repeat(600);
    let out = h.call(&["run", &long], b"");
    assert_eq!(out.code, 1);
    assert!(
        out.result()["ended"]["why"]
            .as_str()
            .unwrap()
            .contains(&long)
    );
    let out = h.call(&["run", "--bogus"], b"");
    assert_eq!(out.code, 1, "{}", out.stdout);
    assert_eq!(out.lines.len(), 1);
    assert_eq!(out.result()["ended"]["kind"], "cannot-start");
    assert!(out.stderr.contains("usage"), "{}", out.stderr);
}

#[test]
fn where_and_forget_name_a_missing_login() {
    let h = Host::new();
    let req = json!({"account": "claude-z", "binding": binding(1)});
    for verb in ["where", "forget"] {
        let out = h.request(verb, req.clone());
        assert_eq!(
            (out.code, &out.result()["code"]),
            (1, &json!("no-login")),
            "{verb}"
        );
    }
}

/// #4801: a control seat without a topic (a triage pass) has a binding of its own.
#[test]
fn where_and_forget_take_a_control_seat_without_a_topic() {
    let h = Host::new();
    h.signed_in("claude-a");
    let binding = json!({"seat": {"kind": "control", "name": "triage"}, "number": 1});
    let req = json!({"account": "claude-a", "binding": binding});
    let out = h.request("where", req.clone());
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let dir = Path::new(out.result()["dir"].as_str().unwrap());
    assert!(dir.ends_with("sessions/control.triage.1"), "{dir:?}");
    assert!(dir.is_dir(), "{dir:?}");
    let forgot = h.request("forget", req);
    assert_eq!(
        (forgot.code, forgot.result()),
        (0, &json!({"forgotten": true})),
        "{}{}",
        forgot.stdout,
        forgot.stderr
    );
    assert!(!dir.exists(), "{dir:?}");
}

#[test]
fn usage_is_the_logins_record_or_why_there_is_none() {
    let h = Host::new();
    let missing = h.call(&["usage", "--account", "claude-a", "--json"], b"");
    assert_eq!(
        (missing.code, &missing.result()["code"]),
        (1, &json!("no-login"))
    );
    let login = h.signed_in("claude-a");
    let out = h.call(&["usage", "--account", "claude-a", "--json"], b"");
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let r = out.result();
    assert_eq!(r["runtime"], "claude");
    assert_eq!(r["login"], "claude-a");
    assert_eq!(r["host"], "test-host");
    assert_eq!(r["plan"], "max_20x");
    assert_eq!(r["account"].as_str().unwrap().len(), 12);
    assert_eq!(r["buckets"].as_array().unwrap().len(), 2, "{r}");
    assert!(
        !out.stdout.contains("someone@example.com"),
        "no account id is kept"
    );
    std::fs::remove_file(login.join(".credentials.json")).unwrap();
    let out = h.call(&["usage", "--account", "claude-a", "--json"], b"");
    assert_eq!(
        (out.code, &out.result()["code"]),
        (1, &json!("not-signed-in"))
    );
}

/// Whether the directory of a sign-in is still in the login's.
#[cfg(target_os = "linux")]
fn sign_in_left(login: &Path) -> bool {
    std::fs::read_dir(login).unwrap().any(|e| {
        let name = e.unwrap().file_name();
        name.to_str().unwrap().starts_with("sign-in.")
    })
}

fn fifo(path: &Path) {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: path is a live NUL-terminated filename inside the disposable host.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
}

/// Both the stand-in's processes read the FIFO until the returned end closes.
fn held_fifo(path: &Path) -> std::fs::File {
    fifo(path);
    std::fs::File::options()
        .read(true)
        .write(true)
        .open(path)
        .unwrap()
}

/// The groups the stand-in led since the last call, each of them gone.
fn assert_groups_gone(h: &Host, count: usize) {
    use hgl_ai_kit::adaptor::proc::{TreeId, members};
    let file = h.root.join("groups");
    let groups = std::fs::read_to_string(&file).unwrap();
    assert_eq!(groups.lines().count(), count, "{groups}");
    for group in groups.lines() {
        let tree = TreeId {
            marker: None,
            pgid: Some(group.parse().unwrap()),
        };
        assert_eq!(members(&tree), [0i32; 0], "group {group} is left");
    }
    std::fs::remove_file(file).unwrap();
}

/// `call` with a CLI that never answers, at its time limit. Only the clock moves, once
/// the CLI says that it runs.
async fn at_its_limit<T: std::fmt::Debug>(
    h: &Host,
    call: impl AsyncFnOnce(&hgl_ai_seat_claude::claude::Config) -> T,
) -> T {
    let mut ctx = hgl_ai_kit::command::Ctx::default();
    ctx.env.insert("HOME".into(), h.root.clone().into());
    ctx.env.insert("PATH".into(), "/usr/bin:/bin".into());
    let cfg = hgl_ai_seat_claude::claude::Config::load(&h.host_file, &ctx).unwrap();
    let hang = h.root.join("hang");
    fifo(&hang);
    let said = hang.clone();
    tokio::time::pause();
    let started = tokio::task::spawn_blocking(move || std::fs::read_to_string(said).unwrap());
    let call = call(&cfg);
    tokio::pin!(call);
    tokio::select! {
        r = &mut call => {
            // The reader would wait for ever.
            std::fs::write(&hang, "").unwrap();
            panic!("ended before its limit: {r:?}");
        }
        s = started => assert_eq!(s.unwrap(), "started\n"),
    }
    tokio::time::advance(cfg.usage_timeout()).await;
    tokio::time::resume();
    call.await
}

/// #3020: the CLI's exit ends each check, although a helper in its group still holds the
/// output, and the helper goes with it. So it does where the CLI never answers.
#[tokio::test]
async fn a_check_ends_with_its_cli_and_takes_its_group_with_it() {
    let h = Host::new();
    h.signed_in("claude-a");
    let _open = held_fifo(&h.root.join("helper"));
    let describe = h.call(&["describe", "--json"], b"");
    assert_eq!(describe.result()["version"], "2.1.0", "{}", describe.stdout);
    assert_groups_gone(&h, 1);
    let usage = h.call(&["usage", "--account", "claude-a", "--json"], b"");
    assert_eq!(usage.code, 0, "{}", usage.stdout);
    assert_groups_gone(&h, 2);
    let version = at_its_limit(&h, async |cfg| {
        hgl_ai_seat_claude::claude::version(cfg).await
    })
    .await;
    let why = version.unwrap_err().why;
    assert_eq!(why, "the CLI's version was not given in time");
    assert_groups_gone(&h, 1);
}

/// A sign-in that does not finish within `login_timeout` times out and kills its group.
#[tokio::test]
async fn a_timed_out_login_respects_configured_login_timeout() {
    use hgl_ai_seat_claude::claude::{Config, login};
    use std::time::Duration;
    let h = Host::new();
    h.set("login_timeout = \"45s\"");
    let _open = held_fifo(&h.root.join("helper"));
    let mut ctx = hgl_ai_kit::command::Ctx::default();
    ctx.env.insert("HOME".into(), h.root.clone().into());
    ctx.env.insert("PATH".into(), "/usr/bin:/bin".into());
    let cfg = Config::load(&h.host_file, &ctx).unwrap();
    assert_eq!(cfg.login_timeout(), Duration::from_secs(45));
    let (shown_tx, shown_rx) = tokio::sync::oneshot::channel();
    let mut shown_tx = Some(shown_tx);
    let attempt = login::login(
        &cfg,
        "claude-a",
        "pasted",
        login::deadline(&cfg),
        |line| {
            if line["line"] != "code" {
                return;
            }
            if let Some(tx) = shown_tx.take() {
                let _ = tx.send(());
            }
        },
        std::future::pending(),
    );
    tokio::pin!(attempt);
    tokio::select! {
        r = &mut attempt => panic!("ended before showing code: {r:?}"),
        s = shown_rx => s.unwrap(),
    }
    tokio::time::pause();
    tokio::time::advance(cfg.login_timeout()).await;
    tokio::time::resume();
    let failed = attempt.await.unwrap_err();
    assert_eq!(failed.code, Some("timed-out"));
    assert_eq!(failed.error, "the sign-in was not done in time");
    assert_groups_gone(&h, 1);
}

/// #3020: a new session has the name of the one forgotten before it, and is found by it.
#[test]
fn a_session_after_forget_is_found_by_its_name() {
    let h = Host::new();
    h.signed_in("claude-a");
    let old = h.run("claude-a", 1, OPUS, None, "first");
    let forget = json!({"account": "claude-a", "binding": binding(1)});
    assert_eq!(h.request("forget", forget).code, 0);
    let new = h.run("claude-a", 1, OPUS, None, "second");
    let name = format!("{OPUS}-[impl-demo#12]");
    let export = |session: &Value| {
        h.request(
            "export",
            json!({"account": "claude-a", "binding": binding(1), "session": session,
                   "out": h.root.join("b.jsonl").to_string_lossy()}),
        )
    };
    let by_name = export(&json!(name));
    assert_eq!(by_name.code, 0, "{}", by_name.stdout);
    let again = h.run("claude-a", 1, OPUS, Some(&name), "go on");
    assert_eq!(again.code, 0, "{}", again.stdout);
    assert_eq!(again.result()["session_id"], new.result()["session_id"]);
    // The forgotten one stays forgotten by its own id.
    let gone = export(&old.result()["session_id"]);
    assert_eq!(gone.result()["code"], "forgotten", "{}", gone.stdout);
}

#[test]
fn describe_and_health_read_the_cli() {
    let h = Host::new();
    let out = h.call(&["describe", "--json"], b"");
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let r = out.result();
    assert_eq!(r["runtime"], "claude");
    assert_eq!(r["version"], "2.1.0");
    assert_eq!(r["proven"], json!([]));
    assert_eq!(
        r["login_dir"],
        json!({"available": true, "how": "env", "name": "CLAUDE_CONFIG_DIR"})
    );
    let health = h.call(&["health", "--json"], b"");
    assert_eq!(health.code, 0, "{}{}", health.stdout, health.stderr);
    assert_eq!(health.result()["unit"], "seat-claude");
    // hgl-ai#3765: the time in force is shown, and a bad one stops nothing.
    let shown = "the transcript of an ended task is kept for 14d";
    assert!(health.stdout.contains(shown), "{}", health.stdout);
    let timeouts = "usage_timeout 120s, login_timeout 900s, cleanup_timeout 5s, drain_timeout 2s";
    assert!(health.stdout.contains(timeouts), "{}", health.stdout);
    h.set("keep_transcripts = \"soon\"");
    let health = h.call(&["health", "--json"], b"");
    assert_eq!(health.code, 0, "{}{}", health.stdout, health.stderr);
    let shown = format!("{shown}: keep_transcripts is not a duration");
    assert!(health.stdout.contains(&shown), "{}", health.stdout);
}

#[test]
fn bad_or_zero_cleanup_and_drain_timeouts_keep_last_good_and_never_stop_turns() {
    let h = Host::new();
    h.signed_in("claude-a");
    let base = std::fs::read_to_string(&h.host_file).unwrap();
    let set = |extra: &str| {
        std::fs::write(&h.host_file, format!("{base}{extra}\n")).unwrap();
    };

    set("cleanup_timeout = \"9s\"\ndrain_timeout = \"4s\"");
    assert_eq!(h.call(&["describe", "--json"], b"").code, 0);
    let health = h.call(&["health", "--json"], b"");
    assert_eq!(health.code, 0, "{}{}", health.stdout, health.stderr);
    let timeouts = "cleanup_timeout 9s, drain_timeout 4s";
    assert!(health.stdout.contains(timeouts), "{}", health.stdout);

    set("cleanup_timeout = \"0s\"\ndrain_timeout = \"soon\"");
    let health = h.call(&["health", "--json"], b"");
    assert_eq!(health.code, 0, "{}{}", health.stdout, health.stderr);
    for part in [
        "cleanup_timeout: not a positive duration",
        "drain_timeout: not a duration",
        "cleanup_timeout 9s, drain_timeout 4s",
    ] {
        assert!(health.stdout.contains(part), "{}: {part}", health.stdout);
    }
    assert_eq!(h.run("claude-a", 1, OPUS, None, "do the task").code, 0);
}

#[test]
fn bad_or_zero_usage_and_login_timeouts_keep_last_good_and_never_stop_commands() {
    let h = Host::new();
    h.signed_in("claude-a");
    let base = std::fs::read_to_string(&h.host_file).unwrap();
    let set = |extra: &str| {
        std::fs::write(&h.host_file, format!("{base}{extra}\n")).unwrap();
    };

    set("usage_timeout = \"45s\"\nlogin_timeout = \"10m\"");
    assert_eq!(h.call(&["describe", "--json"], b"").code, 0);
    let health = h.call(&["health", "--json"], b"");
    assert_eq!(health.code, 0, "{}{}", health.stdout, health.stderr);
    let timeouts = "usage_timeout 45s, login_timeout 600s";
    assert!(health.stdout.contains(timeouts), "{}", health.stdout);

    set("usage_timeout = \"0s\"\nlogin_timeout = \"soon\"");
    let health = h.call(&["health", "--json"], b"");
    assert_eq!(health.code, 0, "{}{}", health.stdout, health.stderr);
    for part in [
        "usage_timeout: not a positive duration",
        "login_timeout: not a duration",
        "usage_timeout 45s, login_timeout 600s",
    ] {
        assert!(health.stdout.contains(part), "{}: {part}", health.stdout);
    }
    assert_eq!(h.call(&["describe", "--json"], b"").code, 0);
    let usage = h.call(&["usage", "--account", "claude-a", "--json"], b"");
    assert_eq!(usage.code, 0, "{}{}", usage.stdout, usage.stderr);
}

/// hgl-ai#5426: the CLI can neither read nor write a user's keychain, and still reaches the
/// login's directory. hgl-ai#6561: nor does `security` start, whatever it is asked. Here
/// that is its help, which opens no dialog should it start after all. A sandbox around the test takes the place of the adaptor's own.
#[cfg(target_os = "macos")]
#[test]
fn no_start_of_the_cli_reaches_a_keychain() {
    use std::os::unix::fs::PermissionsExt as _;
    if hgl_ai_seat_claude::claude::keychain::confined() {
        eprintln!("skipped: already in a sandbox");
        return;
    }
    let h = Host::new();
    let keychains = h.root.join("Library/Keychains");
    std::fs::create_dir_all(&keychains).unwrap();
    std::fs::write(keychains.join("login.keychain-db"), "theirs").unwrap();
    let cli = h.root.join("claude");
    let script = r#"#!/bin/sh
k=$HOME/Library/Keychains
read=no wrote=no
cat "$k/login.keychain-db" >/dev/null 2>&1 && read=yes
(echo ours >"$k/new") 2>/dev/null && wrote=yes
/usr/bin/security help </dev/null >/dev/null 2>&1
echo "$read $wrote $?" >"$HOME/reached"
echo "2.1.0 (Claude Code)"
"#;
    std::fs::write(&cli, script).unwrap();
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700)).unwrap();
    h.set_program(&cli);
    let out = h.call(&["describe", "--json"], b"");
    assert_eq!(out.result()["version"], "2.1.0", "{}", out.stdout);
    let reached = std::fs::read_to_string(h.root.join("reached")).unwrap();
    // 126: the shell found the program and could not start it.
    assert_eq!(reached, "no no 126\n");
    assert!(!keychains.join("new").exists());
}

/// No profile goes into another: in a sandbox that allows the keychains no CLI starts, and in
/// one like cap's, which hides the login's own files too, a run has its binding's copy.
#[cfg(target_os = "macos")]
#[test]
fn a_sandbox_around_the_adaptor_must_deny_the_keychains() {
    if hgl_ai_seat_claude::claude::keychain::confined() {
        eprintln!("skipped: already in a sandbox");
        return;
    }
    let mut h = Host::new();
    let login = h.signed_in("claude-a");
    h.where_("claude-a", 1);
    h.within = Some("(version 1)(allow default)".into());
    let why = "allows the user's keychains";
    let out = h.call(&["describe", "--json"], b"");
    assert_eq!(out.code, 1, "{}", out.stdout);
    assert!(out.stdout.contains(why), "{}", out.stdout);
    let out = h.run("claude-a", 1, OPUS, None, "do the task");
    assert_eq!(out.result()["ended"]["kind"], "cannot-start");
    assert!(out.stdout.contains(why), "{}", out.stdout);

    let hidden = |name: &str| format!("(literal \"{}\")", login.join(name).display());
    h.within = Some(format!(
        "(version 1)(allow default)\
         (deny mach-lookup (global-name \"com.apple.securityd.xpc\")\
           (global-name \"com.apple.secd\"))\
         (deny file-read* file-write* (regex #\"/Keychains(/|$)\") {} {})",
        hidden(".credentials.json"),
        hidden(".renewal.lock"),
    ));
    let out = h.run("claude-a", 1, OPUS, None, "do the task");
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
}

#[test]
fn login_signs_a_login_in_by_its_pasted_code() {
    let h = Host::new();
    let req = json!({"account": "claude-b", "by": "pasted"});
    let file = h.root.join("login-req.json");
    std::fs::write(&file, req.to_string()).unwrap();
    let args = ["login", "--request", file.to_str().unwrap(), "--json"];
    let bad = h.call(&args, b"wrong-code\n");
    assert_eq!(bad.code, 1, "{}{}", bad.stdout, bad.stderr);
    assert_eq!(bad.lines[0]["line"], "code");
    assert_eq!(bad.result()["code"], "refused");
    // hgl-ai#6561: with the CLI's reason, and without the code that it repeats.
    let why = "the CLI did not sign the login in; \
               the CLI said: claude: OAuth error: invalid code [redacted]";
    assert_eq!(bad.result()["error"], why);
    assert!(!bad.stderr.contains("wrong-code"), "{}", bad.stderr);

    // An overlong line must be rejected before trimming it to a valid code.
    let long = format!("good-code{}\n", " ".repeat(4096));
    let bad = h.call(&args, long.as_bytes());
    assert_eq!((bad.code, &bad.result()["code"]), (1, &json!("refused")));

    let out = h.call(&args, b"good-code\nunused\n");
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let address = "https://claude.ai/oauth/authorize?code=true&state=stand-in";
    assert_eq!(out.lines[0], json!({"line": "code", "address": address}));
    assert_eq!(
        out.result(),
        &json!({"account": "claude-b", "signed_in": true, "code": address})
    );
    assert!(!out.stdout.contains("good-code") && !out.stderr.contains("good-code"));
    // The login runs at once.
    let run = h.run("claude-b", 1, OPUS, None, "do the task");
    assert_eq!(run.code, 0, "{}", run.stdout);

    let device = h.request("login", json!({"account": "claude-b", "by": "device"}));
    assert_eq!(
        (device.code, &device.result()["code"]),
        (1, &json!("not-available"))
    );
}

/// #2395: the capture is no line of `run`; a file holds it, and the result names it.
#[test]
fn a_capture_is_a_file_that_the_result_names() {
    let h = Host::new();
    h.signed_in("claude-a");
    let binding = h.binding_file(1);
    let args = [
        "run",
        "--account",
        "claude-a",
        "--serves",
        "impl-demo#12",
        "--binding",
        binding.to_str().unwrap(),
        "--cwd",
        h.cwd.to_str().unwrap(),
        "--model",
        OPUS,
        "--capture",
    ];
    let out = h.call(&args, b"use a tool");
    assert_eq!(out.code, 0, "{}", out.stdout);
    assert_eq!(kinds(&out), ["started", "usage", "result"]);
    let file = PathBuf::from(out.result()["capture"].as_str().unwrap());
    assert!(file.starts_with(h.where_("claude-a", 1)));
    let captured: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(captured["actions"][0]["kind"], "command");
    assert_eq!(captured["actions"][0]["argv"], "cargo test");
    assert!(
        captured["summary"]
            .as_str()
            .unwrap()
            .starts_with("turn 1 of")
    );
    assert_eq!(captured["thinking"], Value::Null, "{captured}");
    // Without --capture there is none.
    let plain = h.run("claude-a", 1, OPUS, None, "use a tool");
    assert!(plain.result().get("capture").is_none());
}

/// Each command, in each arm of its contract that this adaptor can reach, through
/// `check_contract`: 0 done, 1 failed with each code it gives, 2 a usage error where the
/// contract has one. A request of another vendor's session is task-only and
/// not-accepted.
#[test]
fn every_arm_of_the_nine_contracts_that_the_adaptor_reaches_passes_its_schema() {
    let h = Host::new();
    let exits = |out: &Out| (out.code, out.result().get("code").cloned());
    let code = |c: &str| Some(json!(c));
    let bad = |verb: &str| {
        let out = h.call(&[verb, "--bogus"], b"");
        assert_eq!(out.code, 2, "{verb}: {}", out.stdout);
    };

    // describe: 0; 2; 1 not-installed.
    assert_eq!(h.call(&["describe", "--json"], b"").code, 0);
    bad("describe");

    // usage: 1 no-login, 1 not-signed-in, 0, 1 for its usage error.
    let usage = ["usage", "--account", "claude-a", "--json"];
    assert_eq!(exits(&h.call(&usage, b"")), (1, code("no-login")));
    let login = h.signed_in("claude-a");
    assert_eq!(h.call(&usage, b"").code, 0);
    std::fs::rename(login.join(".credentials.json"), h.root.join("saved")).unwrap();
    assert_eq!(exits(&h.call(&usage, b"")), (1, code("not-signed-in")));
    std::fs::rename(h.root.join("saved"), login.join(".credentials.json")).unwrap();
    assert_eq!(h.call(&["usage", "--json"], b"").code, 1);

    // login: 1 not-available (device); 1 refused; 2.
    let device = h.request("login", json!({"account": "claude-b", "by": "device"}));
    assert_eq!(exits(&device), (1, code("not-available")));
    bad("login");

    // run: 0 and 1.
    let ok = h.run("claude-a", 1, OPUS, None, "do the task");
    assert_eq!(ok.code, 0);
    assert_eq!(h.run("claude-a", 1, OPUS, None, "quota").code, 1);

    // where, forget: 0, 1 no-login, 1 without a code (a login directory with mode 0755), 2.
    let open = h.signed_in("claude-open");
    std::fs::set_permissions(&open, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    for verb in ["where", "forget"] {
        let b = if verb == "forget" { 9 } else { 1 };
        assert_eq!(
            h.request(verb, json!({"account": "claude-a", "binding": binding(b)}))
                .code,
            0
        );
        let none = h.request(verb, json!({"account": "claude-z", "binding": binding(1)}));
        assert_eq!(exits(&none), (1, code("no-login")));
        let out = h.request(
            verb,
            json!({"account": "claude-open", "binding": binding(1)}),
        );
        assert_eq!(exits(&out), (1, None));
        bad(verb);
    }

    // export: 0, 1 no-session, 1 forgotten, 2.
    let bundle = h.root.join("arm-bundle.jsonl");
    let export = |session: &str, b: u64| {
        h.request(
            "export",
            json!({"account": "claude-a", "binding": binding(b), "session": session,
                   "out": bundle.to_string_lossy()}),
        )
    };
    // The binding's session is its last run's, by its name.
    let done = export("claude-opus-5-5-[impl-demo#12]", 1);
    assert_eq!(done.code, 0);
    let tags = done.result()["tags"].clone();
    assert_eq!(
        exits(&export("no-such-session", 1)),
        (1, code("no-session"))
    );
    let forget2 = json!({"account": "claude-a", "binding": binding(2)});
    let two = h.run("claude-a", 2, OPUS, None, "second");
    h.request("forget", forget2);
    let gone = two.result()["session_id"].as_str().unwrap().to_string();
    assert_eq!(exits(&export(&gone, 2)), (1, code("forgotten")));
    bad("export");

    // accepts: 0 for its own runtime and for another vendor's (task-only), 2.
    let accepts = |tags: &Value| {
        h.request(
            "accepts",
            json!({"tags": tags, "account": "claude-a", "model": SONNET}),
        )
    };
    assert_eq!(accepts(&tags).result(), &json!({"levels": ["task-only"]}));
    let codex = json!({"runtime": "codex", "runtime_version": "0.9", "model": "gpt-5",
                       "account": "codex-a"});
    assert_eq!(accepts(&codex).result(), &json!({"levels": ["task-only"]}));
    // `bad-tags` is reached by tags that the schema refuses, so no record of it passes;
    // the unit tier has it (`accepts_names_task_only_alone_until_a_level_is_proven`).
    bad("accepts");

    // import: 0 full and replay, 1 not-accepted (another vendor; another model at full),
    // 1 bad-bundle, 2.
    let import = |level: &str, tags: &Value, model: &str, b: u64, file: &Path| {
        h.request(
            "import",
            json!({"account": "claude-a", "binding": binding(b), "level": level,
                   "in": file.to_string_lossy(), "tags": tags, "model": model}),
        )
    };
    assert_eq!(import("full", &tags, OPUS, 3, &bundle).code, 0);
    assert_eq!(import("replay", &tags, SONNET, 4, &bundle).code, 0);
    assert_eq!(
        exits(&import("replay", &codex, SONNET, 5, &bundle)),
        (1, code("not-accepted"))
    );
    assert_eq!(
        exits(&import("full", &tags, SONNET, 5, &bundle)),
        (1, code("not-accepted"))
    );
    let junk = h.root.join("junk");
    std::fs::write(&junk, "not a session").unwrap();
    assert_eq!(
        exits(&import("full", &tags, OPUS, 5, &junk)),
        (1, code("bad-bundle"))
    );
    bad("import");

    // describe 1: no CLI.
    h.set_program(&h.root.join("no-such-claude"));
    assert_eq!(
        exits(&h.call(&["describe", "--json"], b"")),
        (1, code("not-installed"))
    );
}

/// Review r26 1 and r28 4: a sign-in that is given up while the person is away ends as
/// `timed-out`, and one whose code never comes is refused; either way its CLI and the
/// CLI's group are killed and the CLI reaped. The test acts on the `code` line, never
/// on time.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_sign_in_given_up_or_failed_takes_its_cli_and_group_with_it() {
    use hgl_ai_kit::adaptor::proc::alive;
    use hgl_ai_seat_claude::claude::{Config, login};
    let pid = |f: &Path| -> i32 { std::fs::read_to_string(f).unwrap().trim().parse().unwrap() };
    for given_up in [true, false] {
        let h = Host::new();
        let cfg = Config::load(&h.host_file, &Default::default()).unwrap();
        let dir = cfg.logins.create("claude-b").unwrap();
        std::fs::write(dir.join("helper"), "").unwrap();
        fifo(&dir.join("detached"));
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let mut tx = Some(tx);
        let mut shown = Vec::new();
        let out = |v: &Value| {
            shown.push(v.clone());
            if v["line"] == "code" {
                tx.take().map(|t| t.send(()));
            }
        };
        let err = if given_up {
            let give_up = async {
                let _ = rx.await;
            };
            login::login(
                &cfg,
                "claude-b",
                "pasted",
                give_up,
                out,
                std::future::pending(),
            )
            .await
        } else {
            // No code comes: the end of the input, once the address is shown.
            let pasted = async {
                let _ = rx.await;
                None
            };
            login::login(
                &cfg,
                "claude-b",
                "pasted",
                std::future::pending(),
                out,
                pasted,
            )
            .await
        }
        .unwrap_err();
        let want = if given_up { "timed-out" } else { "refused" };
        assert_eq!(err.code, Some(want), "{err:?}");
        assert_eq!(shown.len(), 1);
        assert!(!alive(pid(&dir.join("login.pid"))), "the CLI is gone");
        assert!(!alive(pid(&dir.join("helper.pid"))), "its group is gone");
        assert!(
            !alive(pid(&dir.join("detached.pid"))),
            "its detached helper is gone by marker"
        );
        assert!(!dir.join(".credentials.json").exists());
        assert!(!sign_in_left(&dir));
    }
}

/// Review r26 4: `usage` has no exit 2, also for what the kit's parse refuses, and takes
/// `--account=NAME` as the other commands take their flags.
#[test]
fn usage_fails_with_its_reason_and_reads_flag_equals_value() {
    let h = Host::new();
    let out = h.call(
        &["usage", "--json", "--request", "/nonexistent/req.json"],
        b"",
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(out.result()["error"].is_string());
    let out = h.call(&["usage", "--account=claude-a", "--json"], b"");
    assert_eq!((out.code, &out.result()["code"]), (1, &json!("no-login")));
    h.signed_in("claude-a");
    let out = h.call(&["usage", "--account=claude-a", "--json"], b"");
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
}

/// Review r28 3: the session's tag is written before `started` goes out, so a run that is
/// ended from outside after it (cap's hard limit) leaves its session named: it exports by
/// its name, and forgetting it marks it. The test acts on the `started` line, not on time.
#[test]
fn a_run_ended_from_outside_after_started_leaves_its_session_named() {
    use std::io::BufRead as _;
    let h = Host::new();
    h.signed_in("claude-a");
    let binding_file = h.binding_file(1);
    let mut child = Command::new(support::binary())
        .args([
            "run",
            "--account",
            "claude-a",
            "--serves",
            "impl-demo#12",
            "--binding",
            binding_file.to_str().unwrap(),
            "--cwd",
            h.cwd.to_str().unwrap(),
            "--model",
            OPUS,
            "--host-file",
            h.host_file.to_str().unwrap(),
        ])
        .current_dir(&h.root)
        .env_remove("CLAUDE_CONFIG_DIR")
        .envs(ENV)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"hang").unwrap();
    let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut first = String::new();
    stdout.read_line(&mut first).unwrap();
    let started: Value = serde_json::from_str(&first).unwrap();
    assert_eq!(started["line"], "started", "{first}");
    let id = started["session_id"].as_str().unwrap().to_string();

    // Ended from outside: the adaptor, and the CLI's group, killed.
    let dir = h.where_("claude-a", 1);
    let cli: i32 = std::fs::read_to_string(dir.join("run.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    // SAFETY: the stand-in leads its own process group (setsid); nothing else is in it.
    unsafe { libc::killpg(cli, libc::SIGKILL) };

    let name = "claude-opus-5-5-[impl-demo#12]";
    let tag: Value =
        serde_json::from_slice(&std::fs::read(dir.join("hgl-session.json")).unwrap()).unwrap();
    assert_eq!(
        (tag["name"].as_str(), tag["id"].as_str()),
        (Some(name), Some(id.as_str()))
    );
    let bundle = h.root.join("killed.jsonl");
    let export = |session: &str| {
        h.request(
            "export",
            json!({"account": "claude-a", "binding": binding(1), "session": session,
                   "out": bundle.to_string_lossy()}),
        )
    };
    assert_eq!(export(name).code, 0);
    assert_eq!(
        h.request(
            "forget",
            json!({"account": "claude-a", "binding": binding(1)})
        )
        .code,
        0
    );
    assert_eq!(export(name).result()["code"], "forgotten");
    assert_eq!(export(&id).result()["code"], "forgotten");
}
