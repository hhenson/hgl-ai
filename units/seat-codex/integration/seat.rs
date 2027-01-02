//! The integration tier: the built `seat-codex`, with the stand-in of the `codex`
//! CLI (`tests/stand-in/codex`). No test starts the real CLI, signs in or reads a
//! login of the fleet. Each waits on the program's exit, never on time.
#![cfg(feature = "integration")]

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use hgl_ai_kit::testing::player::Contracts;
use serde_json::{Value, json};

#[path = "examples/mod.rs"]
mod examples;

fn binary() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap();
    if dir.ends_with("tests") {
        return dir.parent().unwrap().join("bin/seat-codex");
    }
    env!("CARGO_BIN_EXE_seat-codex").into()
}

const MODEL: &str = "gpt-5";
const OTHER: &str = "gpt-5-mini";

#[cfg(target_os = "macos")]
struct Seatbelt {
    params: Vec<(String, PathBuf)>,
    profile: String,
}

/// Each [`Host`] shares this, and [`Host::alone`] has it to itself. A run under Landlock
/// cannot read the environment of a process outside its domain. One of another test that is
/// of the same control group and younger than the run could be of the run for all that the
/// kit can tell, so the run rightly reports no verified end (#3020, #6436). This keeps out
/// the processes of this program only: see [`only_unread`] for those of others.
static PROCESSES: RwLock<()> = RwLock::new(());

struct Host {
    _dir: tempfile::TempDir,
    root: PathBuf,
    host_file: PathBuf,
    cwd: PathBuf,
    #[cfg(target_os = "macos")]
    within: Option<Seatbelt>,
    // Last, so that they are released last.
    _shared: Option<RwLockReadGuard<'static, ()>>,
    _alone: Option<RwLockWriteGuard<'static, ()>>,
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
    /// A test has one at a time: a second could wait for ever behind [`Host::alone`].
    fn new() -> Self {
        let shared = PROCESSES.read().unwrap_or_else(PoisonError::into_inner);
        Self::with(Some(shared), None)
    }

    /// A host while no other test has one, and so none has a process.
    fn alone() -> Self {
        let alone = PROCESSES.write().unwrap_or_else(PoisonError::into_inner);
        Self::with(None, Some(alone))
    }

    fn with(
        shared: Option<RwLockReadGuard<'static, ()>>,
        alone: Option<RwLockWriteGuard<'static, ()>>,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let stand_in = examples::data("codex");
        let host_file = root.join("host.toml");
        std::fs::write(
            &host_file,
            format!(
                "[seat-codex]\nlogins = \"{}\"\nprogram = \"{}\"\nhost = \"test-host\"\n",
                root.join("logins").display(),
                stand_in.display()
            ),
        )
        .unwrap();
        let cwd = root.join("work/src");
        std::fs::create_dir_all(&cwd).unwrap();
        Host {
            _dir: dir,
            root,
            host_file,
            cwd,
            #[cfg(target_os = "macos")]
            within: None,
            _shared: shared,
            _alone: alone,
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

    /// Add `line` to the adaptor's table of the host file.
    fn set(&self, line: &str) {
        let text = std::fs::read_to_string(&self.host_file).unwrap();
        std::fs::write(&self.host_file, format!("{text}{line}\n")).unwrap();
    }

    fn program(&self) -> Command {
        #[cfg(target_os = "macos")]
        if let Some(sb) = &self.within {
            let mut outer = Command::new("/usr/bin/sandbox-exec");
            for (key, path) in &sb.params {
                let mut def = std::ffi::OsString::from(format!("{key}="));
                def.push(path);
                outer.arg("-D").arg(def);
            }
            outer.args(["-p", &sb.profile]).arg(binary());
            return outer;
        }
        Command::new(binary())
    }

    /// Run the program with `args`, `input` on stdin, and wait for its exit.
    fn call(&self, args: &[&str], input: &[u8]) -> Out {
        let mut child = self
            .program()
            .args(args)
            .arg("--host-file")
            .arg(&self.host_file)
            .current_dir(&self.root)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &self.root)
            .env("CODEX_HOME", self.root.join("wrong-login"))
            .env("OPENAI_API_KEY", "fixture")
            .env("CODEX_API_KEY", "fixture")
            .env("HGL_AI_HUB_CREDENTIAL", "fixture")
            .envs(ENV)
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
        check_contract(args, input, &out);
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
        use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
        let dir = self.root.join("logins").join(account);
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .unwrap();
        let auth = dir.join("auth.json");
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&auth)
            .unwrap()
            .write_all(include_bytes!("../fixtures/codex-auth.synthetic.json"))
            .unwrap();
        std::fs::set_permissions(&auth, std::fs::Permissions::from_mode(0o600)).unwrap();
        let day = dir.join("sessions/2026/11/27");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::write(
            day.join("rollout-example.jsonl"),
            include_bytes!("../fixtures/codex-rollout.jsonl"),
        )
        .unwrap();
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

/// The contract tier (#2484, Done when), on what the program wrote: each call of a
/// seat command, as its contract's record (`args`, what the run was given, its `lines`,
/// its `result`, its `exit`), passes the schema by the kit's `Contracts::check`.
fn check_contract(args: &[&str], input: &[u8], out: &Out) {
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
    let mut contracts = Contracts::open(&examples::roots()).unwrap();
    let errors = contracts.check(&id, &record);
    assert!(errors.is_empty(), "{id}: {record}: {errors:?}");
}

fn file(dir: &Path, id: &str) -> PathBuf {
    dir.join("sessions/2026/11/27")
        .join(format!("rollout-2026-11-27T17-00-36-{id}.jsonl"))
}
fn session_text(dir: &Path, id: &str) -> String {
    std::fs::read_to_string(file(dir, id)).unwrap()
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
    h.signed_in("codex-a");
    let out = h.run("codex-a", 1, MODEL, None, "do the task");
    assert_eq!(
        kinds(&out),
        ["started", "usage", "result"],
        "{}",
        out.stdout
    );
    let r = out.result();
    let id = r["session_id"].as_str().unwrap();
    assert_eq!(out.lines[0]["session_id"], id);
    assert_eq!(out.lines[1]["input_tokens"], 15954);
    assert_eq!(r["result_ok"], true);
    assert_eq!(r["ended"], json!({"kind": "exited", "status": 0}));
    assert_eq!(r["activity"], true);
    assert_eq!(r["output_tokens"], 5);
    let dir = h.where_("codex-a", 1);
    assert!(file(&dir, id).is_file());
    let tag: Value =
        serde_json::from_slice(&std::fs::read(dir.join("hgl-session.json")).unwrap()).unwrap();
    assert_eq!(tag["name"], "gpt-5-[impl-demo#12]");

    // The session's name continues it.
    let again = h.run("codex-a", 1, MODEL, Some("gpt-5-[impl-demo#12]"), "go on");
    assert_eq!(again.result()["session_id"], id);
    assert!(session_text(&dir, id).contains(&format!("turn 2 of {id}")));
}

#[test]
fn the_configured_prompt_limit_is_checked_before_starting_codex() {
    let h = Host::new();
    h.signed_in("codex-a");
    h.set("max_prompt = 2");
    let over = h.run("codex-a", 1, MODEL, None, "é!");
    assert_eq!(kinds(&over), ["result"]);
    assert_eq!(over.result()["ended"]["kind"], "cannot-start");
    assert_eq!(
        over.result()["error"],
        "Codex prompt is 3 bytes, over the max_prompt limit of 2 bytes"
    );
    let at = h.run("codex-a", 1, MODEL, None, "é");
    assert_eq!(at.code, 0, "{}", at.stdout);
    assert_eq!(at.lines[0]["line"], "started");
}

#[test]
fn the_runtime_limit_counts_characters_even_when_their_bytes_differ() {
    let h = Host::new();
    h.signed_in("codex-a");
    h.set("max_prompt_chars = 2");
    let over = h.run("codex-a", 1, MODEL, None, "éé!");
    assert_eq!(kinds(&over), ["result"]);
    assert_eq!(over.result()["ended"]["kind"], "cannot-start");
    assert_eq!(
        over.result()["error"],
        "Codex prompt is 3 characters, over the max_prompt_chars limit of 2 characters"
    );
    let at = h.run("codex-a", 1, MODEL, None, "éé");
    assert_eq!(at.code, 0, "{}", at.stdout);
    assert_eq!(at.lines[0]["line"], "started");
}

#[test]
fn a_cli_failure_before_the_first_answer_reports_only_the_error() {
    let h = Host::new();
    h.signed_in("codex-a");
    let out = h.run("codex-a", 1, MODEL, None, "early-error");
    assert_eq!(kinds(&out), ["result"]);
    let error = "Error: turn/start failed: input rejected";
    assert_eq!(out.result()["error"], error);
    assert!(out.stderr.contains(error));
    for output in [&out.stdout, &out.stderr] {
        assert!(!output.contains("early-error"));
        assert!(!output.contains("acct-fixture-0001"));
    }
}

#[test]
fn a_terminal_multiline_error_takes_precedence_over_a_warning() {
    let h = Host::new();
    h.signed_in("codex-a");
    let out = h.run("codex-a", 1, MODEL, None, "multiline-error");
    let error = "failed to start turn\nnetwork error\nconnection refused";
    assert_eq!(out.result()["error"], error);
    assert!(out.stderr.contains(error));
}

#[test]
fn a_quota_echo_cannot_supply_a_retry_interval() {
    let h = Host::new();
    h.signed_in("codex-a");
    let prompt = "You've hit your usage limit. Try again in 31415 seconds.";
    let out = h.run("codex-a", 1, MODEL, None, prompt);
    assert_eq!(out.result()["quota"], true);
    assert_eq!(out.result()["error"], "You've hit your usage limit.");
    assert!(!out.stdout.contains("31415"));
    assert!(!out.stderr.contains("31415"));
}

#[test]
fn network_classification_uses_stderr_before_and_after_an_answer() {
    let h = Host::new();
    h.signed_in("codex-a");
    let dns = h.run("codex-a", 1, MODEL, None, "dns-error");
    assert_eq!(dns.result()["network"], true);
    assert_eq!(dns.result()["error"], "Error: could not resolve host");
    assert!(!dns.stdout.contains("private.example"));
    assert!(!dns.stderr.contains("private.example"));

    let reset = h.run("codex-a", 2, MODEL, None, "network-after-answer");
    assert_eq!(reset.result()["activity"], true);
    assert_eq!(reset.result()["network"], true);
    assert_eq!(reset.result()["result_ok"], Value::Null);
}

#[test]
fn a_policy_refusal_without_a_code_keeps_its_reason() {
    let h = Host::new();
    h.signed_in("codex-a");
    for (prompt, reason) in [
        ("policy", "Request blocked by policy."),
        (
            "policy-usage",
            "Request blocked by policy. This does not count toward your usage limit.",
        ),
        (
            "policy-rate",
            "Request blocked by policy, not by a rate limit.",
        ),
    ] {
        let out = h.run("codex-a", 1, MODEL, None, prompt);
        assert_eq!(kinds(&out), ["started", "result"]);
        assert_eq!(out.result()["refused"], true);
        assert_eq!(out.result()["quota"], false);
        assert_eq!(out.result()["rate_limit"], false);
        assert_eq!(out.result()["error"], reason);
        assert!(out.stderr.contains(reason));
    }
}

#[test]
fn an_echoed_limit_is_not_a_runtime_error() {
    let h = Host::new();
    h.signed_in("codex-a");
    let prompt = "Input exceeds the maximum length of 654321 characters.";
    let out = h.run("codex-a", 1, MODEL, None, prompt);
    assert_eq!(
        out.result()["error"],
        "Codex stopped before its first answer"
    );
    assert!(!out.stdout.contains("654321"));
    assert!(!out.stderr.contains("654321"));
}

#[test]
fn quoted_input_in_an_error_stays_out_of_both_outputs() {
    let h = Host::new();
    h.signed_in("codex-a");
    let out = h.run("codex-a", 1, MODEL, None, "confidential-project");
    assert_eq!(out.code, 1);
    assert!(!out.stdout.contains("confidential-project"));
    assert!(!out.stderr.contains("confidential-project"));
}

#[test]
fn a_content_refusal_survives_a_short_prompt_and_a_missing_login_copy() {
    let h = Host::new();
    h.signed_in("codex-a");
    let out = h.run("codex-a", 1, MODEL, None, ".");
    assert_eq!(out.result()["refused"], true);
    assert_eq!(
        out.result()["error"],
        "This content was flagged for possible cybersecurity risk."
    );
}

#[test]
fn a_spent_allowance_a_refusal_and_a_crash_are_told_apart() {
    let h = Host::new();
    h.signed_in("codex-a");

    let quota = h.run("codex-a", 1, MODEL, None, "quota");
    assert_eq!(
        kinds(&quota),
        ["started", "limit", "result"],
        "{}",
        quota.stdout
    );
    let r = quota.result();
    assert_eq!(
        (r["quota"].clone(), r["result_ok"].clone()),
        (json!(true), json!(false))
    );
    assert!(r.get("refused").is_none());
    assert_eq!(r["error"], "You've hit your usage limit.");

    let refused = h.run("codex-a", 1, MODEL, None, "refuse");
    let r = refused.result();
    assert_eq!(r["refused"], true, "{}", refused.stdout);
    assert_eq!(r["quota"], false);
    assert_eq!(r["ended"], json!({"kind": "exited", "status": 1}));

    // The provider's content refusal, after work.
    let flagged = h.run("codex-a", 1, MODEL, None, "flagged");
    let r = flagged.result();
    assert_eq!(r["refused"], true, "{}", flagged.stdout);
    assert_eq!(
        (r["activity"].clone(), r["quota"].clone()),
        (json!(true), json!(false))
    );
    assert_eq!(
        r["error"],
        "This content was flagged for possible cybersecurity risk."
    );

    let crash = h.run("codex-a", 1, MODEL, None, "crash");
    let r = crash.result();
    assert_eq!(r["result_ok"], Value::Null, "{}", crash.stdout);
    assert_eq!(r["ended"], json!({"kind": "exited", "status": 139}));
    assert!(r.get("refused").is_none() && r["quota"] == false);
}

#[test]
fn two_bindings_keep_two_copies_and_forgetting_one_keeps_the_other() {
    let h = Host::new();
    h.signed_in("codex-a");
    let one = h.run("codex-a", 1, MODEL, None, "first");
    let two = h.run("codex-a", 2, MODEL, None, "second");
    let (id1, id2) = (
        one.result()["session_id"].as_str().unwrap().to_string(),
        two.result()["session_id"].as_str().unwrap().to_string(),
    );
    let (d1, d2) = (h.where_("codex-a", 1), h.where_("codex-a", 2));
    assert_ne!(d1, d2);
    assert_eq!(
        h.run("codex-a", 1, MODEL, Some(&id2), "other").result()["ended"]["kind"],
        "cannot-start"
    );
    assert_eq!(
        h.run("codex-a", 1, OTHER, Some(&id1), "model").result()["ended"]["kind"],
        "cannot-start"
    );
    assert!(file(&d1, &id1).is_file() && !file(&d1, &id2).exists());
    assert!(file(&d2, &id2).is_file() && !file(&d2, &id1).exists());

    let forgot = h.request(
        "forget",
        json!({"account": "codex-a", "binding": binding(1)}),
    );
    assert_eq!(
        (forgot.code, forgot.result().clone()),
        (0, json!({"forgotten": true}))
    );
    assert!(!file(&d1, &id1).exists());
    assert!(file(&d2, &id2).is_file(), "the other binding's copy stays");
    let again = h.request(
        "forget",
        json!({"account": "codex-a", "binding": binding(1)}),
    );
    assert_eq!(again.result(), &json!({"forgotten": false}));

    // A forgotten session is not continued; the other one is.
    let gone = h.run("codex-a", 1, MODEL, Some(&id1), "go on");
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
        json!({"account": "codex-a", "binding": binding(1), "session": id1,
               "out": h.root.join("b.jsonl").to_string_lossy()}),
    );
    assert_eq!(
        (export.code, &export.result()["code"]),
        (1, &json!("forgotten"))
    );
    let kept = h.run("codex-a", 2, MODEL, Some(&id2), "go on");
    assert_eq!(kept.result()["session_id"], id2.as_str());
    assert_eq!(kept.code, 0);

    // hgl-ai#4125: its transcript can still be read, until its time is up.
    let ended = h.root.join("logins/codex-a/sessions/.ended");
    let list = || {
        std::fs::read_dir(&ended)
            .unwrap()
            .map(|e| e.unwrap().path())
    };
    let transcript = list()
        .next()
        .unwrap()
        .join(file(&d1, &id1).file_name().unwrap());
    let text = std::fs::read_to_string(transcript).unwrap();
    assert!(text.contains(&id1), "{text}");
    h.set("keep_transcripts = \"0d\"");
    h.where_("codex-a", 2);
    assert_eq!(list().count(), 0);
}

/// hgl-ai#7496: the next session of a binding has the name of the forgotten one.
#[test]
fn a_fresh_session_goes_on_by_the_name_of_a_forgotten_one() {
    let h = Host::new();
    h.signed_in("codex-a");
    let id = |out: &Out| out.result()["session_id"].as_str().unwrap().to_owned();
    let old = id(&h.run("codex-a", 1, MODEL, None, "first"));
    let req = json!({"account": "codex-a", "binding": binding(1)});
    assert_eq!(h.request("forget", req.clone()).code, 0);
    let new = id(&h.run("codex-a", 1, MODEL, None, "second"));
    assert_ne!(new, old);

    let name = format!("{MODEL}-[impl-demo#12]");
    let by_name = h.run("codex-a", 1, MODEL, Some(&name), "go on");
    assert_eq!(by_name.code, 0, "{}", by_name.stdout);
    assert_eq!(id(&by_name), new);
    let export = |session: &str| {
        let mut req = req.clone();
        req["session"] = session.into();
        req["out"] = h.root.join("bundle").to_str().unwrap().into();
        h.request("export", req)
    };
    assert_eq!(export(&name).code, 0);
    assert_eq!(export(&old).result()["code"], "forgotten");
}

/// #4824: the triage control seat, which has no topic, has a directory of its own.
#[test]
fn where_and_forget_take_a_control_seat_without_a_topic() {
    let h = Host::new();
    h.signed_in("codex-a");
    let req = json!({"account": "codex-a",
                     "binding": {"seat": {"kind": "control", "name": "triage"}, "number": 1}});
    let out = h.request("where", req.clone());
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let dir = PathBuf::from(out.result()["dir"].as_str().unwrap());
    assert!(dir.ends_with("sessions/control.triage.1"), "{dir:?}");
    assert!(dir.is_dir());

    let out = h.request("forget", req);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.result(), &json!({"forgotten": true}));
    assert!(!dir.exists());
}

#[test]
fn export_protects_sibling_logins_and_refuses_a_truncated_rollout() {
    let h = Host::new();
    h.signed_in("codex-a");
    let sibling = h.signed_in("codex-b");
    let alias = h.root.join("alias");
    std::os::unix::fs::symlink(&sibling, &alias).unwrap();
    let first = h.run("codex-a", 1, MODEL, None, "first");
    let id = first.result()["session_id"].as_str().unwrap();
    let export = |out: &Path| {
        h.request(
            "export",
            json!({
                "account":"codex-a","binding":binding(1),"session":id,"out":out
            }),
        )
    };
    for path in ["auth.json", "sessions/2026/11/27/rollout-example.jsonl"] {
        let dest = sibling.join(path);
        let before = std::fs::read(&dest).unwrap();
        for out in [&dest, &alias.join(path)] {
            assert_eq!(export(out).code, 1);
            assert_eq!(std::fs::read(&dest).unwrap(), before);
        }
    }
    let mut rollout = std::fs::OpenOptions::new()
        .append(true)
        .open(file(&h.where_("codex-a", 1), id))
        .unwrap();
    rollout.write_all(b"{").unwrap();
    let bundle = h.root.join("bundle");
    let failed = export(&bundle);
    assert_eq!(failed.code, 1);
    assert_eq!(failed.result()["code"], "no-session");
    assert!(!bundle.exists());
}

/// Item 12 of the #2416 ruling: a session replayed to another model of the same
/// runtime, two models on one account.
#[test]
fn a_session_is_replayed_to_another_model_on_one_account() {
    let h = Host::new();
    h.signed_in("codex-a");
    let first = h.run("codex-a", 1, MODEL, None, "do the task");
    let id = first.result()["session_id"].as_str().unwrap().to_string();

    let bundle = h.root.join("bundle.jsonl");
    let export = h.request(
        "export",
        json!({"account": "codex-a", "binding": binding(1),
               "session": "gpt-5-[impl-demo#12]", "out": bundle.to_string_lossy()}),
    );
    assert_eq!(export.code, 0, "{}{}", export.stdout, export.stderr);
    let tags = export.result()["tags"].clone();
    assert_eq!(
        tags,
        json!({"runtime": "codex", "runtime_version": "0.172.0", "model": MODEL, "account": "codex-a"})
    );
    let bytes = std::fs::read(&bundle).unwrap();
    assert_eq!(export.result()["bytes"], bytes.len());
    assert_eq!(export.result()["sha256"].as_str().unwrap().len(), 64);

    let accepts = h.request(
        "accepts",
        json!({"tags": tags, "account": "codex-a", "model": OTHER}),
    );
    assert_eq!(accepts.result(), &json!({"levels": ["task-only"]}));

    let import = h.request(
        "import",
        json!({"account": "codex-a", "binding": binding(2), "level": "replay",
               "in": bundle.to_string_lossy(), "tags": tags, "model": OTHER}),
    );
    assert_eq!(import.code, 0, "{}{}", import.stdout, import.stderr);
    let name = "gpt-5-mini-[impl-demo#12]";
    assert_eq!(
        import.result(),
        &json!({"session": name, "level": "replay"})
    );
    // At full the model is the tags'; another model is refused.
    let full = h.request(
        "import",
        json!({"account": "codex-a", "binding": binding(3), "level": "full",
               "in": bundle.to_string_lossy(), "tags": tags, "model": OTHER}),
    );
    assert_eq!(
        (full.code, &full.result()["code"]),
        (1, &json!("not-accepted"))
    );

    let next = h.run("codex-a", 2, OTHER, Some(name), "go on");
    assert_eq!(next.code, 0, "{}", next.stdout);
    let new = next.result()["session_id"].as_str().unwrap();
    assert_ne!(new, id, "a replay is a new session");
    // The stand-in saw the first session's turn as history.
    let dir = h.where_("codex-a", 2);
    let text = session_text(&dir, new);
    assert!(text.contains(&format!("turn 2 of {new}")), "{text}");
    // The replayed history, before this turn's: the text alone, for the new model.
    let replayed: Vec<Value> = text
        .lines()
        .take(3)
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(replayed[0]["payload"]["id"], new);
    assert_eq!(replayed[0]["payload"]["model"], OTHER);
    assert_eq!(replayed[1]["payload"]["content"][0]["text"], "prompt 1");
    assert_eq!(
        replayed[2]["payload"]["content"],
        json!([{"type":"output_text","text":format!("turn 1 of {id}")}])
    );
    assert!(!replayed.iter().any(|v| v.to_string().contains("discard")));
    assert_eq!(
        std::fs::read(file(&h.where_("codex-a", 1), &id)).unwrap(),
        bytes
    );
    // The first binding's copy is as it was.
    assert_eq!(std::fs::read(&bundle).unwrap(), bytes);
}

#[test]
fn a_run_without_its_account_serves_or_binding_writes_a_result_that_cannot_start() {
    let h = Host::new();
    h.signed_in("codex-a");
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
            MODEL,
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
    let req = json!({"account": "codex-z", "binding": binding(1)});
    for verb in ["where", "forget"] {
        let out = h.request(verb, req.clone());
        assert_eq!(
            (out.code, &out.result()["code"]),
            (1, &json!("no-login")),
            "{verb}"
        );
    }
}

#[test]
fn usage_is_the_logins_record_or_why_there_is_none() {
    let h = Host::new();
    let missing = h.call(&["usage", "--account", "codex-a", "--json"], b"");
    assert_eq!(
        (missing.code, &missing.result()["code"]),
        (1, &json!("no-login"))
    );
    let login = h.signed_in("codex-a");
    let out = h.call(&["usage", "--account", "codex-a", "--json"], b"");
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let r = out.result();
    assert_eq!(r["runtime"], "codex");
    assert_eq!(r["login"], "codex-a");
    assert_eq!(r["host"], "test-host");
    assert_eq!(r["plan"], "promax");
    assert_eq!(r["account"].as_str().unwrap().len(), 12);
    assert_eq!(r["buckets"].as_array().unwrap().len(), 1, "{r}");
    assert!(
        !out.stdout.contains("acct-fixture-0001"),
        "no account id is kept"
    );
    std::fs::remove_file(login.join("auth.json")).unwrap();
    let out = h.call(&["usage", "--account", "codex-a", "--json"], b"");
    assert_eq!(
        (out.code, &out.result()["code"]),
        (1, &json!("not-signed-in"))
    );
}

fn limits(used: u64) -> String {
    json!({"accountId": "acct-fixture-0001", "rateLimits": {
        "limitId": "codex", "limitName": null, "planType": "pro", "rateLimitReachedType": null,
        "primary": {"usedPercent": used, "windowDurationMins": 10080, "resetsAt": 1796365025},
        "secondary": null,
    }})
    .to_string()
}

/// #3019: the current limits need no turn, replace a spent reading, and never make an
/// old one look fresh where the CLI does not give them.
#[test]
fn usage_asks_for_the_current_limits_and_keeps_an_old_readings_time() {
    let h = Host::new();
    let login = h.signed_in("codex-a");
    let usage = || h.call(&["usage", "--account", "codex-a", "--json"], b"");
    let rollout = login.join("sessions/2026/11/27/rollout-example.jsonl");
    let old = std::fs::read_to_string(&rollout).unwrap();
    std::fs::remove_dir_all(login.join("sessions")).unwrap();

    // A new login: no reading without an answer, and the CLI's own text stays out.
    let none = usage();
    assert_eq!(none.code, 1, "{}", none.stdout);
    assert!(!format!("{}{}", none.stdout, none.stderr).contains("private.example"));
    std::fs::write(login.join("limits.json"), limits(3)).unwrap();
    let new = usage();
    assert_eq!(new.code, 0, "{}{}", new.stdout, new.stderr);
    assert_eq!(new.result()["buckets"][0]["used_pct"], 3.0);
    assert_eq!(new.result()["source_age_s"], 0);

    // A rollout that says the account is spent, and a limit that was reset since.
    std::fs::create_dir_all(rollout.parent().unwrap()).unwrap();
    let spent = old.replace(r#""used_percent":7.0"#, r#""used_percent":100.0"#);
    assert_ne!(spent, old);
    std::fs::write(&rollout, spent).unwrap();
    assert_eq!(usage().result()["buckets"][0]["used_pct"], 3.0);

    // No answer, or another account's: the old reading at its old time.
    let other = limits(3).replace("acct-fixture-0001", "acct-fixture-0002");
    for answer in [None, Some(other)] {
        match answer {
            Some(text) => std::fs::write(login.join("limits.json"), text).unwrap(),
            None => std::fs::remove_file(login.join("limits.json")).unwrap(),
        }
        let old = usage();
        assert_eq!(old.code, 0, "{}{}", old.stdout, old.stderr);
        assert_eq!(old.result()["buckets"][0]["used_pct"], 100.0);
        assert_eq!(old.result()["observed_at"], "20261127T171650Z");
        assert_ne!(old.result()["source_age_s"], 0);
    }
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
    call: impl AsyncFnOnce(&hgl_ai_seat_codex::codex::Config) -> T,
) -> T {
    let mut ctx = hgl_ai_kit::command::Ctx::default();
    ctx.env.insert("HOME".into(), h.root.clone().into());
    ctx.env.insert("PATH".into(), "/usr/bin:/bin".into());
    let mut cfg = hgl_ai_seat_codex::codex::Config::load(&h.host_file, &ctx).unwrap();
    cfg.limits.kill_grace = std::time::Duration::ZERO;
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

/// #3019: a server that never answers is killed with its helper at the time limit, and
/// the old reading is given.
#[tokio::test]
async fn an_unanswered_limits_call_takes_its_group_with_it() {
    let h = Host::new();
    let login = h.signed_in("codex-a");
    let _open = held_fifo(&h.root.join("helper"));
    let record = at_its_limit(&h, async |cfg| {
        hgl_ai_seat_codex::codex::usage::collect(cfg, &login, "codex-a").await
    })
    .await
    .unwrap();
    assert_eq!(record.observed_at, "20261127T171650Z");
    assert_groups_gone(&h, 1);
}

/// #3020: the CLI's exit ends each check, although a helper in its group still holds the
/// output, and the helper goes with it. So it does where the CLI never answers.
#[tokio::test]
async fn a_check_ends_with_its_cli_and_takes_its_group_with_it() {
    let h = Host::new();
    let _open = held_fifo(&h.root.join("helper"));
    let describe = h.call(&["describe", "--json"], b"");
    assert_eq!(
        describe.result()["version"],
        "0.172.0",
        "{}",
        describe.stdout
    );
    assert_groups_gone(&h, 1);
    let version = at_its_limit(&h, async |cfg| hgl_ai_seat_codex::codex::version(cfg).await).await;
    let why = version.unwrap_err().why;
    assert_eq!(why, "the CLI's version was not given in time");
    assert_groups_gone(&h, 1);
}

#[test]
fn describe_and_health_read_the_cli() {
    let h = Host::new();
    let out = h.call(&["describe", "--json"], b"");
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let r = out.result();
    assert_eq!(r["runtime"], "codex");
    assert_eq!(r["version"], "0.172.0");
    assert_eq!(r["proven"], json!([]));
    assert_eq!(
        r["login_dir"],
        json!({"available":true,"how":"env","name":"CODEX_HOME"})
    );
    assert_eq!(r["fork"], false);
    let health = h.call(&["health", "--json"], b"");
    assert_eq!(health.code, 0, "{}{}", health.stdout, health.stderr);
    assert_eq!(health.result()["unit"], "seat-codex");
    // hgl-ai#4125: the time in force is shown, and a bad one stops nothing.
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
    use std::os::unix::fs::PermissionsExt as _;
    let h = Host::new();
    let auth = h.signed_in("codex-a").join("auth.json");
    assert_eq!(auth.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    let base = std::fs::read_to_string(&h.host_file).unwrap();
    let set = |extra: &str| {
        std::fs::write(&h.host_file, format!("{base}{extra}\n")).unwrap();
    };

    let valid = r#"usage_timeout = "45s"
login_timeout = "10m"
cleanup_timeout = "9s"
drain_timeout = "4s""#;
    set(valid);
    assert_eq!(h.call(&["describe", "--json"], b"").code, 0);
    let health = h.call(&["health", "--json"], b"");
    assert_eq!(health.code, 0, "{}{}", health.stdout, health.stderr);
    let timeouts = "usage_timeout 45s, login_timeout 600s, cleanup_timeout 9s, drain_timeout 4s";
    assert!(health.stdout.contains(timeouts), "{}", health.stdout);

    let bad = r#"usage_timeout = "soon"
login_timeout = "0s"
cleanup_timeout = "0s"
drain_timeout = "soon""#;
    set(bad);
    let health = h.call(&["health", "--json"], b"");
    assert_eq!(health.code, 0, "{}{}", health.stdout, health.stderr);
    for part in [
        "usage_timeout: not a duration",
        "login_timeout: not a positive duration",
        "cleanup_timeout: not a positive duration",
        "drain_timeout: not a duration",
        timeouts,
    ] {
        assert!(health.stdout.contains(part), "{}: {part}", health.stdout);
    }
    assert_eq!(h.call(&["describe", "--json"], b"").code, 0);
    assert_eq!(h.run("codex-a", 1, MODEL, None, "do the task").code, 0);
}

#[test]
fn device_sign_in_uses_the_selected_login() {
    let h = Host::new();
    let req = json!({"account":"codex-b","by":"device"});
    let out = h.request("login", req.clone());
    assert_eq!(out.code, 0, "{}", out.stdout);
    assert_eq!(
        out.lines[0],
        json!({"line":"code","address":"https://login.example/codex/device","code":"ABCD-EFGH"})
    );
    assert_eq!(
        out.result(),
        &json!({"account":"codex-b","signed_in":true,"code":"ABCD-EFGH"})
    );
    assert_eq!(h.run("codex-b", 1, MODEL, None, "test").code, 0);
    let dir = h.root.join("logins/codex-b");
    std::fs::write(dir.join("code-first"), "").unwrap();
    let reversed = h.request("login", req.clone());
    assert_eq!(reversed.code, 0);
    assert_eq!(reversed.lines, out.lines);
    std::fs::write(h.root.join("logins/codex-b/refuse"), "").unwrap();
    assert_eq!(h.request("login", req).result()["code"], "refused");
}

#[test]
fn successful_cli_without_a_new_file_cannot_reuse_a_stale_login() {
    let h = Host::new();
    let dir = h.signed_in("codex-b");
    let old = std::fs::read(dir.join("auth.json")).unwrap();
    std::fs::write(dir.join("no-write"), "").unwrap();
    let out = h.request("login", json!({"account":"codex-b","by":"device"}));
    assert_eq!(out.code, 1);
    assert_eq!(out.result()["code"], "refused");
    assert_eq!(std::fs::read(dir.join("auth.json")).unwrap(), old);
}

#[test]
fn a_refused_login_reaps_a_helper_with_closed_pipes() {
    let h = Host::new();
    let dir = h.signed_in("codex-b");
    fifo(&dir.join("helper"));
    let out = h.request("login", json!({"account":"codex-b","by":"device"}));
    assert_eq!(out.result()["code"], "refused");
    let pid = std::fs::read_to_string(dir.join("helper.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(!hgl_ai_kit::adaptor::proc::alive(pid));
}

#[test]
fn a_failed_tag_rename_gives_no_session_evidence() {
    let h = Host::new();
    h.signed_in("codex-a");
    let dir = h.where_("codex-a", 1);
    std::fs::create_dir(dir.join("hgl-session.json")).unwrap();
    let out = h.run("codex-a", 1, MODEL, None, "first");
    assert_eq!(out.code, 1);
    assert_eq!(out.result()["ended"]["status"], 0);
    assert_eq!(out.result()["result_ok"], false);
    assert!(out.result()["error"].as_str().unwrap().contains("tag"));
    assert!(!kinds(&out).contains(&"started"));
    assert!(out.result().get("session_id").is_none());
}

/// #2395: the capture is no line of `run`; a file holds it, and the result names it.
#[test]
fn a_capture_is_a_file_that_the_result_names() {
    let h = Host::new();
    h.signed_in("codex-a");
    let binding = h.binding_file(1);
    let args = [
        "run",
        "--account",
        "codex-a",
        "--serves",
        "impl-demo#12",
        "--binding",
        binding.to_str().unwrap(),
        "--cwd",
        h.cwd.to_str().unwrap(),
        "--model",
        MODEL,
        "--capture",
    ];
    let out = h.call(&args, b"use a tool");
    assert_eq!(out.code, 0, "{}", out.stdout);
    assert_eq!(kinds(&out), ["started", "usage", "result"]);
    let file = PathBuf::from(out.result()["capture"].as_str().unwrap());
    use std::os::unix::fs::PermissionsExt as _;
    assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    assert!(file.starts_with(h.where_("codex-a", 1)));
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
    let plain = h.run("codex-a", 1, MODEL, None, "use a tool");
    assert!(plain.result().get("capture").is_none());
    let swapped = h.call(&args, b"swap-captures");
    assert!(file.parent().unwrap().is_symlink());
    assert!(swapped.result().get("capture").is_none());
    assert_eq!(h.cwd.read_dir().unwrap().count(), 0);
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
    let usage = ["usage", "--account", "codex-a", "--json"];
    assert_eq!(exits(&h.call(&usage, b"")), (1, code("no-login")));
    let login = h.signed_in("codex-a");
    assert_eq!(h.call(&usage, b"").code, 0);
    std::fs::rename(login.join("auth.json"), h.root.join("saved")).unwrap();
    assert_eq!(exits(&h.call(&usage, b"")), (1, code("not-signed-in")));
    std::fs::rename(h.root.join("saved"), login.join("auth.json")).unwrap();
    assert_eq!(h.call(&["usage", "--json"], b"").code, 1);

    // login: pasted sign-in is unavailable.
    let pasted = h.request("login", json!({"account":"codex-b","by":"pasted"}));
    assert_eq!(exits(&pasted), (1, code("not-available")));
    bad("login");

    // run: 0 and 1.
    let ok = h.run("codex-a", 1, MODEL, None, "do the task");
    assert_eq!(ok.code, 0);
    assert_eq!(h.run("codex-a", 1, MODEL, None, "quota").code, 1);

    // where, forget: 0, 1 no-login, 1 without a code (a login directory with mode 0755), 2.
    let open = h.signed_in("codex-open");
    std::fs::set_permissions(&open, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    for verb in ["where", "forget"] {
        let b = if verb == "forget" { 9 } else { 1 };
        assert_eq!(
            h.request(verb, json!({"account": "codex-a", "binding": binding(b)}))
                .code,
            0
        );
        let none = h.request(verb, json!({"account": "codex-z", "binding": binding(1)}));
        assert_eq!(exits(&none), (1, code("no-login")));
        let out = h.request(
            verb,
            json!({"account": "codex-open", "binding": binding(1)}),
        );
        assert_eq!(exits(&out), (1, None));
        bad(verb);
    }

    // export: 0, 1 no-session, 1 forgotten, 2.
    let bundle = h.root.join("arm-bundle.jsonl");
    let export = |session: &str, b: u64| {
        h.request(
            "export",
            json!({"account": "codex-a", "binding": binding(b), "session": session,
                   "out": bundle.to_string_lossy()}),
        )
    };
    // The binding's session is its last run's, by its name.
    let done = export("gpt-5-[impl-demo#12]", 1);
    assert_eq!(done.code, 0);
    let tags = done.result()["tags"].clone();
    assert_eq!(
        exits(&export("no-such-session", 1)),
        (1, code("no-session"))
    );
    let forget2 = json!({"account": "codex-a", "binding": binding(2)});
    let two = h.run("codex-a", 2, MODEL, None, "second");
    h.request("forget", forget2);
    let gone = two.result()["session_id"].as_str().unwrap().to_string();
    assert_eq!(exits(&export(&gone, 2)), (1, code("forgotten")));
    bad("export");

    // accepts: 0 for its own runtime and for another vendor's (task-only), 2.
    let accepts = |tags: &Value| {
        h.request(
            "accepts",
            json!({"tags": tags, "account": "codex-a", "model": OTHER}),
        )
    };
    assert_eq!(accepts(&tags).result(), &json!({"levels": ["task-only"]}));
    let other = json!({"runtime": "claude", "runtime_version": "0.9", "model": "gpt-5",
                       "account": "codex-a"});
    assert_eq!(accepts(&other).result(), &json!({"levels": ["task-only"]}));
    // `bad-tags` is reached by tags that the schema refuses, so no record of it passes;
    // the unit tier has it (`accepts_names_task_only_alone_until_a_level_is_proven`).
    bad("accepts");

    // import: 0 full and replay, 1 not-accepted (another vendor; another model at full),
    // 1 bad-bundle, 2.
    let import = |level: &str, tags: &Value, model: &str, b: u64, file: &Path| {
        h.request(
            "import",
            json!({"account": "codex-a", "binding": binding(b), "level": level,
                   "in": file.to_string_lossy(), "tags": tags, "model": model}),
        )
    };
    assert_eq!(import("full", &tags, MODEL, 3, &bundle).code, 0);
    let pipe = h.root.join("pipe");
    fifo(&pipe);
    assert_eq!(
        exits(&import("full", &tags, MODEL, 5, &pipe)),
        (1, code("bad-bundle"))
    );
    assert_eq!(import("replay", &tags, OTHER, 4, &bundle).code, 0);
    assert_eq!(
        exits(&import("replay", &other, OTHER, 5, &bundle)),
        (1, code("not-accepted"))
    );
    assert_eq!(
        exits(&import("full", &tags, OTHER, 5, &bundle)),
        (1, code("not-accepted"))
    );
    let junk = h.root.join("junk");
    std::fs::write(&junk, "not a session").unwrap();
    assert_eq!(
        exits(&import("full", &tags, MODEL, 5, &junk)),
        (1, code("bad-bundle"))
    );
    bad("import");

    // describe 1: no CLI.
    h.set_program(&h.root.join("no-such-codex"));
    assert_eq!(
        exits(&h.call(&["describe", "--json"], b"")),
        (1, code("not-installed"))
    );
}

fn fifo(path: &Path) {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: path is a live NUL-terminated filename inside the disposable host.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
}

/// Give up on the code event while the CLI is blocked reading a FIFO.
#[tokio::test]
async fn a_cancelled_login_reaps_the_cli() {
    use hgl_ai_seat_codex::codex::{Config, login};
    let h = Host::new();
    let cfg = Config::load(&h.host_file, &Default::default()).unwrap();
    let dir = cfg.logins.create("codex-b").unwrap();
    fifo(&dir.join("block"));
    let (tx, rx) = tokio::sync::oneshot::channel();
    let mut tx = Some(tx);
    let err = login::login(
        &cfg,
        "codex-b",
        "device",
        async { rx.await.unwrap() },
        |_| tx.take().unwrap().send(()).unwrap(),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, Some("timed-out"));
    let pid = std::fs::read_to_string(dir.join("login.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(!hgl_ai_kit::adaptor::proc::alive(pid));
    assert!(!dir.join("auth.json").exists());
}

/// A sign-in that does not finish within `login_timeout` times out and kills its group.
#[tokio::test]
async fn a_timed_out_login_respects_configured_login_timeout() {
    use hgl_ai_seat_codex::codex::{Config, login};
    use std::time::Duration;
    let h = Host::new();
    h.set("login_timeout = \"45s\"");
    let mut ctx = hgl_ai_kit::command::Ctx::default();
    ctx.env.insert("HOME".into(), h.root.clone().into());
    ctx.env.insert("PATH".into(), "/usr/bin:/bin".into());
    let cfg = Config::load(&h.host_file, &ctx).unwrap();
    assert_eq!(cfg.login_timeout(), Duration::from_secs(45));
    let dir = cfg.logins.create("codex-b").unwrap();
    fifo(&dir.join("block"));
    let _open = held_fifo(&h.root.join("helper"));
    let (shown_tx, shown_rx) = tokio::sync::oneshot::channel();
    let mut shown_tx = Some(shown_tx);
    let attempt = login::login(&cfg, "codex-b", "device", login::deadline(&cfg), |line| {
        if line["line"] != "code" {
            return;
        }
        if let Some(tx) = shown_tx.take() {
            let _ = tx.send(());
        }
    });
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
    assert!(!dir.join("auth.json").exists());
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
    let out = h.call(&["usage", "--account=codex-a", "--json"], b"");
    assert_eq!((out.code, &out.result()["code"]), (1, &json!("no-login")));
    h.signed_in("codex-a");
    let out = h.call(&["usage", "--account=codex-a", "--json"], b"");
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
}

/// Review r28 3: the session's tag is written before `started` goes out, so a run that is
/// ended from outside after it (cap's hard limit) leaves its session named: it exports by
/// its name, and forgetting it marks it. The test acts on the `started` line, not on time.
#[test]
fn a_run_ended_from_outside_after_started_leaves_its_session_named() {
    use std::io::BufRead as _;
    let h = Host::new();
    h.signed_in("codex-a");
    let binding_file = h.binding_file(1);
    let mut child = Command::new(binary())
        .args([
            "run",
            "--account",
            "codex-a",
            "--serves",
            "impl-demo#12",
            "--binding",
            binding_file.to_str().unwrap(),
            "--cwd",
            h.cwd.to_str().unwrap(),
            "--model",
            MODEL,
            "--host-file",
            h.host_file.to_str().unwrap(),
        ])
        .current_dir(&h.root)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &h.root)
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
    let dir = h.where_("codex-a", 1);
    let cli: i32 = std::fs::read_to_string(dir.join("run.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    // SAFETY: the stand-in leads its own process group (setsid); nothing else is in it.
    unsafe { libc::killpg(cli, libc::SIGKILL) };

    let name = "gpt-5-[impl-demo#12]";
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
            json!({"account": "codex-a", "binding": binding(1), "session": session,
                   "out": bundle.to_string_lossy()}),
        )
    };
    assert_eq!(export(name).code, 0);
    assert_eq!(
        h.request(
            "forget",
            json!({"account": "codex-a", "binding": binding(1)})
        )
        .code,
        0
    );
    assert_eq!(export(name).result()["code"], "forgotten");
    assert_eq!(export(&id).result()["code"], "forgotten");
}

/// #5407 (#2735): an oversized imported tag is refused for both full and replay before
/// mutating the binding, preserving the prior session and tag.
#[test]
fn oversized_import_tags_are_refused_without_overwriting_the_binding() {
    let h = Host::new();
    h.signed_in("codex-a");
    let first = h.run("codex-a", 1, MODEL, None, "do the task");
    let id = first.result()["session_id"].as_str().unwrap().to_string();
    let dir = h.where_("codex-a", 1);
    let rollout = file(&dir, &id);
    let day = rollout.parent().unwrap();
    let original_rollout = std::fs::read(&rollout).unwrap();
    let original_tag = std::fs::read(dir.join("hgl-session.json")).unwrap();

    let bundle = h.root.join("bundle.jsonl");
    let exported = h.request(
        "export",
        json!({"account": "codex-a", "binding": binding(1),
               "session": id, "out": bundle.to_string_lossy()}),
    );
    assert_eq!(exported.code, 0, "{}{}", exported.stdout, exported.stderr);

    let max = hgl_ai_seat_codex::codex::session::MAX_TAG as usize;
    let versions = ["v".repeat(max), "\"".repeat(max / 2)];
    for (level, model) in [("full", MODEL), ("replay", OTHER)] {
        for version in &versions {
            let tags = json!({
                "runtime": "codex",
                "runtime_version": version,
                "model": MODEL,
                "account": "codex-a",
            });
            let out = h.request(
                "import",
                json!({
                    "account": "codex-a",
                    "binding": binding(1),
                    "level": level,
                    "in": bundle.to_string_lossy(),
                    "tags": tags,
                    "model": model,
                }),
            );
            assert_eq!(out.code, 1, "{level}: {}", out.stdout);
            assert_eq!(out.result()["code"], "not-accepted", "{level}");
            assert_eq!(std::fs::read(&rollout).unwrap(), original_rollout);
            let tag = std::fs::read(dir.join("hgl-session.json")).unwrap();
            assert_eq!(tag, original_tag);
            assert_eq!(std::fs::read_dir(day).unwrap().count(), 1);
        }
    }

    // The prior binding still resumes and exports cleanly.
    let again = h.run("codex-a", 1, MODEL, Some("gpt-5-[impl-demo#12]"), "go on");
    assert_eq!(again.result()["session_id"], id);
    let after = h.root.join("after.jsonl");
    let exported = h.request(
        "export",
        json!({"account": "codex-a", "binding": binding(1),
               "session": "gpt-5-[impl-demo#12]", "out": after.to_string_lossy()}),
    );
    assert_eq!(exported.code, 0, "{}{}", exported.stdout, exported.stderr);
}

/// #5407 (#3094): a refused call that exits before draining a large stdin still checks
/// its exit status and output without panicking on BrokenPipe.
#[test]
fn refused_calls_accept_broken_pipe_while_checking_exit_and_output() {
    let h = Host::new();
    let payload = vec![b'x'; 256 * 1024];

    let run = h.call(&["run", "--bogus"], &payload);
    assert_eq!(run.code, 1, "{}", run.stdout);
    assert_eq!(run.lines.len(), 1);
    assert_eq!(run.result()["ended"]["kind"], "cannot-start");
    assert!(run.stderr.contains("usage"), "{}", run.stderr);

    let forget = h.call(&["forget", "--bogus"], &payload);
    assert_eq!(forget.code, 2, "{}{}", forget.stdout, forget.stderr);
    assert!(forget.stdout.is_empty(), "{}", forget.stdout);
    assert!(forget.stderr.contains("usage"), "{}", forget.stderr);
}

#[test]
fn where_keeps_a_binding_refresh_when_the_login_has_no_timestamp() {
    let h = Host::new();
    let login = h.signed_in("codex-a");
    std::fs::write(
        login.join("auth.json"),
        br#"{"tokens":{"account_id":"fixture","access_token":"old"}}"#,
    )
    .unwrap();
    let copy = h.where_("codex-a", 1).join("auth.json");
    let refreshed = br#"{"tokens":{"account_id":"fixture","access_token":"new"},"last_refresh":"2026-11-27T18:00:00Z"}"#;
    std::fs::write(&copy, refreshed).unwrap();
    h.where_("codex-a", 1);
    assert_eq!(std::fs::read(copy).unwrap(), refreshed);
}

#[test]
fn usage_retires_signed_out_bindings_and_preserves_them_on_damage() {
    let h = Host::new();
    let login = h.signed_in("codex-a");
    let copy = h.where_("codex-a", 1).join("auth.json");
    let original = std::fs::read(&copy).unwrap();
    let auth = login.join("auth.json");
    let usage = || h.call(&["usage", "--account", "codex-a", "--json"], b"");

    std::fs::write(&auth, b"{").unwrap();
    let damaged = usage();
    assert_eq!(damaged.code, 1, "{}", damaged.stdout);
    assert!(
        damaged.stdout.contains("invalid login JSON"),
        "{}",
        damaged.stdout
    );
    assert_eq!(std::fs::read(&copy).unwrap(), original);

    std::fs::write(&auth, b"{}").unwrap();
    let signed_out = usage();
    assert_eq!(signed_out.code, 1, "{}", signed_out.stdout);
    assert_eq!(signed_out.result()["code"], "not-signed-in");
    assert!(!copy.exists());
}

/// #5692: each binding holds a private copy of `auth.json` (no symlink to `<login>/auth.json`).
/// Renewing a Codex login while a turn runs keeps the binding readable and updates existing
/// bindings cleanly under the per-login lock, without writing into dated rollout directories,
/// without clobbering newer binding-side refreshes on routine usage polls, and failing closed
/// on ordinary permission errors while succeeding under real OS confinement.
#[test]
fn renewing_a_login_updates_bindings_while_a_turn_runs() {
    use std::io::BufRead as _;
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};

    // The confined turn below has to verify its own teardown.
    let h = Host::alone();
    let login = h.signed_in("codex-a");
    let initial = std::fs::read(login.join("auth.json")).unwrap();
    let b1 = h.where_("codex-a", 1);
    let b2 = h.where_("codex-a", 2);
    let b3 = h.where_("codex-a", 3);
    assert!(!login.join("sessions/2026/auth.json").exists());

    let assert_private_copy = |dir: &Path, expected: &[u8]| {
        let auth = dir.join("auth.json");
        let meta = std::fs::symlink_metadata(&auth).unwrap();
        assert!(meta.is_file(), "{}", auth.display());
        assert!(!meta.file_type().is_symlink(), "{}", auth.display());
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        let login_meta = std::fs::symlink_metadata(login.join("auth.json")).unwrap();
        assert_ne!(meta.ino(), login_meta.ino());
        assert_eq!(std::fs::read(&auth).unwrap(), expected);
    };

    assert_private_copy(&b1, &initial);
    assert_private_copy(&b2, &initial);
    // Simulate a legacy binding from before private copies.
    std::fs::remove_file(b3.join("auth.json")).unwrap();
    symlink(login.join("auth.json"), b3.join("auth.json")).unwrap();

    // Routine usage poll must preserve a newer binding-side CLI refresh and never write
    // credentials into the dated `sessions/2026` rollout directory.
    let cli_refreshed = concat!(
        r#"{"tokens":{"account_id":"acct-fixture-0001","access_token":"cli-newer"},"#,
        r#""last_refresh":"2026-11-27T18:00:00Z"}"#,
        "\n",
    )
    .as_bytes();
    let b2_auth = b2.join("auth.json");
    std::fs::write(&b2_auth, cli_refreshed).unwrap();
    std::fs::set_permissions(&b2_auth, std::fs::Permissions::from_mode(0o600)).unwrap();
    let usage = h.call(&["usage", "--account", "codex-a", "--json"], b"");
    assert_eq!(usage.code, 0, "{}{}", usage.stdout, usage.stderr);
    assert_eq!(std::fs::read(b2.join("auth.json")).unwrap(), cli_refreshed);
    assert!(!login.join("sessions/2026/auth.json").exists());

    let gate = b1.join("continue");
    fifo(&gate);
    let binding_file = h.binding_file(1);
    let mut child = spawn_run(&h, &binding_file, &b1, false);
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"wait-renew")
        .unwrap();
    let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut first = String::new();
    stdout.read_line(&mut first).unwrap();
    let started: Value = serde_json::from_str(&first).unwrap();
    assert_eq!(started["line"], "started", "{first}");

    // Renew the login while binding 1's turn is in progress.
    let renewed =
        b"{\"tokens\":{\"account_id\":\"acct-fixture-0001\",\"access_token\":\"renewed-token\"}}\n";
    std::fs::write(login.join("next-auth.json"), renewed).unwrap();
    let out = h.request("login", json!({"account": "codex-a", "by": "device"}));
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);

    let login_meta = std::fs::symlink_metadata(login.join("auth.json")).unwrap();
    assert!(login_meta.is_file());
    assert!(!login_meta.file_type().is_symlink());
    assert_eq!(login_meta.permissions().mode() & 0o777, 0o600);
    assert_eq!(std::fs::read(login.join("auth.json")).unwrap(), renewed);
    for dir in [&b1, &b2, &b3] {
        assert_private_copy(dir, renewed);
    }
    assert!(!login.join("sessions/2026/auth.json").exists());

    // Unblock the running turn; it reads both the pre-renewal fd and the updated path.
    std::fs::write(&gate, "\n").unwrap();
    let mut rest = String::new();
    std::io::Read::read_to_string(&mut stdout, &mut rest).unwrap();
    let status = child.wait().unwrap();
    assert!(status.success(), "{first}{rest}");
    let last: Value = serde_json::from_str(rest.lines().last().unwrap()).unwrap();
    assert_eq!(last["line"], "result", "{rest}");
    assert_eq!(last["result_ok"], true, "{rest}");
    assert_eq!(std::fs::read(b1.join("auth-before")).unwrap(), initial);
    assert_eq!(std::fs::read(b1.join("auth-after")).unwrap(), renewed);

    // Health still passes cleanly after renewal.
    let health = h.call(&["health", "--json"], b"");
    assert_eq!(health.code, 0, "{}{}", health.stdout, health.stderr);

    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        let mode = |path: &Path, m: u32| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(m)).unwrap();
        };

        // Incomplete propagation on a read-only binding fails `login`, warns in `health`,
        // preserves post-install CLI refreshes on bindings that already succeeded, and
        // recovers via retry on `usage` once permissions are restored.
        let newer = concat!(
            r#"{"tokens":{"account_id":"acct-fixture-0001","access_token":"third-token"},"#,
            r#""last_refresh":"2026-11-27T19:00:00Z"}"#,
            "\n",
        )
        .as_bytes();
        let b1_post = concat!(
            r#"{"tokens":{"account_id":"acct-fixture-0001","access_token":"b1-post"},"#,
            r#""last_refresh":"2026-11-27T20:00:00Z"}"#,
            "\n",
        )
        .as_bytes();
        std::fs::write(login.join("next-auth.json"), newer).unwrap();
        mode(&b2, 0o500);
        let partial = h.request("login", json!({"account": "codex-a", "by": "device"}));
        assert_eq!(partial.code, 1, "{}{}", partial.stdout, partial.stderr);
        assert_eq!(std::fs::read(login.join("auth.json")).unwrap(), newer);
        assert_private_copy(&b1, newer);
        assert_eq!(std::fs::read(b2.join("auth.json")).unwrap(), renewed);
        let warned = h.call(&["health", "--json"], b"");
        assert!(
            warned.stdout.contains("login codex-a bindings"),
            "{}",
            warned.stdout
        );

        // `b1` refreshes itself after the renewal; unchanged `usage` and `where` on `b1`
        // must keep `b1`'s newer copy even while `b2` is still pending.
        let b1_auth = b1.join("auth.json");
        std::fs::write(&b1_auth, b1_post).unwrap();
        mode(&b1_auth, 0o600);
        let still_pending = h.call(&["usage", "--account", "codex-a", "--json"], b"");
        assert_eq!(still_pending.code, 0, "{}", still_pending.stdout);
        assert_eq!(std::fs::read(&b1_auth).unwrap(), b1_post);
        assert_eq!(h.where_("codex-a", 1), b1);
        assert_eq!(std::fs::read(&b1_auth).unwrap(), b1_post);

        mode(&b2, 0o700);
        let retried = h.call(&["usage", "--account", "codex-a", "--json"], b"");
        assert_eq!(retried.code, 0, "{}{}", retried.stdout, retried.stderr);
        assert_eq!(std::fs::read(&b1_auth).unwrap(), b1_post);
        assert_private_copy(&b2, newer);
        assert!(!login.join(".auth.pending").exists());

        // An `app-server` auth refresh propagates even when limits collection fails, and
        // retains failed bindings in `.auth.pending` for retry on a later unchanged poll.
        let u_login = h.signed_in("codex-u");
        std::fs::remove_dir_all(u_login.join("sessions")).unwrap();
        let ub1 = h.where_("codex-u", 1);
        let ub2 = h.where_("codex-u", 2);
        let app_refreshed = concat!(
            r#"{"tokens":{"account_id":"acct-fixture-0001","access_token":"app-srv-tok"},"#,
            r#""last_refresh":"2026-11-27T21:00:00Z"}"#,
            "\n",
        )
        .as_bytes();
        std::fs::write(u_login.join("app-server-refresh.json"), app_refreshed).unwrap();
        mode(&ub2, 0o500);
        let failed_usage = h.call(&["usage", "--account", "codex-u", "--json"], b"");
        assert_eq!(failed_usage.code, 1, "{}", failed_usage.stdout);
        assert_eq!(std::fs::read(ub1.join("auth.json")).unwrap(), app_refreshed);
        assert!(u_login.join(".auth.pending").is_file());
        mode(&ub2, 0o700);
        let retry_usage = h.call(&["usage", "--account", "codex-u", "--json"], b"");
        assert_eq!(retry_usage.code, 1, "{}", retry_usage.stdout);
        assert_eq!(std::fs::read(ub2.join("auth.json")).unwrap(), app_refreshed);
        assert!(!u_login.join(".auth.pending").exists());

        // Ordinary mode-000 permission errors outside confinement must fail closed.
        let login_auth = login.join("auth.json");
        let login_lock = login.join(".auth.lock");
        mode(&login_lock, 0o000);
        let bad_where = h.request(
            "where",
            json!({"account": "codex-a", "binding": binding(1)}),
        );
        assert_eq!(bad_where.code, 1, "{}", bad_where.stdout);
        let bad_run = h.run("codex-a", 1, MODEL, None, "do the task");
        assert_eq!(bad_run.code, 1, "{}", bad_run.stdout);
        mode(&login_auth, 0o000);
        let bad_both = h.run("codex-a", 1, MODEL, None, "do the task");
        mode(&login_auth, 0o600);
        mode(&login_lock, 0o600);
        assert_eq!(bad_both.code, 1, "{}", bad_both.stdout);
    }

    // Under real Linux Landlock confinement (granting `<binding>` and denying `<login>`),
    // renewing the login while a turn runs succeeds and the confined turn reads the update.
    #[cfg(target_os = "linux")]
    if landlock_supported() {
        let before_ll = std::fs::read(b1.join("auth.json")).unwrap();
        let after_ll = concat!(
            r#"{"tokens":{"account_id":"acct-fixture-0001","access_token":"landlock-renewed"}}"#,
            "\n",
        )
        .as_bytes();
        // From here on, what the run leaves without a parent becomes a child of this process.
        // Dropped before `h`, also when an assertion fails: later tests find it as it was.
        let _reaper = Subreaper::set();
        let mut confined = spawn_run(&h, &binding_file, &b1, true);
        confined
            .stdin
            .take()
            .unwrap()
            .write_all(b"wait-renew")
            .unwrap();
        let mut out = std::io::BufReader::new(confined.stdout.take().unwrap());
        let mut line = String::new();
        out.read_line(&mut line).unwrap();
        let started: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(started["line"], "started", "{line}");

        std::fs::write(login.join("next-auth.json"), after_ll).unwrap();
        let renewed = h.request("login", json!({"account": "codex-a", "by": "device"}));
        assert_eq!(renewed.code, 0, "{}{}", renewed.stdout, renewed.stderr);

        std::fs::write(&gate, "\n").unwrap();
        let mut rest = String::new();
        std::io::Read::read_to_string(&mut out, &mut rest).unwrap();
        let status = confined.wait().unwrap();
        let last: Value = serde_json::from_str(rest.lines().last().unwrap()).unwrap();
        assert_eq!(last["line"], "result", "{rest}");
        assert_eq!(
            last["ended"],
            json!({"kind": "exited", "status": 0}),
            "{rest}"
        );
        // Whatever the run says of its teardown, the kernel says whether a process of it is
        // left. No other test has a child here ([`Host::alone`]).
        let cleanup = unverified_cleanup(&h);
        assert_no_child_left(&format!("{line}{rest}{cleanup}"));
        // So what the run could not read was not of it. That is the one refusal which is
        // right here: other programs have processes in this control group.
        if !status.success() && only_unread(&cleanup) {
            eprintln!("the run could not read processes of other programs: {cleanup}");
            assert_eq!(last["result_ok"], false, "{rest}");
            assert_eq!(
                last["error"], "a process of the run may still be running",
                "{rest}"
            );
        } else {
            assert!(status.success(), "{line}{rest}{cleanup}");
            assert_eq!(last["result_ok"], true, "{rest}");
        }
        assert_eq!(std::fs::read(b1.join("auth-before")).unwrap(), before_ll);
        assert_eq!(std::fs::read(b1.join("auth-after")).unwrap(), after_ll);
    }
}

/// Where [`spawn_run`] keeps the program's log.
const RUN_LOG: &str = "run-stderr";

/// The log's lines on a cleanup that was not verified: the processes that were left, and
/// those that could not be read. Nothing else of the log is shown.
#[cfg(target_os = "linux")]
fn unverified_cleanup(h: &Host) -> String {
    let log = std::fs::read(h.root.join(RUN_LOG)).unwrap();
    String::from_utf8_lossy(&log)
        .lines()
        .filter(|l| l.contains("could not verify run cleanup"))
        .map(|l| format!("{l}\n"))
        .collect()
}

/// While this lives, an orphan among the descendants of this process becomes its child, also
/// one in a session of its own, instead of the child of a process further up. The setting is
/// the whole process's, so its drop puts back what was there.
#[cfg(target_os = "linux")]
struct Subreaper {
    before: libc::c_int,
}

#[cfg(target_os = "linux")]
impl Subreaper {
    fn set() -> Self {
        let mut before: libc::c_int = 0;
        let to = (&raw mut before) as libc::c_ulong;
        let got = Self::call(libc::PR_GET_CHILD_SUBREAPER, to);
        assert_eq!(got, 0, "{}", std::io::Error::last_os_error());
        assert_eq!(Self::put(1), 0, "{}", std::io::Error::last_os_error());
        Self { before }
    }

    fn put(value: libc::c_int) -> libc::c_int {
        Self::call(
            libc::PR_SET_CHILD_SUBREAPER,
            libc::c_ulong::from(value != 0),
        )
    }

    /// prctl(2) is variadic, and a C library may read all four arguments, each as wide as a
    /// register: so all four are given, in that width.
    fn call(option: libc::c_int, value: libc::c_ulong) -> libc::c_int {
        const NONE: libc::c_ulong = 0;
        // SAFETY: called for two options only. PR_SET_CHILD_SUBREAPER sets a flag of this
        // process, and PR_GET_CHILD_SUBREAPER writes one int to `value`, the address of one
        // that outlives the call.
        unsafe { libc::prctl(option, value, NONE, NONE, NONE) }
    }
}

#[cfg(target_os = "linux")]
impl Drop for Subreaper {
    fn drop(&mut self) {
        // No assertion: this can run while a test unwinds.
        if Self::put(self.before) != 0 {
            let why = std::io::Error::last_os_error();
            eprintln!("putting back the child subreaper setting: {why}");
        }
    }
}

/// Collect the children that have ended, and fail unless the kernel then says that this
/// process has none (`ECHILD`). Under [`Subreaper`], once a run's own process was waited
/// for, each process that it left is a child of this one or below such a child. So this
/// proves the run's end by no scan, no environment and no time.
#[cfg(target_os = "linux")]
fn assert_no_child_left(what: &str) {
    loop {
        // SAFETY: a null status is allowed; the call collects only children that ended.
        let pid = unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG | libc::__WALL) };
        if pid > 0 {
            continue;
        }
        let why = std::io::Error::last_os_error();
        assert_ne!(pid, 0, "a process of the run is left: {what}");
        assert_eq!(why.raw_os_error(), Some(libc::ECHILD), "{why}: {what}");
        return;
    }
}

/// Whether `cleanup` ([`unverified_cleanup`]) names no survivor, only processes that the run
/// could not read. Test programs of other units run beside this one (`ci/v3-gate.sh`), and
/// no lock of this program keeps theirs out of the control group.
#[cfg(target_os = "linux")]
fn only_unread(cleanup: &str) -> bool {
    cleanup.contains("left=[] unread=[") && !cleanup.contains("unread=[]")
}

fn spawn_run(
    h: &Host,
    binding_file: &Path,
    binding_dir: &Path,
    confine_landlock: bool,
) -> std::process::Child {
    let mut cmd = Command::new(binary());
    cmd.args([
        "run",
        "--account",
        "codex-a",
        "--serves",
        "impl-demo#12",
        "--binding",
        binding_file.to_str().unwrap(),
        "--cwd",
        h.cwd.to_str().unwrap(),
        "--model",
        MODEL,
        "--host-file",
        h.host_file.to_str().unwrap(),
    ])
    .current_dir(&h.root)
    .env_clear()
    .env("PATH", "/usr/bin:/bin")
    .env("HOME", &h.root)
    .envs(ENV)
    // The log is read by its text: no colours.
    .env("NO_COLOR", "1")
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(std::fs::File::create(h.root.join(RUN_LOG)).unwrap());
    #[cfg(target_os = "linux")]
    let _ruleset = if confine_landlock {
        Some(apply_landlock(&mut cmd, h, binding_file, binding_dir))
    } else {
        None
    };
    #[cfg(not(target_os = "linux"))]
    let _ = (binding_dir, confine_landlock);
    cmd.spawn().unwrap()
}

#[cfg(target_os = "linux")]
fn landlock_supported() -> bool {
    const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1 << 0;
    // SAFETY: NULL attr with size 0 queries the supported Landlock ABI version.
    unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<u8>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION as libc::c_uint,
        ) >= 1
    }
}

#[cfg(target_os = "linux")]
fn apply_landlock(
    cmd: &mut Command,
    h: &Host,
    binding_file: &Path,
    binding_dir: &Path,
) -> std::os::fd::OwnedFd {
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::os::unix::fs::OpenOptionsExt as _;
    use std::os::unix::process::CommandExt as _;

    #[repr(C)]
    struct RulesetAttr {
        handled_access_fs: u64,
    }
    #[repr(C, packed)]
    struct PathBeneathAttr {
        allowed_access: u64,
        parent_fd: i32,
    }
    const RULE_PATH_BENEATH: u32 = 1;
    const EXEC: u64 = 1 << 0;
    const WRITE_FILE: u64 = 1 << 1;
    const READ_FILE: u64 = 1 << 2;
    const READ_DIR: u64 = 1 << 3;
    const ALL_V1: u64 = (1 << 13) - 1;
    const READ: u64 = EXEC | READ_FILE | READ_DIR;

    let attr = RulesetAttr {
        handled_access_fs: ALL_V1,
    };
    // SAFETY: attr is initialized and matches Linux ABI v1 landlock_ruleset_attr.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &attr,
            std::mem::size_of::<RulesetAttr>(),
            0,
        )
    };
    assert!(
        fd >= 0,
        "landlock_create_ruleset: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: fd is a fresh descriptor returned by landlock_create_ruleset.
    let ruleset = unsafe { OwnedFd::from_raw_fd(fd as i32) };

    let grant = |path: &Path, access: u64| {
        let file = std::fs::File::options()
            .read(true)
            .custom_flags(libc::O_PATH)
            .open(path)
            .unwrap();
        let rights = if file.metadata().unwrap().is_dir() {
            access
        } else {
            access & (EXEC | WRITE_FILE | READ_FILE)
        };
        let rule = PathBeneathAttr {
            allowed_access: rights,
            parent_fd: file.as_raw_fd(),
        };
        // SAFETY: ruleset and file stay live during the syscall.
        let r = unsafe {
            libc::syscall(
                libc::SYS_landlock_add_rule,
                ruleset.as_raw_fd(),
                RULE_PATH_BENEATH,
                &rule,
                0,
            )
        };
        assert_eq!(
            r,
            0,
            "landlock_add_rule({}): {}",
            path.display(),
            std::io::Error::last_os_error()
        );
    };

    for sys in ["/usr", "/bin", "/sbin", "/lib", "/lib64", "/etc", "/proc"] {
        let p = Path::new(sys);
        if p.is_dir() {
            grant(p, READ);
        }
    }
    for dev in ["/dev/null", "/dev/zero", "/dev/urandom", "/dev/random"] {
        let p = Path::new(dev);
        if p.exists() {
            grant(p, READ_FILE | WRITE_FILE);
        }
    }
    let bin = binary().canonicalize().unwrap();
    let cli = examples::data("codex").canonicalize().unwrap();
    grant(&bin, READ);
    grant(&cli, READ);
    grant(&h.host_file, READ);
    grant(binding_file, READ);
    grant(&h.cwd, ALL_V1);
    grant(binding_dir, ALL_V1);

    let raw = ruleset.as_raw_fd();
    // SAFETY: raw syscalls only in child before exec; ruleset outlives spawn().
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::syscall(libc::SYS_landlock_restrict_self, raw, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            libc::close(raw);
            Ok(())
        });
    }
    ruleset
}

/// hgl-ai#6055: after a first binding of a login was forgotten, `sessions/.forgotten` and
/// `sessions/.ended` exist and cap's Seatbelt profile denies them. A turn for a second
/// binding still starts and resumes using the credentials in its own directory.
#[cfg(target_os = "macos")]
#[test]
fn seatbelt_allows_a_second_binding_after_a_first_was_forgotten() {
    let probe = Command::new("/usr/bin/sandbox-exec")
        .args(["-p", "(version 1)(allow default)", "/usr/bin/true"])
        .output()
        .unwrap();
    if !probe.status.success() {
        let err = String::from_utf8_lossy(&probe.stderr);
        let nested = err.contains("sandbox_apply: Operation not permitted");
        assert!(nested, "{err}");
        eprintln!("skipped: already in a sandbox");
        return;
    }
    let mut h = Host::new();
    let login = h.signed_in("codex-a");

    let first = h.run("codex-a", 1, MODEL, None, "first");
    assert_eq!(first.code, 0, "{}{}", first.stdout, first.stderr);
    let forgot = h.request(
        "forget",
        json!({"account": "codex-a", "binding": binding(1)}),
    );
    assert_eq!(
        (forgot.code, forgot.result().clone()),
        (0, json!({"forgotten": true}))
    );
    assert!(login.join("sessions/.forgotten").is_dir());
    assert!(login.join("sessions/.ended").is_dir());
    assert!(login.join("sessions/.ending").is_dir());

    let dir2 = h.where_("codex-a", 2);
    assert!(dir2.is_dir());

    h.within = Some(Seatbelt {
        params: vec![
            ("LOGINS".into(), h.root.join("logins")),
            ("LOGIN".into(), login.clone()),
            ("SESSIONS".into(), login.join("sessions")),
            ("BINDING".into(), dir2.clone()),
        ],
        profile: concat!(
            "(version 1)\n",
            "(allow default)\n",
            "(deny file* (subpath (param \"LOGINS\")))\n",
            "(allow file-read-metadata\n",
            "  (literal (param \"LOGINS\"))\n",
            "  (literal (param \"LOGIN\"))\n",
            "  (literal (param \"SESSIONS\")))\n",
            "(allow file-read* file-write* (subpath (param \"BINDING\")))\n",
        )
        .into(),
    });

    let second = h.run("codex-a", 2, MODEL, None, "second");
    assert_eq!(second.code, 0, "{}{}", second.stdout, second.stderr);
    let id2 = second.result()["session_id"].as_str().unwrap().to_string();
    assert!(file(&dir2, &id2).is_file());

    let resumed = h.run("codex-a", 2, MODEL, Some("gpt-5-[impl-demo#12]"), "go on");
    assert_eq!(resumed.code, 0, "{}{}", resumed.stdout, resumed.stderr);
    assert_eq!(resumed.result()["session_id"], id2.as_str());

    let missing = h.run("codex-a", 2, MODEL, Some("no-such-session"), "go on");
    assert_eq!(missing.code, 1, "{}{}", missing.stdout, missing.stderr);
    assert_eq!(missing.result()["ended"]["kind"], "cannot-start");
    let why = missing.result()["ended"]["why"].as_str().unwrap();
    assert!(why.contains("not a session"), "{}", missing.stdout);
}
