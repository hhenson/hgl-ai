//! The integration tier: the built `seat-agy`, with the stand-in of the `agy`
//! CLI (`tests/stand-in/agy`). No test starts the real CLI, signs in or reads a
//! login of the fleet. Each waits on the program's exit, never on time.
#![cfg(feature = "integration")]

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use hgl_ai_kit::testing::player::Contracts;
use serde_json::{Value, json};

#[path = "examples/mod.rs"]
mod examples;
use hgl_ai_kit::adaptor::login::private_dir;
use hgl_ai_seat_agy::agy::auth::{AGY_TOKEN_FILES, LEGACY, NATIVE, SIDECAR, UNIFIED};
use std::fs;
use std::os::unix::fs::PermissionsExt as _;

// Same layout as units/cli's extracted release. No source or Cargo fallback there.
fn binary() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap();
    if dir.ends_with("tests") {
        return dir.parent().unwrap().join("bin/seat-agy");
    }
    env!("CARGO_BIN_EXE_seat-agy").into()
}

fn install(root: &Path) -> PathBuf {
    let files: &[(&str, &[u8])] = include!(concat!(env!("OUT_DIR"), "/examples.rs"));
    for (relative, bytes) in files {
        let dest = root.join("contracts").join(relative);
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::write(dest, bytes).unwrap();
    }
    fs::write(root.join("unit.toml"), include_bytes!("../unit.toml")).unwrap();
    fs::write(
        root.join("usage.json"),
        include_bytes!("../fixtures/agy-usage.json"),
    )
    .unwrap();
    let cli = root.join("agy");
    if hgl_ai_seat_agy::agy::command::seatbelt() {
        fs::write(root.join("seatbelt"), "").unwrap();
    }
    fs::write(&cli, include_bytes!("../tests/stand-in/agy")).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
    cli
}

const NEON: &str = "gemini-4-neon";
const CARBON: &str = "gemini-4-carbon";

struct Host {
    _dir: tempfile::TempDir,
    root: PathBuf,
    host_file: PathBuf,
    cwd: PathBuf,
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
        let stand_in = install(&root);
        let host_file = root.join("host.toml");
        std::fs::write(
            &host_file,
            format!(
                "[seat-agy]\naccount = \"agy-a\"\nlogins = \"{}\"\nprogram = \"{}\"\nhost = \"test-host\"\n",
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

    /// Run the program with `args`, `input` on stdin, and wait for its exit.
    fn call(&self, args: &[&str], input: &[u8]) -> Out {
        let mut child = Command::new(binary())
            .args(args)
            .arg("--host-file")
            .arg(&self.host_file)
            .current_dir(&self.root)
            .env_clear()
            .env("HOME", &self.root)
            .env("TMPDIR", &self.root)
            .env("PATH", "/usr/bin:/bin")
            .env("GEMINI_API_KEY", "wrong")
            .env("HGL_AI_HUB_CREDENTIAL", "forbidden")
            .env("CARGO_HOME", self.root.join("host-cargo"))
            .env("GIT_CONFIG_GLOBAL", self.root.join(".gitconfig"))
            .env("GH_CONFIG_DIR", self.root.join(".config/gh"))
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
        // A refusal can close stdin before we write the prompt or pasted code.
        // Still require its exit status and check the full response below.
        if let Err(e) = sent {
            assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe);
            assert!(matches!(out.status.code(), Some(1 | 2)));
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
        check_contract(&self.root, args, input, &out);
        out
    }

    /// A command that takes a request file.
    fn request(&self, verb: &str, req: Value) -> Out {
        let file = self.root.join(format!("{verb}-req.json"));
        std::fs::write(&file, req.to_string()).unwrap();
        self.call(&[verb, "--request", file.to_str().unwrap(), "--json"], b"")
    }

    fn pasted_login(&self) -> Out {
        let file = self.root.join("login.json");
        fs::write(&file, r#"{"account":"agy-a","by":"pasted"}"#).unwrap();
        self.call(
            &["login", "--request", file.to_str().unwrap(), "--json"],
            b"pasted-code-0f3a\n",
        )
    }

    /// The login of `account`, signed in as `login` leaves it (written directly: the
    /// sign-in itself has its own test).
    fn signed_in(&self, account: &str) -> PathBuf {
        assert_eq!(account, "agy-a");
        let dir = self.root.join(NATIVE);
        private_dir(&dir.join("log")).unwrap();
        for (name, text) in [(UNIFIED, "disposable"), (SIDECAR, "session")] {
            fs::write(dir.join(name), text).unwrap();
            fs::set_permissions(dir.join(name), fs::Permissions::from_mode(0o600)).unwrap();
        }
        fs::write(
            dir.join("log/cli-20261127_214126.log"),
            include_bytes!("../fixtures/agy-cli.log"),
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
            "--capture",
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

    fn where_out(&self, account: &str, number: u64) -> Out {
        let out = self.request(
            "where",
            json!({"account": account, "binding": binding(number)}),
        );
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        assert!(
            out.result()["login_files"]
                .as_array()
                .is_some_and(|files| !files.is_empty()),
            "{}",
            out.stdout
        );
        out
    }

    fn where_(&self, account: &str, number: u64) -> PathBuf {
        let out = self.where_out(account, number);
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
fn check_contract(root: &Path, args: &[&str], input: &[u8], out: &Out) {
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
    let contracts = root.join("contracts");
    let mut contracts = Contracts::open(&[contracts]).unwrap();
    let errors = contracts.check(&id, &record);
    assert!(errors.is_empty(), "{id}: {record}: {errors:?}");
}

fn kinds(out: &Out) -> Vec<&str> {
    out.lines
        .iter()
        .map(|l| l["line"].as_str().unwrap())
        .collect()
}

#[test]
fn a_run_without_its_account_serves_or_binding_writes_a_result_that_cannot_start() {
    let h = Host::new();
    h.signed_in("agy-a");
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
            NEON,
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
    let req = json!({"account": "agy-z", "binding": binding(1)});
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
fn describe_and_health_read_the_cli() {
    let h = Host::new();
    let out = h.call(&["describe", "--json"], b"");
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let r = out.result();
    assert_eq!(r["runtime"], "agy");
    assert_eq!(r["version"], "1.6.1");
    assert_eq!(r["proven"], json!([]));
    assert_eq!(r["login_dir"], json!({"available":false}));
    assert_eq!(r["fork"], false);
    let health = h.call(&["health", "--json"], b"");
    assert_eq!(health.code, 0, "{}{}", health.stdout, health.stderr);
    assert_eq!(health.result()["unit"], "seat-agy");
}

/// #2847: `describe` runs `agy --version` with a disposable empty HOME so an
/// ungranted or unreadable `[seat-agy] home` does not break it.
#[test]
fn describe_succeeds_with_an_unreadable_home() {
    let h = Host::new();
    let locked = h.root.join("locked-home");
    fs::create_dir(&locked).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let text = fs::read_to_string(&h.host_file).unwrap();
    fs::write(
        &h.host_file,
        format!("{text}home = \"{}\"\n", locked.display()),
    )
    .unwrap();
    let out = h.call(&["describe", "--json"], b"");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.result()["version"], "1.6.1");
}

#[test]
fn a_run_that_ends_well_writes_its_lines_and_keeps_its_session() {
    let h = Host::new();
    let native = h.signed_in("agy-a");
    let one = h.where_("agy-a", 1);
    let two = h.where_("agy-a", 2);
    assert_ne!(one, two);
    let link = one.join(NATIVE).join(AGY_TOKEN_FILES[0]);
    assert_eq!(link.read_link().unwrap(), native.join(AGY_TOKEN_FILES[0]));
    let out = h.run("agy-a", 1, NEON, None, "do the task");
    assert_eq!(
        kinds(&out),
        ["started", "usage", "result"],
        "{}",
        out.stdout
    );
    assert_eq!(
        out.lines[1],
        json!({"line":"usage","input_tokens":9568,"output_tokens":1})
    );
    assert_eq!(out.code, 0);
    assert_eq!(out.result()["session_id"], "C1");
    let file = Path::new(out.result()["capture"].as_str().unwrap());
    assert!(file.starts_with(&one));
    let captured: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
    assert_eq!(captured["summary"], "OK");
    assert_eq!(captured["actions"][0]["argv"], "ls");
    assert_eq!(h.run("agy-a", 1, NEON, Some("C1"), "continue").code, 0);
    for out in [
        h.run("agy-a", 2, NEON, Some("C1"), "other binding"),
        h.run("agy-b", 1, NEON, Some("C1"), "other account"),
        h.run("agy-a", 1, CARBON, Some("C1"), "other model"),
    ] {
        assert_eq!(out.result()["ended"]["kind"], "cannot-start");
    }
    assert_eq!(fs::read_dir(&h.cwd).unwrap().count(), 0);
    fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(two.join("key"), link).unwrap();
    assert_eq!(h.run("agy-a", 1, NEON, Some("C1"), "tampered").code, 1);
}

#[test]
fn the_configured_prompt_limit_is_checked_before_starting_agy() {
    let h = Host::new();
    h.signed_in("agy-a");
    let base = fs::read_to_string(&h.host_file).unwrap();

    // Default limit is 160 KiB: exact limit starts, one byte over refuses without prompt text.
    let at_default = "a".repeat(160 << 10);
    let ok = h.run("agy-a", 1, NEON, None, &at_default);
    assert_eq!(ok.code, 0, "{}", ok.stdout);
    assert_eq!(ok.lines[0]["line"], "started");

    let secret = "confidential-prompt-text";
    let over_default = format!("{secret}{}", "a".repeat((160 << 10) - secret.len() + 1));
    let over = h.run("agy-a", 1, NEON, None, &over_default);
    assert_eq!(kinds(&over), ["result"]);
    assert_eq!(over.result()["ended"]["kind"], "cannot-start");
    let expected = "Agy prompt is 163841 bytes, over the max_prompt limit of 163840 bytes";
    assert_eq!(over.result()["error"], expected);
    assert_eq!(over.result()["ended"]["why"], expected);
    assert!(!over.stdout.contains(secret));
    assert!(!over.stderr.contains(secret));

    // Explicit max_prompt counts UTF-8 bytes.
    h.set("max_prompt = 2");
    let over = h.run("agy-a", 1, NEON, None, "é!");
    assert_eq!(kinds(&over), ["result"]);
    assert_eq!(over.result()["ended"]["kind"], "cannot-start");
    assert_eq!(
        over.result()["error"],
        "Agy prompt is 3 bytes, over the max_prompt limit of 2 bytes"
    );
    assert!(!over.stdout.contains("é!"));
    assert!(!over.stderr.contains("é!"));
    let at = h.run("agy-a", 1, NEON, None, "é");
    assert_eq!(at.code, 0, "{}", at.stdout);
    assert_eq!(at.lines[0]["line"], "started");

    // Invalid max_prompt settings are refused as cannot-start and fail health.
    for bad in ["0", "16777217", "-1", "\"160k\""] {
        fs::write(&h.host_file, format!("{base}max_prompt = {bad}\n")).unwrap();
        let refused = h.run("agy-a", 1, NEON, None, "go");
        assert_eq!(kinds(&refused), ["result"], "{bad}");
        assert_eq!(refused.result()["ended"]["kind"], "cannot-start", "{bad}");
        let health = h.call(&["health", "--json"], b"");
        assert_eq!(health.code, 1, "{bad}: {}", health.stdout);
    }
}

#[test]
fn a_turn_keeps_tool_binaries_but_uses_its_own_cargo_state() {
    let h = Host::new();
    h.signed_in("agy-a");
    fs::write(h.root.join("check-tools"), "").unwrap();
    let dir = h.where_("agy-a", 1);
    let out = h.run("agy-a", 1, NEON, None, "go");
    assert_eq!(out.code, 0, "{}", out.stdout);
    assert!(dir.join(".cargo/registry/cache").is_file());
    assert!(!h.root.join(".cargo/registry").exists());
    assert!(!h.root.join("host-cargo").exists());
}

#[tokio::test]
async fn the_final_result_restores_the_tag_after_turn_edits() {
    use hgl_ai_seat_agy::agy::{run, session::TAG};
    let h = Host::new();
    h.signed_in("agy-a");
    let dir = h.where_("agy-a", 1);
    let (cfg, ready) = turn(&h).await;
    let tag = dir.join(TAG);
    for delete in [false, true] {
        let mut before = None;
        let (ok, result) = run::run(&cfg, &ready, b"go", |line| {
            if line["line"] == "started" {
                before = Some(fs::read(&tag).unwrap());
                if delete {
                    fs::remove_file(&tag).unwrap();
                } else {
                    fs::write(&tag, "changed").unwrap();
                }
            }
        })
        .await;
        assert!(ok, "{result}");
        assert_eq!(fs::read(&tag).unwrap(), before.unwrap());
    }
}

/// #2801: the turn holds its binding to its end, so no other command reads,
/// replaces or removes the directory under it.
#[tokio::test]
async fn a_running_turn_keeps_every_other_command_off_its_binding() {
    use hgl_ai_seat_agy::agy::run;
    let h = Host::new();
    h.signed_in("agy-a");
    let dir = h.where_("agy-a", 1);
    let bundle = h.root.join("bundle");
    fs::write(&bundle, "C9\nother").unwrap();
    let out = h.root.join("out");
    let b = binding(1);
    let tags = json!({"runtime":"agy","runtime_version":"1.6.1","account":"agy-a","model":NEON});
    let requests = [
        ("where", json!({"account":"agy-a","binding":b})),
        (
            "export",
            json!({"account":"agy-a","binding":b,"session":"C1","out":out}),
        ),
        (
            "import",
            json!({"account":"agy-a","binding":b,"tags":tags,"model":NEON,"level":"full","in":bundle}),
        ),
        ("forget", json!({"account":"agy-a","binding":b})),
    ];
    let (cfg, ready) = turn(&h).await;
    let mut started = false;
    let (ok, result) = run::run(&cfg, &ready, b"go", |line| {
        if line["line"] == "started" {
            started = true;
            for (verb, req) in &requests {
                let out = h.request(verb, req.clone());
                assert_eq!(out.code, 1, "{verb}: {}", out.stdout);
                let error = out.result()["error"].as_str().unwrap();
                assert!(
                    error.contains("in use by another command"),
                    "{verb}: {error}"
                );
            }
            let second = h.run("agy-a", 1, NEON, Some("C1"), "go");
            let why = second.result()["ended"]["why"].as_str().unwrap();
            assert!(why.contains("in use by another command"), "{why}");
        }
    })
    .await;
    assert!(ok && started, "{result}");
    assert!(dir.join(NATIVE).join("conversations/C1.pb").is_file());
    assert!(!out.exists());
    for (verb, req) in requests {
        assert_eq!(h.request(verb, req).code, 0, "{verb}");
    }
    assert!(!dir.exists());
}

/// A turn of binding 1, checked in this process.
async fn turn(
    h: &Host,
) -> (
    hgl_ai_seat_agy::agy::Config,
    hgl_ai_seat_agy::agy::run::Ready,
) {
    use hgl_ai_seat_agy::agy::run;
    let cfg = config(h);
    let args = run::Args {
        account: Some("agy-a".into()),
        serves: Some("impl-demo#12".into()),
        binding: Some(h.binding_file(1)),
        cwd: Some(h.cwd.clone()),
        model: Some(NEON.into()),
        ..Default::default()
    };
    let ready = run::check(&cfg, &args).await.unwrap();
    (cfg, ready)
}

fn config(h: &Host) -> hgl_ai_seat_agy::agy::Config {
    let mut ctx = hgl_ai_kit::command::Ctx::default();
    ctx.env.insert("HOME".into(), h.root.clone().into());
    ctx.env.insert("PATH".into(), "/usr/bin:/bin".into());
    hgl_ai_seat_agy::agy::Config::load(&h.host_file, &ctx).unwrap()
}

/// #2803: a turn's new session is not the one that was forgotten.
#[test]
fn a_fresh_turn_after_forget_clears_its_session_from_the_record() {
    use hgl_ai_seat_agy::agy::session::TAG;
    let h = Host::new();
    h.signed_in("agy-a");
    let name = "gemini-4-neon-[impl-demo#12]";
    let resumed = |session: &str| {
        let out = h.run("agy-a", 1, NEON, Some(session), "go");
        assert_eq!(out.result()["ended"]["kind"], "cannot-start");
        out.result()["ended"]["why"].as_str().unwrap().to_owned()
    };
    assert_eq!(h.run("agy-a", 1, NEON, None, "go").code, 0);
    let req = json!({"account":"agy-a","binding":binding(1)});
    assert_eq!(h.request("forget", req).result()["forgotten"], true);
    for session in ["C1", name] {
        let why = resumed(session);
        assert!(why.contains("the session was forgotten"), "{why}");
    }
    assert_eq!(h.run("agy-a", 1, NEON, None, "go").code, 0);
    let dir = h.root.join("logins/agy-a/sessions/worker.impl.demo.12.1");
    fs::remove_file(dir.join(TAG)).unwrap();
    for session in ["C1", name] {
        let why = resumed(session);
        assert!(why.contains("not a session of this binding"), "{why}");
    }
}

/// #2803: a turn that cannot reach the record, as under cap, still leaves its
/// session unforgotten when the session is lost before the next where.
#[test]
fn a_session_saved_without_the_record_is_cleared_by_the_next_command() {
    use hgl_ai_seat_agy::agy::session::TAG;
    let h = Host::new();
    h.signed_in("agy-a");
    let dir = h.where_("agy-a", 1);
    let req = json!({"account":"agy-a","binding":binding(1)});
    assert_eq!(h.run("agy-a", 1, NEON, None, "go").code, 0);
    assert_eq!(h.request("forget", req).result()["forgotten"], true);
    let export = |session: &str| {
        let out = h.root.join("out");
        let req = json!({"account":"agy-a","binding":binding(1),"session":session,"out":out});
        h.request("export", req).result()["code"].clone()
    };
    assert_eq!(export("C1"), "forgotten");
    h.where_("agy-a", 1);
    let record = dir.parent().unwrap().join(".forgotten");
    fs::set_permissions(&record, fs::Permissions::from_mode(0o000)).unwrap();
    let ran = h.run("agy-a", 1, NEON, None, "go");
    fs::set_permissions(&record, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(ran.code, 0, "{}", ran.stdout);
    fs::remove_file(dir.join(TAG)).unwrap();
    fs::remove_file(dir.join(NATIVE).join("conversations/C1.pb")).unwrap();
    for session in ["C1", "gemini-4-neon-[impl-demo#12]"] {
        assert_eq!(export(session), "no-session");
    }
}

/// A run that cannot read the last good settings, as under cap, has the copy
/// that where left in its binding, and health shows what is in force.
#[tokio::test]
async fn a_bad_wait_leaves_the_last_good_one_in_force_also_in_a_confined_run() {
    use hgl_ai_kit::adaptor::kept;
    let h = Host::new();
    h.signed_in("agy-a");
    let text = fs::read_to_string(&h.host_file).unwrap();
    let set = |value: &str| {
        fs::write(
            &h.host_file,
            format!("{text}cleanup_timeout = \"{value}\"\n"),
        )
        .unwrap();
    };
    set("9s");
    h.where_("agy-a", 1);
    set("soon");
    h.where_("agy-a", 1);
    let health = h.call(&["health", "--json"], b"");
    assert!(
        health.stdout.contains("not a duration") && health.stdout.contains("cleanup_timeout 9s"),
        "{}",
        health.stdout
    );
    assert_eq!(h.run("agy-a", 1, NEON, None, "go").code, 0);
    // The copy is of what is kept.
    let copy = h
        .root
        .join("logins/agy-a/sessions/worker.impl.demo.12.1")
        .join(kept::FILE);
    let kept_file = h.root.join("logins").join(kept::FILE);
    assert_eq!(fs::read(&copy).unwrap(), fs::read(&kept_file).unwrap());
    // Out of reach, the kept file gives nothing; the binding's copy does.
    fs::remove_file(kept_file).unwrap();
    let (cfg, ready) = turn(&h).await;
    assert_eq!(cfg.cleanup().gone.as_secs(), 5);
    let kept = ready.kept;
    let confined = hgl_ai_seat_agy::agy::Config { kept, ..cfg };
    assert_eq!(confined.cleanup().gone.as_secs(), 9);
}

/// #2803: a confined turn cannot read the record. It has what where carried
/// into its binding, and so gives the refusal that export gives.
#[test]
fn a_resume_that_cannot_read_the_record_still_says_forgotten() {
    let h = Host::new();
    h.signed_in("agy-a");
    let name = "gemini-4-neon-[impl-demo#12]";
    assert_eq!(h.run("agy-a", 1, NEON, None, "go").code, 0);
    let req = json!({"account":"agy-a","binding":binding(1)});
    assert_eq!(h.request("forget", req).result()["forgotten"], true);
    let record = h.root.join("logins/agy-a/sessions/.forgotten");
    // A record of any size is carried and read whole.
    let mark = record.join("worker.impl.demo.12.1");
    let entries = fs::read_to_string(&mark).unwrap();
    fs::write(&mark, "C0\n".repeat(1 << 19) + &entries).unwrap();
    let dir = h.where_("agy-a", 1);
    let confined = |resume: Option<&str>| {
        fs::set_permissions(&record, fs::Permissions::from_mode(0o000)).unwrap();
        let out = h.run("agy-a", 1, NEON, resume, "go");
        fs::set_permissions(&record, fs::Permissions::from_mode(0o700)).unwrap();
        out
    };
    let why = |session: &str| {
        let out = confined(Some(session));
        assert_eq!(out.result()["ended"]["kind"], "cannot-start");
        out.result()["ended"]["why"].as_str().unwrap().to_owned()
    };
    for (session, expected) in [
        ("C1", "the session was forgotten"),
        (name, "the session was forgotten"),
        ("C2", "not a session of this binding"),
    ] {
        let why = why(session);
        assert!(why.contains(expected), "{session}: {why}");
    }
    // A confined turn saves the session anew: lost again, it is not forgotten,
    // also where a file had the name of the notes that say so.
    fs::write(dir.join(".hgl-saved"), "").unwrap();
    assert_eq!(confined(None).code, 0);
    fs::remove_file(dir.join(hgl_ai_seat_agy::agy::session::TAG)).unwrap();
    for prepared in [false, true] {
        if prepared {
            h.where_("agy-a", 1);
        }
        for session in ["C1", name] {
            let why = why(session);
            assert!(why.contains("not a session of this binding"), "{why}");
        }
    }
}

/// #2801: where holds a binding that has no directory yet while it asks the
/// CLI for its version.
#[test]
fn a_binding_without_a_directory_is_held_during_the_version_check() {
    let h = Host::new();
    h.signed_in("agy-a");
    let mut open = fifo(&h.root.join("helper"));
    let hang = h.root.join("hang");
    make_fifo(&hang);
    let dir = h.root.join("logins/agy-a/sessions/worker.impl.demo.12.1");
    std::thread::scope(|s| {
        let first = s.spawn(|| h.where_("agy-a", 1));
        assert_eq!(fs::read_to_string(&hang).unwrap(), "started\n");
        let made = dir.exists();
        let req = json!({"account":"agy-a","binding":binding(1)});
        let busy = h.request("forget", req);
        // Whatever that found, let the first one end: a line for the CLI and
        // one for its helper.
        open.write_all(b"\n\n").unwrap();
        assert!(!made);
        assert!(
            busy.stdout.contains("in use by another command"),
            "{}",
            busy.stdout
        );
        assert_eq!(first.join().unwrap(), dir);
    });
}

/// A turn outside cap can move its own directory. No other command gets the
/// binding meanwhile, and the turn's tag and capture do not go to a new one.
#[tokio::test]
async fn a_turn_that_moves_its_binding_keeps_it_and_writes_nowhere_else() {
    use hgl_ai_seat_agy::agy::run;
    let h = Host::new();
    h.signed_in("agy-a");
    let dir = h.where_("agy-a", 1);
    let (cfg, mut ready) = turn(&h).await;
    ready.capture = true;
    let req = json!({"account":"agy-a","binding":binding(1)});
    let (ok, result) = run::run(&cfg, &ready, b"go", |line| {
        if line["line"] == "started" {
            fs::rename(&dir, h.root.join("moved")).unwrap();
            let busy = h.request("where", req.clone());
            assert!(
                busy.stdout.contains("in use by another command"),
                "{}",
                busy.stdout
            );
            private_dir(&dir).unwrap();
        }
    })
    .await;
    assert!(!ok);
    let error = result["error"].as_str().unwrap();
    assert!(error.contains("directory was replaced"), "{error}");
    assert!(result.get("capture").is_none() && result.get("session_id").is_none());
    assert_eq!(dir.read_dir().unwrap().count(), 0);
}

/// #2805: a limit the CLI recovered from is not reported beside a clean result.
#[test]
fn a_recovered_turn_reports_no_limit() {
    let h = Host::new();
    h.signed_in("agy-a");
    // After an error event, and after a whole error result.
    for prompt in ["recovers", "retries-result"] {
        let out = h.run("agy-a", 1, NEON, None, prompt);
        assert_eq!(out.code, 0, "{}", out.stdout);
        assert_eq!(kinds(&out), ["started", "usage", "result"], "{prompt}");
        assert_eq!(out.result()["quota"], false);
        assert!(out.result().get("error").is_none());
    }
}

/// A FIFO that nobody has open yet. Where the stand-in is to be the only writer,
/// the test must not open it for writing, not even briefly: a child that another
/// test forks then holds a copy, and a read ends empty when that closes (#3742).
fn make_fifo(path: &Path) {
    let name = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
    // SAFETY: the name is a valid C string.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
}

/// A FIFO that the stand-in's processes read until the returned file closes.
fn fifo(path: &Path) -> fs::File {
    make_fifo(path);
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap()
}

/// The groups the stand-in led since the last call, each of them gone.
fn assert_groups_gone(h: &Host, count: usize) {
    use hgl_ai_kit::adaptor::proc::{TreeId, members};
    let file = h.root.join("groups");
    let groups = fs::read_to_string(&file).unwrap();
    assert_eq!(groups.lines().count(), count, "{groups}");
    for group in groups.lines() {
        let tree = TreeId {
            marker: None,
            pgid: Some(group.parse().unwrap()),
        };
        assert_eq!(members(&tree), [0i32; 0], "group {group} is left");
    }
    fs::remove_file(file).unwrap();
}

/// #2804: the CLI's exit ends each call, although a helper in its group still
/// holds the output, and the helper goes with it.
#[test]
fn a_helper_holding_the_output_neither_delays_a_command_nor_outlives_it() {
    let h = Host::new();
    h.signed_in("agy-a");
    let _open = fifo(&h.root.join("helper"));
    // Each command, and how often it starts the CLI.
    let describe = h.call(&["describe", "--json"], b"");
    assert_eq!(describe.result()["version"], "1.6.1", "{}", describe.stdout);
    assert_groups_gone(&h, 1);
    let usage = h.call(&["usage", "--account", "agy-a"], b"");
    assert_eq!(usage.code, 0, "{}", usage.stdout);
    assert_groups_gone(&h, 3);
    let login = h.pasted_login();
    assert_eq!(login.code, 0, "{}", login.stdout);
    assert_groups_gone(&h, 2);
}

/// #2804: nobody is waited for once the CLI has ended, and an old token does
/// not make its early end a sign-in.
#[tokio::test]
async fn a_login_whose_cli_ends_early_is_refused_at_once() {
    use hgl_ai_seat_agy::agy::login::login;
    let h = Host::new();
    h.signed_in("agy-a");
    let _open = fifo(&h.root.join("helper"));
    let cfg = config(&h);
    for (mode, shown, why) in [
        ("silent-login", 0, "the CLI showed no address"),
        ("hasty-login", 1, "the CLI ended before it had the code"),
    ] {
        let file = h.root.join(mode);
        fs::write(&file, "").unwrap();
        let mut lines = 0;
        let failed = login(
            &cfg,
            "agy-a",
            "pasted",
            std::future::pending(),
            |_| lines += 1,
            std::future::pending(),
        )
        .await
        .unwrap_err();
        assert_eq!((failed.code, failed.error.as_str()), (Some("refused"), why));
        assert_eq!(lines, shown);
        assert_groups_gone(&h, 1);
        fs::remove_file(file).unwrap();
    }
}

/// #2804: a CLI that never ends is killed with its helper at the time limit.
/// Only the clock moves, once the CLI says that it runs.
#[tokio::test]
async fn a_timed_out_check_takes_the_whole_group_with_it() {
    let h = Host::new();
    h.signed_in("agy-a");
    let _open = fifo(&h.root.join("helper"));
    let hang = h.root.join("hang");
    make_fifo(&hang);
    let cfg = config(&h);
    tokio::time::pause();
    let started = tokio::task::spawn_blocking(move || fs::read_to_string(hang).unwrap());
    let version = hgl_ai_seat_agy::agy::version(&cfg);
    tokio::pin!(version);
    tokio::select! {
        v = &mut version => panic!("ended before its limit: {v:?}"),
        s = started => assert_eq!(s.unwrap(), "started\n"),
    }
    tokio::time::advance(cfg.usage_timeout()).await;
    tokio::time::resume();
    let why = version.await.unwrap_err().why;
    assert_eq!(why, "the CLI's version was not given in time");
    assert_groups_gone(&h, 1);
}

/// A sign-in that does not finish within `login_timeout` times out and kills its group.
#[tokio::test]
async fn a_timed_out_login_respects_configured_login_timeout() {
    use hgl_ai_seat_agy::agy::login::{deadline, login};
    use std::time::Duration;
    let h = Host::new();
    h.signed_in("agy-a");
    let text = fs::read_to_string(&h.host_file).unwrap();
    fs::write(&h.host_file, format!("{text}login_timeout = \"45s\"\n")).unwrap();
    let _open = fifo(&h.root.join("helper"));
    let cfg = config(&h);
    assert_eq!(cfg.login_timeout(), Duration::from_secs(45));
    let (shown_tx, shown_rx) = tokio::sync::oneshot::channel();
    let mut shown_tx = Some(shown_tx);
    let attempt = login(
        &cfg,
        "agy-a",
        "pasted",
        deadline(&cfg),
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

#[test]
fn export_and_forget_validate_turn_writable_tags() {
    use hgl_ai_seat_agy::agy::session::TAG;
    let h = Host::new();
    h.signed_in("agy-a");
    let req = json!({"account":"agy-a","binding":binding(1)});
    let file = h.root.join("bundle");
    let export = json!({"account":"agy-a","binding":binding(1),"session":"C1","out":file});
    let dir = h.where_("agy-a", 1);
    let mark = dir
        .parent()
        .unwrap()
        .join(".forgotten")
        .join(dir.file_name().unwrap());
    let tag = dir.join(TAG);
    for (model, id, name) in [
        ("bad model!", "C1", "bad model!-[impl-demo#12]"),
        (NEON, "C1\nother", "gemini-4-neon-[impl-demo#12]"),
        (NEON, "C1", "wrong"),
    ] {
        assert_eq!(h.run("agy-a", 1, NEON, None, "go").code, 0);
        let invalid = json!({"model":model,"name":name,"id":id,"runtime_version":""});
        fs::write(&tag, invalid.to_string()).unwrap();
        assert_eq!(
            h.request("export", export.clone()).result()["code"],
            "no-session"
        );
        assert!(!file.exists());
        assert_eq!(h.request("forget", req.clone()).result()["forgotten"], true);
        assert!(!mark.exists());
    }
    assert_eq!(h.run("agy-a", 1, NEON, None, "go").code, 0);
    let mut valid: Value = serde_json::from_slice(&fs::read(&tag).unwrap()).unwrap();
    valid["runtime_version"] = " ".into();
    fs::write(&tag, valid.to_string()).unwrap();
    assert_eq!(
        h.request("export", export).result()["tags"]["runtime_version"],
        "unknown"
    );
}

#[test]
fn a_failed_tag_save_reports_failure_without_publishing_the_id() {
    let h = Host::new();
    h.signed_in("agy-a");
    let dir = h.where_("agy-a", 1);
    fs::create_dir(dir.join(hgl_ai_seat_agy::agy::session::TAG)).unwrap();
    let out = h.run("agy-a", 1, NEON, None, "go");
    assert_eq!(out.code, 1, "{}", out.stdout);
    assert_eq!(out.result()["result_ok"], false);
    assert!(
        out.result()["error"]
            .as_str()
            .unwrap()
            .contains("session tag")
    );
    assert!(!kinds(&out).contains(&"started"));
    assert!(out.lines.iter().all(|l| l.get("session_id").is_none()));

    // A full-length CLI diagnostic and a tag failure must still fit run.v1.
    let out = h.run("agy-a", 1, NEON, None, "long-error");
    assert_eq!(out.code, 1);
    let error = out.result()["error"].as_str().unwrap();
    assert_eq!(error.chars().count(), 500);
    assert!(
        error.contains("session tag") && error.contains("vendor-"),
        "{error}"
    );
    assert!(out.lines.iter().all(|l| l.get("session_id").is_none()));
}

#[test]
fn forget_without_a_store_requires_a_safe_native_login() {
    let h = Host::new();
    let native = h.root.join(NATIVE);
    let parent = native.parent().unwrap();
    let req = json!({"account":"agy-a","binding":binding(1)});
    assert_eq!(
        h.request("forget", req.clone()).result()["code"],
        "no-login"
    );
    let unsafe_login = || {
        for verb in ["forget", "where"] {
            let out = h.request(verb, req.clone());
            assert_eq!(out.code, 1, "{}", out.stdout);
            assert!(
                out.result()["error"]
                    .as_str()
                    .unwrap()
                    .contains("unsafe native login"),
                "{}",
                out.stdout
            );
            assert!(out.result().get("code").is_none());
        }
    };
    for path in [parent, native.as_path()] {
        std::os::unix::fs::symlink(h.root.join("absent"), path).unwrap();
        unsafe_login();
        fs::remove_file(path).unwrap();
        private_dir(path).unwrap();
    }
    fs::set_permissions(&native, fs::Permissions::from_mode(0o777)).unwrap();
    unsafe_login();
}

#[test]
fn forget_before_the_first_binding_has_no_copy_to_remove() {
    let h = Host::new();
    assert_eq!(h.pasted_login().code, 0);
    let forget = |account| h.request("forget", json!({"account":account,"binding":binding(1)}));
    let out = forget("agy-a");
    assert_eq!(out.code, 0, "{}", out.stdout);
    assert_eq!(out.result()["forgotten"], false);
    let other = forget("agy-b");
    assert_eq!(other.code, 1);
    assert_eq!(other.result()["code"], "no-login");
}

#[test]
fn forget_reports_an_inaccessible_binding_and_can_be_retried() {
    let h = Host::new();
    h.signed_in("agy-a");
    let dir = h.where_("agy-a", 1);
    let sessions = dir.parent().unwrap();
    // A regular file in the way produces ENOTDIR even for privileged tests.
    let saved = h.root.join("saved");
    fs::rename(sessions, &saved).unwrap();
    fs::write(sessions, "blocked").unwrap();
    let req = json!({"account":"agy-a","binding":binding(1)});
    let out = h.request("forget", req.clone());
    assert_eq!(out.code, 1, "{}", out.stdout);
    assert!(out.result()["error"].is_string());
    fs::remove_file(sessions).unwrap();
    fs::rename(saved, sessions).unwrap();
    assert_eq!(h.request("forget", req).result()["forgotten"], true);
    assert!(!dir.exists());
}

/// #4825: the triage pass serves no topic, so its binding is its name alone.
#[test]
fn where_and_forget_take_the_triage_control_seat_without_a_topic() {
    let h = Host::new();
    h.signed_in("agy-a");
    let req = json!({"account": "agy-a",
                     "binding": {"seat": {"kind": "control", "name": "triage"}, "number": 1}});
    let out = h.request("where", req.clone());
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let dir = Path::new(out.result()["dir"].as_str().unwrap());
    assert!(dir.ends_with("sessions/control.triage.1"), "{dir:?}");
    assert!(dir.is_dir());
    let out = h.request("forget", req);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.result()["forgotten"], true);
    assert!(!dir.exists());
}

/// #4655: the transcript of an ended task can still be read, until its time is up.
#[test]
fn forget_keeps_the_transcript_for_the_time_that_is_set() {
    let h = Host::new();
    h.signed_in("agy-a");
    let text = fs::read_to_string(&h.host_file).unwrap();
    let set = |time: &str| {
        let text = format!("{text}keep_transcripts = \"{time}\"\n");
        fs::write(&h.host_file, text).unwrap();
    };
    let dir = h.where_("agy-a", 1);
    assert_eq!(h.run("agy-a", 1, NEON, None, "go").code, 0);
    let said = fs::read(dir.join(NATIVE).join("conversations/C1.pb")).unwrap();
    let req = json!({"account":"agy-a","binding":binding(1)});
    assert_eq!(h.request("forget", req).result()["forgotten"], true);
    assert!(!dir.exists());
    let list = || {
        let ended = dir.parent().unwrap().join(".ended");
        let dirs = fs::read_dir(ended).unwrap();
        dirs.map(|e| e.unwrap().path()).collect::<Vec<_>>()
    };
    let kept = list();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].read_dir().unwrap().count(), 1);
    assert_eq!(fs::read(kept[0].join("C1.pb")).unwrap(), said);

    // A bad time deletes nothing, and health shows it with the one in force.
    let health = || h.call(&["health", "--json"], b"").stdout;
    assert!(health().contains("keep_transcripts 14d"), "{}", health());
    set("soon");
    h.where_("agy-a", 2);
    assert_eq!(list(), kept);
    let shown = health();
    for part in ["keep_transcripts: not a duration", "keep_transcripts 14d"] {
        assert!(shown.contains(part), "{shown}");
    }
    // Nor does a good one that cannot be kept, and health says so.
    let file = h.root.join("logins").join(hgl_ai_kit::adaptor::kept::FILE);
    fs::create_dir(&file).unwrap();
    set("0d");
    h.where_("agy-a", 2);
    assert_eq!(list(), kept);
    let shown = health();
    assert!(
        shown.contains("no transcript of an ended task is deleted"),
        "{shown}"
    );
    fs::remove_dir(&file).unwrap();
    h.where_("agy-a", 2);
    assert!(list().is_empty());
}

/// #7900: a binding can have more conversations than a process may have files open.
#[test]
fn forget_keeps_more_conversations_than_it_can_open_at_once() {
    let h = Host::new();
    h.signed_in("agy-a");
    let dir = h.where_("agy-a", 1);
    let conversations = dir.join(NATIVE).join("conversations");
    for n in 0..100 {
        fs::write(conversations.join(format!("C{n}.pb")), "said").unwrap();
    }
    let req = h.root.join("limited.json");
    let binding = json!({"account":"agy-a","binding":binding(1)});
    fs::write(&req, binding.to_string()).unwrap();
    let out = Command::new("/bin/sh")
        .args(["-c", "ulimit -n 32 && exec \"$0\" \"$@\""])
        .arg(binary())
        .args(["forget", "--json", "--request"])
        .arg(&req)
        .arg("--host-file")
        .arg(&h.host_file)
        .current_dir(&h.root)
        .env_clear()
        .env("HOME", &h.root)
        .env("PATH", "/usr/bin:/bin")
        .envs(ENV)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(!dir.exists());
    let ended = dir.parent().unwrap().join(".ended");
    let kept: Vec<_> = fs::read_dir(ended).unwrap().collect();
    assert_eq!(kept.len(), 1);
    let kept = kept[0].as_ref().unwrap().path();
    assert_eq!(fs::read_dir(kept).unwrap().count(), 100);
}

/// #4655: forget works after the native login is removed, and so what it kept has to go
/// then too.
#[test]
fn a_transcript_goes_in_time_without_a_native_login() {
    let h = Host::new();
    let native = h.signed_in("agy-a");
    let dir = h.where_("agy-a", 1);
    fs::remove_dir_all(&native).unwrap();
    let ended = dir.parent().unwrap().join(".ended");
    let old = ended.join("worker.impl.demo.12.1.20200101T000000000Z");
    let refused = |out: Out| {
        assert_eq!(out.result()["code"], "no-login", "{}", out.stdout);
        assert!(!old.exists());
    };
    private_dir(&old).unwrap();
    refused(h.call(&["usage", "--account", "agy-a"], b""));
    private_dir(&old).unwrap();
    let req = json!({"account":"agy-a","binding":binding(1)});
    refused(h.request("where", req));
}

#[test]
fn forget_clears_the_store_after_native_login_removal() {
    let h = Host::new();
    let native = h.signed_in("agy-a");
    let dir = h.where_("agy-a", 1);
    assert_eq!(h.run("agy-a", 1, NEON, None, "go").code, 0);
    fs::remove_dir_all(&native).unwrap();
    let req = json!({"account":"agy-a","binding":binding(1)});
    assert_eq!(h.request("forget", req.clone()).result()["forgotten"], true);
    assert!(!dir.exists());
    assert_eq!(h.request("forget", req).result()["forgotten"], false);
    assert!(!native.exists());
}

#[test]
fn a_spent_allowance_a_refusal_and_a_crash_are_told_apart() {
    let h = Host::new();
    h.signed_in("agy-a");
    for prompt in ["quota", "typed", "late-limit", "refusal", "crash"] {
        let out = h.run("agy-a", 1, NEON, None, prompt);
        assert_eq!(out.code, 1);
        let r = out.result();
        let quota = matches!(prompt, "quota" | "typed" | "late-limit");
        assert_eq!(r["quota"], quota, "{r}");
        assert_eq!(kinds(&out).contains(&"limit"), quota);
        assert_eq!(r["refused"] == true, prompt == "refusal");
        if matches!(prompt, "quota" | "late-limit") {
            assert_eq!(r["resets"], "20261203T135517Z");
            let limit = out.lines.iter().find(|l| l["line"] == "limit").unwrap();
            assert_eq!(limit["resets"], r["resets"], "{}", out.stdout);
        }
        if prompt == "crash" {
            assert_eq!(r["ended"]["status"], 9);
            assert!(r["result_ok"].is_null());
        }
    }
}

#[test]
fn usage_is_the_logins_record_or_why_there_is_none() {
    use hgl_ai_kit::adaptor::stamp::account_fingerprint;
    let h = Host::new();
    let usage = || h.call(&["usage", "--account=agy-a", "--json"], b"");
    assert_eq!(usage().result()["code"], "no-login");
    let native = h.signed_in("agy-a");
    for name in AGY_TOKEN_FILES {
        let out = usage();
        assert_eq!(out.code, 0, "{}", out.stdout);
        let r = out.result();
        assert_eq!(r["host"], "test-host");
        assert_eq!(r["login"], "agy-a");
        assert_eq!(r["runtime"], "agy");
        assert_eq!(r["account"], account_fingerprint("someone@example.com"));
        assert_eq!(r["buckets"].as_array().unwrap().len(), 4);
        assert!(!out.stdout.contains("someone@example.com") && !out.stdout.contains("disposable"));
        if name == AGY_TOKEN_FILES[0] {
            fs::rename(native.join(name), native.join(AGY_TOKEN_FILES[1])).unwrap();
            fs::write(h.root.join("legacy-cli"), "").unwrap();
        }
    }
    assert_eq!(
        h.call(&["usage", "--account", "agy-b"], b"").result()["code"],
        "no-login"
    );
    fs::write(
        h.root.join("usage.json"),
        r#"{"error":"authentication required"}"#,
    )
    .unwrap();
    assert_eq!(usage().result()["code"], "not-signed-in");
    fs::write(native.join(AGY_TOKEN_FILES[1]), "expired").unwrap();
    assert_eq!(
        h.run("agy-a", 1, NEON, None, "prompt").result()["ended"]["kind"],
        "cannot-start"
    );
    assert_eq!(usage().result()["code"], "not-signed-in");
    h.set_program(&h.root.join("missing"));
    assert_eq!(usage().result()["code"], "not-installed");
}

/// #2816: usage attribution reads only auth lines written by `/usage`, never
/// prior logs or the preceding `models` probe.
#[test]
fn usage_does_not_attribute_from_probe_or_prior_logs() {
    let h = Host::new();
    let native = h.signed_in("agy-a");
    let log_dir = native.join("log");
    fs::rename(
        log_dir.join("cli-20261127_214126.log"),
        log_dir.join("models-auth.log"),
    )
    .unwrap();
    fs::write(
        log_dir.join("cli-prior.log"),
        "applyAuthResult: email=prior@a.example, authMethod=consumer\n",
    )
    .unwrap();
    let out = h.call(&["usage", "--account=agy-a", "--json"], b"");
    assert_eq!(out.code, 1, "{}", out.stdout);
    assert!(log_dir.join("cli-models.log").is_file());
    assert_eq!(
        out.result()["error"],
        "agy's newest logs name no signed-in account"
    );
}

/// #3031: a good login is not signed out because the models could not be read, and
/// the turn may be tried again.
#[test]
fn a_failed_models_check_is_not_a_signed_out_login() {
    let h = Host::new();
    h.signed_in("agy-a");
    fs::write(h.root.join("offline"), "").unwrap();
    let usage = h.call(&["usage", "--account=agy-a", "--json"], b"");
    assert_eq!(usage.code, 1, "{}", usage.stdout);
    assert_eq!(usage.result(), &json!({"error": "agy models check failed"}));
    let run = h.run("agy-a", 1, NEON, None, "prompt");
    assert_eq!(
        run.result()["ended"],
        json!({"kind": "spawn-failed", "why": "agy models check failed"})
    );
    fs::remove_file(h.root.join("offline")).unwrap();
    assert_eq!(h.run("agy-a", 1, NEON, None, "prompt").code, 0);
}

#[test]
fn stale_sibling_credentials_cannot_replace_a_missing_or_blank_active_token() {
    for (active, stale, missing) in [
        (UNIFIED, LEGACY, true),
        (LEGACY, UNIFIED, true),
        (UNIFIED, LEGACY, false),
        (LEGACY, UNIFIED, false),
    ] {
        let h = Host::new();
        let native = h.signed_in("agy-a");
        if active == LEGACY {
            fs::write(h.root.join("legacy-cli"), "").unwrap();
        }
        fs::write(native.join(stale), "old").unwrap();
        fs::write(native.join(active), "disposable").unwrap();
        fs::set_permissions(native.join(LEGACY), fs::Permissions::from_mode(0o600)).unwrap();
        let existing = h.where_("agy-a", 1).join(NATIVE);
        assert!(existing.join(active).is_symlink());
        if missing {
            fs::remove_file(native.join(active)).unwrap();
        } else {
            fs::write(native.join(active), " ").unwrap();
        }
        fs::write(h.root.join("unchanged-login"), "").unwrap();
        fs::write(h.root.join("record-models"), "").unwrap();
        let login = h.pasted_login();
        assert_eq!(login.code, 1, "{}", login.stdout);
        assert_eq!(login.result()["code"], "refused");
        let usage = h.call(&["usage", "--account", "agy-a"], b"");
        assert_eq!(usage.result()["code"], "not-signed-in");
        assert!(!h.root.join("models-called").exists());
        let out = h.run("agy-a", 2, NEON, None, "go");
        assert_eq!(out.result()["ended"]["kind"], "cannot-start");
        assert!(
            !h.root
                .join("logins/agy-a/sessions/worker.impl.demo.12.2")
                .exists()
        );
        let out = h.request("where", json!({"account":"agy-a","binding":binding(1)}));
        assert_eq!(out.code, 1, "{}", out.stdout);
        assert_eq!(out.result()["code"], "no-login");
        for name in [active, stale, SIDECAR] {
            assert!(!existing.join(name).is_symlink());
        }
    }
}

#[test]
fn where_and_run_select_the_same_layout_as_the_installed_cli() {
    let h = Host::new();
    let native = h.signed_in("agy-a");
    let marker = h.root.join("legacy-cli");
    for (selected, stale) in [(UNIFIED, LEGACY), (LEGACY, UNIFIED), (UNIFIED, LEGACY)] {
        if selected == LEGACY {
            fs::write(&marker, "").unwrap();
        } else if marker.exists() {
            fs::remove_file(&marker).unwrap();
        }
        fs::write(native.join(selected), "disposable").unwrap();
        fs::write(native.join(stale), "stale").unwrap();
        fs::set_permissions(native.join(LEGACY), fs::Permissions::from_mode(0o600)).unwrap();
        let usage = h.call(&["usage", "--account", "agy-a"], b"");
        assert_eq!(usage.code, 0, "{}", usage.stdout);
        let placed = h.where_out("agy-a", 1);
        let expected_files = if selected == UNIFIED {
            json!([
                native.join(UNIFIED).to_string_lossy(),
                native.join(SIDECAR).to_string_lossy(),
            ])
        } else {
            json!([native.join(LEGACY).to_string_lossy()])
        };
        assert_eq!(
            placed.result()["login_files"],
            expected_files,
            "{}",
            placed.stdout
        );
        let dir = PathBuf::from(placed.result()["dir"].as_str().unwrap()).join(NATIVE);
        assert_eq!(
            dir.join(selected).read_link().unwrap(),
            native.join(selected)
        );
        assert_eq!(dir.join(SIDECAR).is_symlink(), selected == UNIFIED);
        assert!(!dir.join(stale).is_symlink());
        let out = h.run("agy-a", 1, NEON, None, "go");
        assert_eq!(out.code, 0, "{}", out.stdout);
        assert!(!dir.join(stale).is_symlink());
    }
}

/// #2794: files a turn wrote over the binding's links never brick it. An
/// unconfined run relinks them, a Seatbelt run asks for where, and where
/// does. A directory there is still refused.
#[test]
fn where_and_run_recover_a_login_the_cli_rewrote_in_the_binding() {
    let h = Host::new();
    let native = h.signed_in("agy-a");
    let dir = h.where_("agy-a", 1).join(NATIVE);
    let refresh = h.root.join("refresh-login");
    fs::write(&refresh, "").unwrap();
    assert_eq!(h.run("agy-a", 1, NEON, None, "go").code, 0);
    fs::remove_file(&refresh).unwrap();
    for name in [UNIFIED, SIDECAR] {
        assert!(dir.join(name).symlink_metadata().unwrap().is_file());
    }
    let out = h.run("agy-a", 1, NEON, None, "go");
    if h.root.join("seatbelt").exists() {
        assert_eq!(out.result()["ended"]["kind"], "cannot-start");
        let why = out.result()["ended"]["why"].as_str().unwrap();
        assert!(why.contains("refresh with where"), "{why}");
        h.where_("agy-a", 1);
        assert_eq!(h.run("agy-a", 1, NEON, None, "go").code, 0);
    } else {
        assert_eq!(out.code, 0, "{}", out.stdout);
    }
    assert_eq!(dir.join(UNIFIED).read_link().unwrap(), native.join(UNIFIED));
    assert_eq!(dir.join(SIDECAR).read_link().unwrap(), native.join(SIDECAR));
    h.where_("agy-a", 1);
    assert_eq!(dir.join(UNIFIED).read_link().unwrap(), native.join(UNIFIED));

    fs::remove_file(dir.join(UNIFIED)).unwrap();
    fs::create_dir(dir.join(UNIFIED)).unwrap();
    let out = h.request("where", json!({"account": "agy-a", "binding": binding(1)}));
    assert_ne!(out.code, 0, "{}", out.stdout);
    assert!(
        out.stdout.contains("unexpected login in binding"),
        "{}",
        out.stdout
    );
    assert!(dir.join(UNIFIED).is_dir());
}

#[test]
fn the_migration_alias_uses_only_the_checked_unified_file() {
    let h = Host::new();
    let native = h.signed_in("agy-a");
    for target in [PathBuf::from(UNIFIED), native.join(UNIFIED)] {
        std::os::unix::fs::symlink(target, native.join(LEGACY)).unwrap();
        let placed = h.where_out("agy-a", 1);
        assert_eq!(
            placed.result()["login_files"],
            json!([
                native.join(UNIFIED).to_string_lossy(),
                native.join(SIDECAR).to_string_lossy(),
            ]),
            "{}",
            placed.stdout
        );
        let dir = PathBuf::from(placed.result()["dir"].as_str().unwrap()).join(NATIVE);
        assert_eq!(dir.join(UNIFIED).read_link().unwrap(), native.join(UNIFIED));
        assert!(!dir.join(LEGACY).is_symlink());
        assert_eq!(h.run("agy-a", 1, NEON, None, "go").code, 0);
        let marker = h.root.join("legacy-cli");
        fs::write(&marker, "").unwrap();
        let placed = h.where_out("agy-a", 1);
        assert_eq!(
            placed.result()["login_files"],
            json!([native.join(UNIFIED).to_string_lossy()]),
            "{}",
            placed.stdout
        );
        assert_eq!(h.run("agy-a", 1, NEON, None, "go").code, 0);
        assert_eq!(dir.join(LEGACY).read_link().unwrap(), Path::new(UNIFIED));
        fs::remove_file(marker).unwrap();
        // So does a later CLI without its session file.
        fs::remove_file(native.join(SIDECAR)).unwrap();
        let placed = h.where_out("agy-a", 1);
        assert_eq!(
            placed.result()["login_files"],
            json!([native.join(UNIFIED).to_string_lossy()]),
            "{}",
            placed.stdout
        );
        assert_eq!(h.run("agy-a", 1, NEON, None, "go").code, 0);
        assert_eq!(dir.join(LEGACY).read_link().unwrap(), Path::new(UNIFIED));
        h.signed_in("agy-a");
        fs::remove_file(native.join(LEGACY)).unwrap();
    }
}

/// The CLI is 1.6 here, and its session file alone says which token it reads.
#[test]
fn a_sign_in_works_in_the_layout_that_the_cli_wrote() {
    let h = Host::new();
    let plain = h.root.join("plain-login");
    fs::write(&plain, "").unwrap();
    let login = h.pasted_login();
    assert_eq!(login.code, 0, "{}", login.stdout);
    let native = h.root.join(NATIVE);
    assert!(native.join(LEGACY).is_file() && !native.join(UNIFIED).exists());
    let turn = |selected: &str, others: [&str; 2]| {
        let dir = h.where_("agy-a", 1).join(NATIVE);
        assert_eq!(
            dir.join(selected).read_link().unwrap(),
            native.join(selected)
        );
        let out = h.run("agy-a", 1, NEON, None, "go");
        assert_eq!(out.code, 0, "{}", out.stdout);
        others.map(|name| dir.join(name).is_symlink())
    };
    assert_eq!(turn(LEGACY, [UNIFIED, SIDECAR]), [false, false]);

    // Between that sign-in and the next turn the CLI goes over to the other layout.
    fs::remove_file(plain).unwrap();
    fs::write(native.join(LEGACY), "stale").unwrap();
    h.signed_in("agy-a");
    assert_eq!(turn(UNIFIED, [LEGACY, SIDECAR]), [false, true]);
    assert_eq!(h.pasted_login().code, 0);

    // The unified file without the session file is no login of this CLI.
    fs::remove_file(native.join(SIDECAR)).unwrap();
    let usage = h.call(&["usage", "--account", "agy-a"], b"");
    assert_eq!(usage.result()["code"], "not-signed-in");
}

#[test]
fn login_can_replace_a_missing_or_empty_migration_target_but_never_a_redirect() {
    use std::os::unix::fs::symlink;
    let h = Host::new();
    let native = h.signed_in("agy-a");
    symlink(UNIFIED, native.join(LEGACY)).unwrap();
    let target = native.join(UNIFIED);
    fs::remove_file(&target).unwrap();
    for empty in [false, true] {
        if empty {
            fs::write(&target, "").unwrap();
        }
        assert_eq!(
            h.run("agy-a", 1, NEON, None, "go").result()["ended"]["kind"],
            "cannot-start"
        );
        let login = h.pasted_login();
        assert_eq!(login.code, 0, "{}", login.stdout);
        assert_eq!(fs::read_to_string(&target).unwrap().trim(), "disposable");
        assert_eq!(h.run("agy-a", 1, NEON, None, "go").code, 0);
    }
    fs::remove_file(&target).unwrap();
    let other = h.root.join("other");
    fs::write(&other, "unchanged").unwrap();
    symlink(&other, &target).unwrap();
    let refused = h.pasted_login();
    assert_eq!(refused.code, 1);
    assert!(refused.lines.iter().all(|line| line["line"] != "code"));
    assert_eq!(fs::read_to_string(other).unwrap(), "unchanged");
}

#[test]
fn login_signs_only_the_selected_account_in_by_pasted_code() {
    let h = Host::new();
    for req in [
        json!({"account":"agy-b","by":"pasted"}),
        json!({"account":"agy-a","by":"device"}),
    ] {
        assert_eq!(h.request("login", req).result()["code"], "not-available");
    }
    fs::write(h.root.join("verbose-login"), "").unwrap();
    let out = h.pasted_login();
    assert_eq!(out.code, 0, "{}", out.stdout);
    assert_eq!(out.lines[0]["address"], "https://login.example/authorize");
    assert_eq!(out.result()["signed_in"], true);
    assert!(!out.stdout.contains("pasted-code"));
    assert_eq!(h.run("agy-a", 1, NEON, None, "go").code, 0);
}

#[test]
fn reimport_clears_only_the_restored_name_and_id_from_forgotten_sessions() {
    let h = Host::new();
    h.signed_in("agy-a");
    let file = h.root.join("bundle");
    let import = |id: &str, model: &str| {
        fs::write(&file, format!("{id}\nbytes")).unwrap();
        let tags =
            json!({"runtime":"agy","runtime_version":"1.6.1","account":"agy-a","model":model});
        let req = json!({"account":"agy-a","binding":binding(1),"tags":tags,"model":model,"level":"full","in":file});
        let out = h.request("import", req);
        assert_eq!(out.code, 0, "{}", out.stdout);
    };
    for id in ["C0", "C1"] {
        import(id, NEON);
        let req = json!({"account":"agy-a","binding":binding(1)});
        assert_eq!(h.request("forget", req).result()["forgotten"], true);
    }
    import("C1", NEON);
    import("C2", CARBON);
    for (session, code) in [
        ("C0", "forgotten"),
        ("C1", "no-session"),
        ("gemini-4-neon-[impl-demo#12]", "no-session"),
    ] {
        let req = json!({"account":"agy-a","binding":binding(1),"session":session,"out":h.root.join("out")});
        assert_eq!(h.request("export", req).result()["code"], code);
    }
}

#[test]
fn a_blocked_import_keeps_the_forgotten_record_until_retry() {
    use hgl_ai_seat_agy::agy::session::TAG;
    let h = Host::new();
    h.signed_in("agy-a");
    assert_eq!(h.run("agy-a", 1, NEON, None, "first").code, 0);
    let req = json!({"account":"agy-a","binding":binding(1)});
    assert_eq!(h.request("forget", req).result()["forgotten"], true);
    let dir = h.where_("agy-a", 1);
    let conversation = dir.join(NATIVE).join("conversations/C1.pb");
    let tag = dir.join(TAG);
    let blocked = conversation.parent().unwrap();
    fs::remove_dir(blocked).unwrap();
    fs::write(blocked, "").unwrap();
    let file = h.root.join("bundle");
    fs::write(&file, "C1\nrestored").unwrap();
    let tags = json!({"runtime":"agy","runtime_version":"1.6.1","account":"agy-a","model":NEON});
    let import = json!({"account":"agy-a","binding":binding(1),"tags":tags,"model":NEON,"level":"full","in":file});
    let export = |session: &str| {
        h.request("export",
        json!({"account":"agy-a","binding":binding(1),"session":session,"out":h.root.join("out")}))
    };
    assert_eq!(h.request("import", import.clone()).code, 1);
    for session in ["C1", "gemini-4-neon-[impl-demo#12]"] {
        assert_eq!(export(session).result()["code"], "forgotten");
    }
    fs::remove_file(blocked).unwrap();
    assert!(!conversation.exists() && !tag.exists());
    let retry = h.request("import", import);
    assert_eq!(retry.code, 0, "{}", retry.stdout);
    assert_eq!(export("C1").code, 0);
    assert_eq!(fs::read(h.root.join("out")).unwrap(), b"C1\nrestored");
    assert_eq!(h.run("agy-a", 1, NEON, Some("C1"), "resume").code, 0);
}

#[test]
fn failed_forgotten_record_cleanup_keeps_the_original_session() {
    use hgl_ai_seat_agy::agy::session::TAG;
    let h = Host::new();
    h.signed_in("agy-a");
    let dir = h.where_("agy-a", 1);
    assert_eq!(h.run("agy-a", 1, NEON, None, "first").code, 0);
    let conversation = dir.join(NATIVE).join("conversations/C1.pb");
    let original = fs::read(&conversation).unwrap();
    let tag = fs::read(dir.join(TAG)).unwrap();
    let mark = dir
        .parent()
        .unwrap()
        .join(".forgotten")
        .join(dir.file_name().unwrap());
    fs::create_dir_all(&mark).unwrap();
    let file = h.root.join("bundle");
    fs::write(&file, "C1\nreplacement").unwrap();
    let tags = json!({"runtime":"agy","runtime_version":"1.6.2","account":"agy-a","model":NEON});
    let req = json!({"account":"agy-a","binding":binding(1),"tags":tags,"model":NEON,"level":"full","in":file});
    let out = h.request("import", req.clone());
    assert_eq!(out.code, 1, "{}", out.stdout);
    assert_eq!(fs::read(&conversation).unwrap(), original);
    assert_eq!(fs::read(dir.join(TAG)).unwrap(), tag);
    assert_eq!(h.run("agy-a", 1, NEON, Some("C1"), "resume").code, 0);
    fs::remove_dir(&mark).unwrap();
    assert_eq!(h.request("import", req).code, 0);
    assert_eq!(fs::read(conversation).unwrap(), b"replacement");
}

#[test]
fn oversized_import_tags_are_refused_before_replacing_a_conversation() {
    let h = Host::new();
    h.signed_in("agy-a");
    let dir = h.where_("agy-a", 1);
    assert_eq!(h.run("agy-a", 1, NEON, None, "first").code, 0);
    let conversation = dir.join(NATIVE).join("conversations/C1.pb");
    let original = fs::read(&conversation).unwrap();
    let file = h.root.join("bundle");
    fs::write(&file, "C1\nreplacement").unwrap();
    for version in ["v".repeat(4096), "\"".repeat(2048)] {
        let tags =
            json!({"runtime":"agy","runtime_version":version,"account":"agy-a","model":NEON});
        let req = json!({"account":"agy-a","binding":binding(1),"tags":tags,"model":NEON,"level":"full","in":file});
        let out = h.request("import", req);
        assert_eq!(out.code, 1, "{}", out.stdout);
        assert_eq!(out.result()["code"], "not-accepted");
        assert_eq!(fs::read(&conversation).unwrap(), original);
    }
    assert_eq!(h.run("agy-a", 1, NEON, Some("C1"), "resume").code, 0);
}

/// #2416 item 12. A full copy keeps the bytes. Replay copies text alone.
#[test]
fn a_session_is_replayed_to_another_model_on_one_account() {
    let h = Host::new();
    h.signed_in("agy-a");
    let dir = h.where_("agy-a", 1);
    assert_eq!(h.run("agy-a", 1, NEON, None, "first").code, 0);
    let file = h.root.join("bundle");
    let export = json!({"account":"agy-a","binding":binding(1),"session":"C1","out":file});
    let out = h.request("export", export.clone());
    assert_eq!(out.code, 0, "{}", out.stdout);
    let tags = &out.result()["tags"];
    assert_eq!(
        tags,
        &json!({"runtime":"agy","runtime_version":"1.6.1","account":"agy-a","model":NEON})
    );
    let bytes = fs::read(&file).unwrap();
    assert_eq!(out.result()["bytes"], bytes.len());
    assert_eq!(
        out.result()["sha256"],
        hgl_ai_kit::adaptor::stamp::sha256_hex(&bytes)
    );
    let original = fs::read(dir.join(NATIVE).join("conversations/C1.pb")).unwrap();
    assert_eq!(&bytes[3..], original);
    for (n, level, model) in [(2, "full", NEON), (3, "replay", CARBON)] {
        let accepts = h.request(
            "accepts",
            json!({"account":"agy-a","tags":tags,"model":model}),
        );
        assert_eq!(accepts.result()["levels"], json!(["task-only"]));
        let req = json!({"account":"agy-a","binding":binding(n),"tags":tags,"model":model,"level":level,"in":file});
        let imported = h.request("import", req);
        assert_eq!(imported.code, 0, "{}", imported.stdout);
        let name = format!("{model}-[impl-demo#12]");
        assert_eq!(imported.result()["session"], name);
        let target = h.where_("agy-a", n);
        let run = h.run("agy-a", n, model, Some(&name), "next");
        assert_eq!(run.code, 0, "{}", run.stdout);
        let id = run.result()["session_id"].as_str().unwrap();
        let copied = fs::read(target.join(NATIVE).join(format!("conversations/{id}.pb"))).unwrap();
        if level == "full" {
            assert_eq!(copied, original);
        } else {
            assert_ne!(id, "C1");
            assert_eq!(
                serde_json::from_slice::<Value>(&copied).unwrap(),
                json!([{"role":"user","content":"first"},{"role":"assistant","content":"answer"}])
            );
        }
    }
    let req = json!({"account":"agy-a","binding":binding(1)});
    assert_eq!(h.request("forget", req.clone()).result()["forgotten"], true);
    assert!(!dir.exists());
    assert_eq!(h.request("forget", req).result()["forgotten"], false);
    assert_eq!(h.request("export", export).result()["code"], "forgotten");
    assert_eq!(h.run("agy-a", 1, NEON, Some("C1"), "again").code, 1);
    assert_eq!(h.run("agy-a", 2, NEON, Some("C1"), "again").code, 0);
}

#[test]
fn unsafe_login_and_redirected_conversations_are_refused() {
    use std::os::unix::fs::symlink;
    let h = Host::new();
    let native = h.signed_in("agy-a");
    let key = h.root.join("service-key");
    fs::write(&key, "private fixture").unwrap();
    symlink(&key, native.join(AGY_TOKEN_FILES[1])).unwrap();
    assert_eq!(
        h.run("agy-a", 1, NEON, None, "go").result()["ended"]["kind"],
        "cannot-start"
    );
    assert_eq!(h.call(&["usage", "--account", "agy-a"], b"").code, 1);
    fs::remove_file(native.join(AGY_TOKEN_FILES[1])).unwrap();
    let dir = h.where_("agy-a", 1);
    assert_eq!(h.run("agy-a", 1, NEON, None, "go").code, 0);
    let file = dir.join(NATIVE).join("conversations/C1.pb");
    fs::remove_file(&file).unwrap();
    symlink(&key, &file).unwrap();
    let out = h.root.join("export.bin");
    let req = json!({"account":"agy-a","binding":binding(1),"session":"C1","out":out});
    assert_eq!(h.request("export", req).code, 1);
    assert!(!out.exists());
    assert_eq!(h.run("agy-a", 1, NEON, Some("C1"), "go").code, 1);
    assert_eq!(fs::read_to_string(key).unwrap(), "private fixture");
}
