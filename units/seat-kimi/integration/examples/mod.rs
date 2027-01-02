//! The kit plays every complete input. Separately, prepare the state of the
//! examples this adaptor reproduces and compare the records it actually wrote.

use std::path::{Path, PathBuf};

use hgl_ai_kit::adaptor::frame::Frame;
use hgl_ai_kit::adaptor::login::private_dir;
use hgl_ai_kit::command::{self, Command as _};
use hgl_ai_kit::testing::contract;
use hgl_ai_kit::testing::player::Contracts;
use hgl_ai_seat_kimi::commands::SeatKimi;
use serde_json::{Value, json};

use super::Host;

const VERBS: &[&str] = &[
    "describe", "login", "run", "usage", "export", "accepts", "import", "where", "forget",
];

fn roots(host: &Host) -> [PathBuf; 3] {
    let root = host.root.join("contracts");
    [root.join("common"), root.join("seat"), root.join("bridge")]
}

fn adaptor(host: &Host) -> Frame<SeatKimi> {
    Frame::new(SeatKimi::stand_in(
        &host.root.join("kimi"),
        &host.root.join("logins"),
        "claude-b",
    ))
}

#[test]
fn seat_contracts() {
    let host = Host::new();
    let cmd = adaptor(&host);
    for verb in VERBS {
        assert_eq!(cmd.words(&format!("cmd.seat.{verb}.v1")), [*verb]);
    }
    contract::command(&roots(&host), &host.root.join("unit.toml"), &cmd).assert_clean();
}

fn play(host: &Host, verb: &str, ex: &Value) -> Value {
    let cmd = adaptor(host);
    let mut args = cmd.words(&format!("cmd.seat.{verb}.v1"));
    let flags: Vec<String> = serde_json::from_value(ex["args"].clone()).unwrap();
    args.extend(flags);
    for (flag, field) in [
        ("--request", "request"),
        ("--binding", "binding"),
        ("--cwd", "cwd"),
    ] {
        if let Some(i) = args.iter().position(|a| a == flag) {
            let path = if field == "cwd" {
                host.cwd.clone()
            } else {
                let file = host.root.join(format!("{field}.json"));
                std::fs::write(&file, ex[field].to_string()).unwrap();
                file
            };
            args[i + 1] = path.to_str().unwrap().into();
        }
    }
    if !args.iter().any(|a| a == "--json") {
        args.push("--json".into());
    }
    let mut ctx = command::parse(&args, &mut std::io::empty()).unwrap();
    let mut record = json!({"args": ex["args"]});
    for key in ["binding", "request", "input", "env"] {
        if let Some(value) = ex.get(key) {
            record[key] = value.clone();
        }
    }
    if let Some(env) = ex["env"].as_object() {
        ctx.env = env
            .iter()
            .map(|(k, v)| (k.into(), v.as_str().unwrap().into()))
            .collect();
    }
    let input = ex["input"]
        .as_str()
        .map(|s| format!("{s}\n"))
        .unwrap_or_default();
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let code = command::run_parsed(
        &cmd,
        &args,
        Ok(ctx),
        &mut input.as_bytes(),
        &mut stdout,
        &mut stderr,
    );
    record["exit"] = code.into();
    if code == command::EXIT_USAGE {
        assert!(stdout.is_empty());
        assert!(String::from_utf8(stderr).unwrap().contains("usage"));
    } else {
        let mut lines: Vec<Value> = std::str::from_utf8(&stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        record["result"] = lines.pop().unwrap();
        if matches!(verb, "run" | "login") {
            record["lines"] = lines.into();
        } else {
            assert!(lines.is_empty());
        }
    }
    record
}

#[test]
fn reproduces_the_adaptors_examples() {
    let host = Host::new();
    let mut contracts = Contracts::open(&roots(&host)).unwrap();
    for (verb, name) in [
        ("where", "where"),
        ("where", "no-login-files"),
        ("forget", "usage-error"),
        ("usage", "not-signed-in"),
        ("login", "device"),
        ("accepts", "task-only-alone"),
        ("describe", "not-available"),
    ] {
        let host = Host::new();
        private_dir(&host.root.join(super::NATIVE)).unwrap();
        if verb == "where" {
            host.signed_in_native();
        }
        std::fs::write(host.root.join("plain-address"), "").unwrap();
        let id = format!("cmd.seat.{verb}.v1");
        let mut expected = contracts
            .examples(&id)
            .unwrap()
            .0
            .into_iter()
            .find(|e| e.file.ends_with(format!("{name}.json")))
            .unwrap()
            .value;
        let mut got = play(&host, verb, &expected);
        let errors = contracts.check(&id, &got);
        assert!(errors.is_empty(), "{id}/{name}: {got}: {errors:?}");
        if verb == "describe" {
            assert_eq!(got["result"]["runtime"], "kimi");
            expected["result"]["runtime"] = "kimi".into();
        }
        if verb == "where" {
            let path = Path::new(got["result"]["dir"].as_str().unwrap());
            assert_eq!(
                path,
                host.root
                    .join("logins/claude-b/sessions/worker.impl.demo.12.2")
            );
            assert!(path.is_dir());
            assert_eq!(got["result"]["login_files"], json!([]));
            let key = path
                .strip_prefix(host.root.join("logins/claude-b/sessions"))
                .unwrap()
                .to_str()
                .unwrap()
                .strip_prefix("worker.")
                .unwrap();
            let (seat, number) = key.rsplit_once('.').unwrap();
            got["result"]["dir"] = format!("sessions/{}.{number}", seat.replace('.', "-")).into();
        }
        if let Some(lines) = expected.as_object_mut().unwrap().remove("lines") {
            let lines = lines.as_array().unwrap();
            let actual = got["lines"].as_array().unwrap();
            assert_eq!(lines.len(), actual.len(), "{id}/{name}: {got}");
            for (line, seen) in lines.iter().zip(actual) {
                assert!(
                    contract::within(line, seen),
                    "{id}/{name}: {line} vs {seen}"
                );
            }
        }
        assert!(
            contract::within(&expected, &got),
            "{id}/{name}: {expected} vs {got}"
        );
    }
}
