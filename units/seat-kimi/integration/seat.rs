//! The integration tier: the built `seat-kimi`, with the stand-in of the `kimi`
//! CLI (`tests/stand-in/kimi`). No test starts the real CLI, signs in or reads a
//! login of the fleet. Each waits on the program's exit, never on time.
#![cfg(feature = "integration")]

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use hgl_ai_kit::adaptor::login::private_dir;
use hgl_ai_kit::testing::player::Contracts;
use hgl_ai_seat_kimi::kimi::auth::{CONFIG_FILE, CREDENTIALS_DIR, NATIVE};
use serde_json::{Value, json};

mod examples;

// Same layout as units/cli's extracted release. No source or Cargo fallback there.
fn binary() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap();
    if dir.ends_with("tests") {
        return dir.parent().unwrap().join("bin/seat-kimi");
    }
    env!("CARGO_BIN_EXE_seat-kimi").into()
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
        root.join("kimi-ok.jsonl"),
        include_bytes!("../fixtures/kimi-ok.jsonl"),
    )
    .unwrap();
    fs::write(
        root.join("kimi-quota.synthetic.jsonl"),
        include_bytes!("../fixtures/kimi-quota.synthetic.jsonl"),
    )
    .unwrap();
    let cli = root.join("kimi");
    fs::write(&cli, include_bytes!("../tests/stand-in/kimi")).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
    cli
}

const PRO: &str = "kimi-code/k3.1-pro";
const BALANCED: &str = "kimi-code/k3";

struct Host {
    _dir: tempfile::TempDir,
    root: PathBuf,
    host_file: PathBuf,
    cwd: PathBuf,
}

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
        fs::write(
            &host_file,
            format!(
                "[seat-kimi]\naccount = \"kimi-a\"\nlogins = \"{}\"\nprogram = \"{}\"\nhost = \"test-host\"\n",
                root.join("logins").display(),
                stand_in.display()
            ),
        )
        .unwrap();
        let cwd = root.join("work/src");
        fs::create_dir_all(&cwd).unwrap();
        Host {
            _dir: dir,
            root,
            host_file,
            cwd,
        }
    }

    fn set_program(&self, program: &Path) {
        let text = fs::read_to_string(&self.host_file).unwrap();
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
        fs::write(&self.host_file, text).unwrap();
    }

    fn append_usage_config(&self) {
        let mut text = fs::read_to_string(&self.host_file).unwrap();
        text.push_str(
            r#"
[seat-kimi.usage]
managed = "managed:kimi-code"
default_region = "mainland"

[[seat-kimi.usage.regions]]
name = "mainland"
base = "https://api.kimi.example.test/coding/v1"
"#,
        );
        fs::write(&self.host_file, text).unwrap();
    }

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
            .env("KIMI_API_KEY", "wrong")
            .env("MOONSHOT_API_KEY", "wrong")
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
        // #3094: a refusal can close stdin before we finish writing.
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

    fn request(&self, verb: &str, req: Value) -> Out {
        let file = self.root.join(format!("{verb}-req.json"));
        fs::write(&file, req.to_string()).unwrap();
        self.call(&[verb, "--request", file.to_str().unwrap(), "--json"], b"")
    }

    fn device_login(&self) -> Out {
        self.request("login", json!({"account": "kimi-a", "by": "device"}))
    }

    fn signed_in_native(&self) -> PathBuf {
        let dir = self.root.join(NATIVE);
        let creds = dir.join(CREDENTIALS_DIR);
        private_dir(&creds).unwrap();
        let cfg_file = dir.join(CONFIG_FILE);
        fs::write(
            &cfg_file,
            "[providers.\"managed:kimi-code\".oauth]\nstorage = \"file\"\nkey = \"oauth/kimi-code\"\n",
        )
        .unwrap();
        fs::set_permissions(&cfg_file, fs::Permissions::from_mode(0o600)).unwrap();
        let cred = creds.join("kimi-code.json");
        fs::write(
            &cred,
            r#"{"access_token":"disposable-token","refresh_token":"disposable-refresh"}"#,
        )
        .unwrap();
        fs::set_permissions(&cred, fs::Permissions::from_mode(0o600)).unwrap();
        dir
    }

    fn binding_file(&self, number: u64) -> PathBuf {
        let file = self.root.join(format!("binding-{number}.json"));
        fs::write(&file, binding(number).to_string()).unwrap();
        file
    }

    fn run(
        &self,
        account: &str,
        number: u64,
        model: &str,
        effort: Option<&str>,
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
        if let Some(e) = effort {
            args.extend(["--effort", e]);
        }
        if let Some(r) = resume {
            args.extend(["--resume", r]);
        }
        let out = self.call(&args, prompt.as_bytes());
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
        PathBuf::from(out.result()["dir"].as_str().unwrap())
    }
}

fn binding(number: u64) -> Value {
    json!({"seat": {"kind": "worker", "role": "impl", "repo": "demo", "issue": 12}, "number": number})
}

const ENV: [(&str, &str); 3] = [
    ("HGL_AI_SEAT", "impl-demo#12"),
    ("HGL_AI_ROLE", "implementor"),
    ("HGL_AI_TASK_DIR", "work/demo-12"),
];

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
                && let Ok(text) = fs::read_to_string(args[i + 1])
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
            if let Ok(text) = fs::read_to_string(file) {
                record["request"] = serde_json::from_str(&text).unwrap();
            }
        }
    }
    let contracts = root.join("contracts");
    let mut contracts = Contracts::open(&[contracts]).unwrap();
    let errors = contracts.check(&id, &record);
    assert!(errors.is_empty(), "{id}: {record}: {errors:?}");
}

#[test]
fn describe_reports_kimi_capabilities_and_not_installed() {
    let h = Host::new();
    h.signed_in_native();
    // #2847: describe must not read the configured native home.
    fs::write(h.root.join("check-empty-home"), "").unwrap();
    let out = h.call(&["describe", "--json"], b"");
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        out.result(),
        &json!({
            "runtime": "kimi",
            "version": "2.8.1",
            "login_dir": {"available": false},
            "proven": [],
            "fork": false,
        })
    );

    h.set_program(&h.root.join("missing-kimi"));
    let missing = h.call(&["describe", "--json"], b"");
    assert_eq!(missing.code, 1);
    assert_eq!(missing.result()["code"], "not-installed");
}

/// Covers device login, #605 (login survives the first turn even on binding refresh),
/// effort/tool env forwarding (#2802), capture, and v2's resume flow.
#[test]
fn device_login_signs_in_and_survives_first_turn_and_resumes() {
    let h = Host::new();
    let login = h.device_login();
    assert_eq!(login.code, 0, "{}{}", login.stdout, login.stderr);
    assert_eq!(login.lines.len(), 2);
    assert_eq!(
        login.lines[0],
        json!({"line": "code", "address": "https://login.example/device", "code": "ABCD-EFGH"})
    );
    assert_eq!(
        login.result(),
        &json!({"account": "kimi-a", "signed_in": true, "code": "ABCD-EFGH"})
    );

    let dir = h.where_("kimi-a", 1);
    assert!(
        dir.join(".kimi-code/config.toml")
            .symlink_metadata()
            .unwrap()
            .is_symlink()
    );
    assert!(
        dir.join(".kimi-code/credentials/kimi-code.json")
            .symlink_metadata()
            .unwrap()
            .is_symlink()
    );

    let first = h.run(
        "kimi-a",
        1,
        PRO,
        Some("high"),
        None,
        "need-effort-high check-tools refresh-login\n",
    );
    assert_eq!(first.code, 0, "{}{}", first.stdout, first.stderr);
    assert_eq!(
        first.lines[0],
        json!({"line": "started", "session_id": "session_fixture"})
    );
    assert_eq!(first.result()["result_ok"], true);
    assert_eq!(first.result()["session_id"], "session_fixture");
    let capture_path = PathBuf::from(first.result()["capture"].as_str().unwrap());
    let cap: Value = serde_json::from_slice(&fs::read(&capture_path).unwrap()).unwrap();
    assert_eq!(cap["summary"], "OK");
    assert_eq!(cap["actions"][0]["argv"], "cargo test");

    // #605: native credential survived the turn untouched; next turn re-links it and resumes.
    let native_cred = h.root.join(NATIVE).join("credentials/kimi-code.json");
    assert!(
        fs::read_to_string(&native_cred)
            .unwrap()
            .contains("disposable-token")
    );
    let second = h.run(
        "kimi-a",
        1,
        PRO,
        Some("high"),
        Some("session_fixture"),
        "continue\n",
    );
    assert_eq!(second.code, 0, "{}{}", second.stdout, second.stderr);
    assert_eq!(second.result()["session_id"], "session_fixture");
}

#[test]
fn run_tells_quota_refusal_and_crash_apart_and_bounds_prompt() {
    let h = Host::new();
    h.signed_in_native();

    // Spent allowance / rate limit.
    let quota = h.run("kimi-a", 1, PRO, None, None, "quota");
    assert_eq!(quota.code, 1);
    assert!(
        quota
            .lines
            .iter()
            .any(|l| l["line"] == "limit" && l["quota"] == true)
    );
    assert_eq!(quota.result()["quota"], true);
    assert_eq!(quota.result()["rate_limit"], true);
    assert!(quota.result().get("refused").is_none());
    assert_eq!(quota.result()["error"], "Kimi quota refusal");
    assert!(!quota.stdout.contains("fixture secret"));

    // Provider refusal.
    let refusal = h.run("kimi-a", 2, PRO, None, None, "refusal");
    assert_eq!(refusal.code, 1);
    assert!(!refusal.lines.iter().any(|l| l["line"] == "limit"));
    assert_eq!(refusal.result()["quota"], false);
    assert_eq!(refusal.result()["refused"], true);
    assert_eq!(refusal.result()["error"], "Kimi turn refused");
    assert!(!refusal.stdout.contains("fixture secret"));

    // Crash.
    let crash = h.run("kimi-a", 3, PRO, None, None, "crash");
    assert_eq!(crash.code, 1);
    assert!(!crash.lines.iter().any(|l| l["line"] == "limit"));
    assert_eq!(crash.result()["quota"], false);
    assert!(crash.result().get("refused").is_none());
    assert_eq!(crash.result()["ended"]["kind"], "exited");
    assert_eq!(crash.result()["ended"]["status"], 9);

    // Prompt over 100 KiB or containing NUL is refused before starting the CLI.
    let too_big = "x".repeat(100 * 1024 + 1);
    let oversized = h.run("kimi-a", 4, PRO, None, None, &too_big);
    assert_eq!(oversized.code, 1);
    assert_eq!(oversized.result()["ended"]["kind"], "cannot-start");

    let nul = h.run("kimi-a", 4, PRO, None, None, "bad\0prompt");
    assert_eq!(nul.code, 1);
    assert_eq!(nul.result()["ended"]["kind"], "cannot-start");
}

/// #2416 item 12: replay a session to another model on the same account, and forget it.
#[test]
fn a_session_is_replayed_to_another_model_on_one_account() {
    let h = Host::new();
    h.signed_in_native();
    let dir = h.where_("kimi-a", 1);
    assert_eq!(h.run("kimi-a", 1, PRO, None, None, "first").code, 0);

    let file = h.root.join("bundle.jsonl");
    let export = json!({
        "account": "kimi-a",
        "binding": binding(1),
        "session": "session_fixture",
        "out": file,
    });
    let out = h.request("export", export.clone());
    assert_eq!(out.code, 0, "{}", out.stdout);
    let tags = &out.result()["tags"];
    assert_eq!(
        tags,
        &json!({"runtime": "kimi", "runtime_version": "2.8.1", "account": "kimi-a", "model": PRO})
    );
    let bytes = fs::read(&file).unwrap();
    assert_eq!(out.result()["bytes"], bytes.len());
    assert_eq!(
        out.result()["sha256"],
        hgl_ai_kit::adaptor::stamp::sha256_hex(&bytes)
    );

    for (n, level, model) in [(2, "full", PRO), (3, "replay", BALANCED)] {
        let accepts = h.request(
            "accepts",
            json!({"account": "kimi-a", "tags": tags, "model": model}),
        );
        assert_eq!(accepts.result()["levels"], json!(["task-only"]));
        let req = json!({
            "account": "kimi-a",
            "binding": binding(n),
            "tags": tags,
            "model": model,
            "level": level,
            "in": file,
        });
        let imported = h.request("import", req);
        assert_eq!(imported.code, 0, "{}", imported.stdout);
        let name = format!("{model}-[impl-demo#12]");
        assert_eq!(imported.result()["session"], name);
        let target = h.where_("kimi-a", n);
        let run = h.run("kimi-a", n, model, None, Some(&name), "next");
        assert_eq!(run.code, 0, "{}", run.stdout);
        let id = run.result()["session_id"].as_str().unwrap();
        let copied = fs::read_to_string(
            target
                .join(NATIVE)
                .join("sessions")
                .join(format!("{id}.jsonl")),
        )
        .unwrap();
        if level == "full" {
            assert_eq!(id, "session_fixture");
            assert_eq!(copied.as_bytes(), bytes.as_slice());
        } else {
            assert_ne!(id, "session_fixture");
            assert!(copied.contains("\"first\"") && copied.contains("\"answer\""));
            assert!(!copied.contains("private") && !copied.contains("hidden"));
        }
    }

    let req = json!({"account": "kimi-a", "binding": binding(1)});
    assert_eq!(h.request("forget", req.clone()).result()["forgotten"], true);
    assert!(!dir.exists());
    assert_eq!(h.request("forget", req).result()["forgotten"], false);
    assert_eq!(h.request("export", export).result()["code"], "forgotten");
    assert_eq!(
        h.run("kimi-a", 1, PRO, None, Some("session_fixture"), "again")
            .code,
        1
    );
    assert_eq!(
        h.run("kimi-a", 2, PRO, None, Some("session_fixture"), "again")
            .code,
        0
    );
}

#[test]
fn usage_reports_missing_login_not_signed_in_and_missing_usage_config() {
    let h = Host::new();
    let no_login = h.call(&["usage", "--account", "kimi-a", "--json"], b"");
    assert_eq!(no_login.code, 1);
    assert_eq!(no_login.result()["code"], "no-login");

    private_dir(&h.root.join(NATIVE)).unwrap();
    let not_signed = h.call(&["usage", "--account", "kimi-a", "--json"], b"");
    assert_eq!(not_signed.code, 1);
    assert_eq!(not_signed.result()["code"], "not-signed-in");

    let native = h.signed_in_native();
    let no_cfg = h.call(&["usage", "--account", "kimi-a", "--json"], b"");
    assert_eq!(no_cfg.code, 1);
    assert!(
        no_cfg.result()["error"]
            .as_str()
            .unwrap()
            .contains("[seat-kimi.usage]")
    );

    // Refresh-only credential (no access_token) exits before any network call.
    h.append_usage_config();
    let cred = native.join(CREDENTIALS_DIR).join("kimi-code.json");
    fs::write(&cred, r#"{"refresh_token":"fixture"}"#).unwrap();
    let no_tok = h.call(&["usage", "--account", "kimi-a", "--json"], b"");
    assert_eq!(no_tok.code, 1);
    assert!(
        no_tok.result()["error"]
            .as_str()
            .unwrap()
            .contains("no saved Kimi access token")
    );
}

#[test]
fn health_reports_checks_and_writes_nothing() {
    let h = Host::new();
    h.signed_in_native();
    h.append_usage_config();
    let out = h.call(&["health", "--json"], b"");
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.result()["unit"], "seat-kimi");
    assert_eq!(out.result()["status"], "ok");
}
