//! The unit's program: `src/main.rs` runs it as it is here.

use std::{
    io::{BufRead, Read, Write},
    path::Path,
    sync::Arc,
};

use anyhow::{Context, Result};
use hgl_ai_kit::{Check, UtcClock, command, hub::nats::NatsHub, settings};

use crate::{
    report::{self, BODY_BYTES, Body, Cmd},
    sender, service,
    settings::Live,
    stall, wake, way,
};

const HEALTH_USAGE: &str = "usage: hgl-ai notifier health [--json]";
const TASKS_USAGE: &str = "usage: hgl-ai notifier tasks ID, with the ID that the message names";
const REPORT_REQUEST: &str = "report takes no --request";
const SETTINGS_FIX: &str = "name a host file that this login can read, with a [notifier] table";
const CREDENTIAL_FIX: &str =
    "correct [notifier.hub] in the host file, or let this login read the file";

#[derive(serde::Deserialize)]
struct Settings {
    hub: settings::HubSettings,
}

/// A read goes with the unit's hub where the host file has it, or else with the caller's.
#[derive(serde::Deserialize)]
struct Reader {
    hub: Option<settings::HubSettings>,
}

fn reader(ctx: &command::Ctx) -> Result<settings::HubSettings> {
    let path = ctx.host_file()?;
    let own: Reader = settings::load_from(&path, "notifier")?;
    Ok(match own.hub {
        Some(hub) => hub,
        None => settings::load_from(&path, "hub")?,
    })
}

/// Whether `[notifier.hub]` loads cleanly and its credential file exists and is readable.
/// Nothing of the file is shown.
fn credential(host_file: &Path) -> Result<()> {
    let cfg = settings::load_from::<Settings>(host_file, "notifier")?.hub;
    let url = cfg.url.trim();
    anyhow::ensure!(!url.is_empty(), "[notifier.hub] url is empty");
    let path = cfg.credential_path()?;
    let said = || format!("reading {}", path.display());
    // Looked at first: to open a pipe would wait for its writer.
    let file = std::fs::metadata(&path).with_context(said)?;
    anyhow::ensure!(file.is_file(), "{} is not a file", path.display());
    std::fs::read(&path).map(drop).with_context(said)
}

/// `hgl-ai report`. A report is this unit's own document, which the hub lets no other write:
/// `post` goes with `[notifier.hub]`, and `list` and `show` read as
/// [`reader`] has it.
fn report(ctx: &command::Ctx, stdin: &mut dyn BufRead) -> Result<command::Done> {
    if ctx.request.is_some() {
        return Err(command::Usage(REPORT_REQUEST.into()).into());
    }
    let seat = ctx.env.get(std::ffi::OsStr::new("HGL_AI_SEAT"));
    let seat = seat.and_then(|s| s.to_str());
    let args: Vec<&str> = ctx.args.iter().skip(1).map(String::as_str).collect();
    // The arguments and the body are read whole before the hub is reached.
    let cmd = report::parse(&args, seat)?;
    let body = match &cmd {
        Cmd::Post { body, .. } => Some(match body {
            Body::Text(text) => text.clone(),
            Body::File(file) if file == "-" => {
                command::read_bounded(stdin, "standard input", BODY_BYTES)?
            }
            Body::File(file) => {
                let read = std::fs::File::open(file).with_context(|| format!("opening {file}"))?;
                command::read_bounded(read, file, BODY_BYTES)?
            }
        }),
        _ => None,
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let (Cmd::Post { from, .. }, Some(body)) = (&cmd, body) else {
                let hub = command::hub(ctx, || reader(ctx)).await?;
                return report::list(hub.as_ref(), &cmd).await;
            };
            let hub = command::hub(ctx, || {
                Ok(settings::load_from::<Settings>(&ctx.host_file()?, "notifier")?.hub)
            })
            .await?;
            let posted = report::post(hub.as_ref(), from, &body)
                .await
                .context("posting the report as the notifier, with [notifier.hub]")?;
            let seq = posted.reports.last().map_or(0, |r| r.seq);
            let value = serde_json::json!({ "seq": seq, "at": posted.at });
            Ok(command::Done::new(value, format!("seq {seq}\n")))
        })
}

pub struct Notifier;

impl Notifier {
    /// `notifier health`: the kit takes `health` alone as its own word, and the front gives
    /// `notifier health`. Both print the same and end the same.
    fn health(&self, ctx: &command::Ctx) -> Result<command::Done> {
        use command::Command as _;
        let checks = self.checks(ctx);
        let value = hgl_ai_kit::way::health(self.unit(), self.version(), &checks);
        let lines: Vec<String> = checks.iter().map(Check::line).collect();
        let text = format!("{} {}\n{}", self.unit(), self.version(), lines.join("\n"));
        if hgl_ai_kit::way::any_fail(&checks) {
            let failed = anyhow::anyhow!("a check failed");
            return Err(command::WithValue::new(failed, value).text(text).into());
        }
        Ok(command::Done::new(value, text))
    }
}

impl command::Command for Notifier {
    fn unit(&self) -> &str {
        "notifier"
    }

    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    /// What a start needs, without reaching the hub. The running service answers
    /// `req.notifier.health` with its own state.
    fn checks(&self, ctx: &command::Ctx) -> Vec<Check> {
        let path = match ctx.host_file() {
            Ok(path) => path,
            Err(e) => return vec![Check::fail("settings", format!("{e:#}"), SETTINGS_FIX)],
        };
        if let Err(e) = settings::load_from::<toml::Table>(&path, "notifier") {
            return vec![Check::fail("settings", e.to_string(), SETTINGS_FIX)];
        }
        let mut checks = Live::at(path.clone()).checks();
        checks.push(match credential(&path) {
            Ok(()) => Check::ok("credential", "readable"),
            Err(e) => Check::fail("credential", format!("{e:#}"), CREDENTIAL_FIX),
        });
        checks
    }

    fn run_with_io(
        &self,
        ctx: &command::Ctx,
        stdin: &mut dyn BufRead,
        _out: &mut dyn Write,
    ) -> Result<command::Done> {
        match ctx.args.first().map(String::as_str) {
            Some("report") => report(ctx, stdin),
            _ => self.run(ctx),
        }
    }

    fn run(&self, ctx: &command::Ctx) -> Result<command::Done> {
        let args: Vec<&str> = ctx.args.iter().map(String::as_str).collect();
        let args = args.strip_prefix(&["notifier"]).unwrap_or(&args);
        // A way out is read whole before the hub is reached, and its list needs no hub.
        let order = match args {
            ["health", rest @ ..] => {
                if let Some(extra) = rest.first() {
                    let msg = format!("unexpected argument {extra:?}; {HEALTH_USAGE}");
                    return Err(command::Usage(msg).into());
                }
                if ctx.request.is_some() {
                    let msg = format!("health takes no --request; {HEALTH_USAGE}");
                    return Err(command::Usage(msg).into());
                }
                return self.health(ctx);
            }
            ["override", ..] if ctx.request.is_some() => {
                return Err(command::Usage("override takes no --request".into()).into());
            }
            ["override"] => return Ok(way::list()),
            ["override", rest @ ..] => Some(way::parse(rest)?),
            ["wakes", ..] if ctx.request.is_some() => {
                return Err(command::Usage("wakes takes no --request".into()).into());
            }
            ["wakes", rest @ ..] => {
                let query = wake::parse(rest)?;
                return tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?
                    .block_on(async {
                        let hub = command::hub(ctx, || reader(ctx)).await?;
                        Ok(wake::show(hub.as_ref(), &query).await?)
                    });
            }
            ["tasks", ..] if ctx.request.is_some() => {
                return Err(command::Usage("tasks takes no --request".into()).into());
            }
            ["tasks", id] if stall::is_told_id(id) => {
                return tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?
                    .block_on(async {
                        let hub = command::hub(ctx, || reader(ctx)).await?;
                        let shown = stall::show_tasks(hub.as_ref(), id).await?;
                        shown.with_context(|| format!("no message {id} is on record"))
                    });
            }
            ["tasks", ..] => return Err(command::Usage(TASKS_USAGE.into()).into()),
            [] | ["serve"] => None,
            _ => {
                let text = "usage: hgl-ai notifier serve | health | wakes [OPTIONS] | tasks ID | \
                            override\n\
                            wakes options: [--open] [--day YYYYMMDD | --days N] [--event PREFIX] \
                            [--stage count|beside|instead]";
                return Err(command::Usage(text.into()).into());
            }
        };
        let path = ctx.host_file()?;
        // The hub takes an override from the operator alone, so it goes with the caller's
        // own `[hub]`; the service has `[notifier.hub]`.
        let cfg: settings::HubSettings = match order {
            Some(_) => settings::load_from(&path, "hub")?,
            None => settings::load_from::<Settings>(&path, "notifier")?.hub,
        };
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let hub =
                    NatsHub::connect(&cfg.url, &cfg.credential_path()?, Arc::new(UtcClock)).await?;
                if let Some(order) = order {
                    return order.send(&hub).await;
                }
                let live = Arc::new(Live::at(path));
                let (running, sender) =
                    service::start(Arc::new(hub), live, sender::channels()).await?;
                tokio::select! {
                    done = running.join() => done?,
                    () = sender.run() => anyhow::bail!("the sender ended"),
                }
                Ok(command::Done::new(serde_json::Value::Null, ""))
            })
    }
}

/// Check raw CLI arguments for usage errors that must be rejected before
/// `command::parse` reads and decodes any `--request` payload, and before
/// `command::run_parsed` dispatches bare `health` without checking extra arguments.
fn raw_usage_error(args: &[String]) -> Option<command::Usage> {
    let mut words = Vec::new();
    let mut has_request = false;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(f, v)| (f, Some(v)));
        match flag {
            "--json" if inline.is_none() => {}
            "--host-file" => {
                if inline.is_none() {
                    it.next();
                }
            }
            "--request" => {
                has_request = true;
                if inline.is_none() {
                    it.next();
                }
            }
            _ => words.push(arg.as_str()),
        }
    }
    // `report` is a group of its own, not one of `notifier`.
    if has_request && words.first() == Some(&"report") {
        return Some(command::Usage(REPORT_REQUEST.into()));
    }
    let words = words.strip_prefix(&["notifier"]).unwrap_or(&words);
    match words {
        ["health", rest @ ..] => {
            if let Some(extra) = rest.first() {
                let msg = format!("unexpected argument {extra:?}; {HEALTH_USAGE}");
                return Some(command::Usage(msg));
            }
            if has_request {
                let msg = format!("health takes no --request; {HEALTH_USAGE}");
                return Some(command::Usage(msg));
            }
            None
        }
        [name @ ("wakes" | "tasks"), ..] if has_request => {
            Some(command::Usage(format!("{name} takes no --request")))
        }
        _ => None,
    }
}

fn run_args(
    args: &[String],
    parse: impl FnOnce(&[String], &mut dyn Read) -> Result<command::Ctx>,
    stdin: &mut dyn Read,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let parsed = match raw_usage_error(args) {
        Some(usage) => Err(usage.into()),
        None => parse(args, stdin),
    };
    command::run_parsed(&Notifier, args, parsed, stdin, out, err)
}

pub fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if raw_usage_error(&args).is_some() {
        let mut stdin = std::io::stdin().lock();
        let code = run_args(
            &args,
            command::parse_process,
            &mut stdin,
            &mut command::stdout(),
            &mut std::io::stderr(),
        );
        return std::process::ExitCode::from(u8::try_from(code).unwrap_or(1));
    }
    command::main(&Notifier)
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf};

    use hgl_ai_kit::{
        command::{Command as _, Ctx, Usage},
        testing::schema::Schemas,
    };
    use serde_json::Value;

    use super::*;

    fn call(args: &[&str], stdin: &str) -> (i32, String, String) {
        let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
        let mut input = stdin.as_bytes();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_args(&args, command::parse, &mut input, &mut out, &mut err);
        let out = String::from_utf8(out).unwrap();
        let err = String::from_utf8(err).unwrap();
        (code, out, err)
    }

    struct Host {
        dir: tempfile::TempDir,
    }

    impl Host {
        fn new() -> Self {
            let host = Self {
                dir: tempfile::tempdir().unwrap(),
            };
            host.write("notifier.nk", "SECRET-SEED");
            host.write_config(
                "console_url = 'https://console.example'\n\
                 issue_url = 'https://u:SECRET-PASS@forge.example/{repo}/issues/{n}\
                 ?token=SECRET-TOKEN#SECRET-FRAG'\n\
                 [[notifier.notify]]\n\
                 kind = 'ntfy'\n\
                 url = 'https://ntfy.example.com/SECRET-TOPIC'\n",
            );
            host
        }

        fn at(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        fn write(&self, name: &str, text: &str) {
            fs::write(self.at(name), text).unwrap();
        }

        fn write_config(&self, own: &str) {
            let text = format!(
                "[notifier]\n{own}\n[notifier.hub]\nurl = 'nats://127.0.0.1:1'\n\
                 credential = {:?}\n",
                self.at("notifier.nk")
            );
            self.write("host.toml", &text);
        }

        fn ran(&self, words: &[&str]) -> (i32, String, String) {
            let file = self.at("host.toml").display().to_string();
            let mut args: Vec<&str> = words.to_vec();
            args.extend(["--host-file", &file]);
            call(&args, "")
        }

        /// Runs both `["health", "--json"]` and `["notifier", "health", "--json"]`, verifies
        /// identical output and `health.v1` schema conformance, and returns `(code, checks, json)`.
        fn health(&self) -> (i32, Vec<String>, Value) {
            let (code, out, err) = self.ran(&["notifier", "health", "--json"]);
            let bare = self.ran(&["health", "--json"]);
            assert_eq!(bare, (code, out.clone(), err));
            for secret in [
                "SECRET-SEED",
                "SECRET-TOPIC",
                "SECRET-PASS",
                "SECRET-TOKEN",
                "SECRET-FRAG",
            ] {
                assert!(!out.contains(secret), "{secret} in {out}");
            }
            let value: Value = serde_json::from_str(&out).unwrap();
            let schema = Path::new("contracts/common/health.v1.schema.json");
            let wrong = Schemas::built().validate(schema, &value);
            assert_eq!(wrong, Vec::<String>::new(), "{value}");
            let checks = value["checks"].as_array().unwrap().iter();
            let word = |c: &Value, key: &str| c[key].as_str().unwrap().to_owned();
            let checks = checks.map(|c| format!("{} {}", word(c, "name"), word(c, "level")));
            (code, checks.collect(), value)
        }
    }

    #[test]
    fn health_healthy_config_matches_schema_and_redacts_secrets() {
        let host = Host::new();
        let (code, checks, value) = host.health();
        assert_eq!(code, command::EXIT_OK);
        assert_eq!(value["unit"], "notifier");
        assert_eq!(value["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(checks, ["settings ok", "credential ok"], "{value}");
        let topic = "ntfy https://ntfy.example.com/[topic]";
        let issue = "issue_url https://forge.example/";
        let detail = value["checks"][0]["detail"].as_str().unwrap();
        assert!(detail.contains(topic), "{detail}");
        assert!(detail.contains(issue), "{detail}");

        let (code, out, err) = host.ran(&["notifier", "health"]);
        let bare = host.ran(&["health"]);
        assert_eq!(bare, (code, out.clone(), err.clone()));
        assert_eq!((code, err.as_str()), (command::EXIT_OK, ""));
        let head = format!("notifier {}\n", env!("CARGO_PKG_VERSION"));
        assert!(out.starts_with(&head), "{out}");
        assert!(out.contains("ok   settings: "), "{out}");
        assert!(out.contains(topic), "{out}");
        assert!(out.contains(issue), "{out}");
        assert!(out.contains("\nok   credential: readable\n"), "{out}");
        for secret in [
            "SECRET-SEED",
            "SECRET-TOPIC",
            "SECRET-PASS",
            "SECRET-TOKEN",
            "SECRET-FRAG",
        ] {
            assert!(!out.contains(secret), "{secret} in {out}");
        }
    }

    #[test]
    fn health_warns_on_bad_settings_and_fails_on_unreadable_host_file() {
        let host = Host::new();
        host.write_config("");
        let (code, checks, value) = host.health();
        assert_eq!(code, command::EXIT_OK);
        assert_eq!(
            checks,
            ["settings ok", "channels warn", "credential ok"],
            "{value}"
        );

        host.write_config(
            "console_url = 'not-a-url'\n\
             [notifier.tuning]\n\
             attempt_seconds = 0\n\
             [[notifier.notify]]\n\
             kind = 'ntfy'\n\
             url = 'SECRET-BAD'\n",
        );
        let (code, checks, value) = host.health();
        assert_eq!(code, command::EXIT_OK);
        assert_eq!(
            checks,
            ["settings warn", "channels warn", "credential ok"],
            "{value}"
        );
        let detail = value["checks"][0]["detail"].as_str().unwrap();
        let bad_url = "console_url is not an http(s) address";
        assert!(detail.contains(bad_url), "{detail}");
        assert!(detail.contains("attempt_seconds is 0"), "{detail}");
        assert!(!detail.contains("SECRET-BAD"), "{detail}");

        host.write("host.toml", "[notifier\ntoken = 'SECRET-TOML'\n");
        let (code, checks, value) = host.health();
        assert_eq!(code, command::EXIT_FAIL);
        assert_eq!(checks, ["settings fail"]);
        let detail = value["checks"][0]["detail"].as_str().unwrap();
        assert!(!detail.contains("SECRET-TOML"), "{detail}");

        host.write("host.toml", "notifier = 1\n");
        let (code, checks, _) = host.health();
        assert_eq!(code, command::EXIT_FAIL);
        assert_eq!(checks, ["settings fail"]);

        fs::remove_file(host.at("host.toml")).unwrap();
        let (code, checks, _) = host.health();
        assert_eq!(code, command::EXIT_FAIL);
        assert_eq!(checks, ["settings fail"]);
        let (code, out, err) = host.ran(&["notifier", "health"]);
        let bare = host.ran(&["health"]);
        assert_eq!(bare, (code, out.clone(), err.clone()));
        assert_eq!(code, command::EXIT_FAIL);
        assert!(out.contains("FAIL settings: "), "{out}");
        assert_eq!(err, "notifier: a check failed\n");
    }

    #[test]
    fn health_fails_on_missing_or_invalid_hub_credential() {
        let host = Host::new();
        fs::remove_file(host.at("notifier.nk")).unwrap();
        let (code, checks, value) = host.health();
        assert_eq!(code, command::EXIT_FAIL);
        assert_eq!(checks, ["settings ok", "credential fail"], "{value}");
        let detail = value["checks"][1]["detail"].as_str().unwrap();
        assert!(detail.contains("notifier.nk"), "{detail}");

        let cred_dir = host.at("cred-dir");
        fs::create_dir(&cred_dir).unwrap();
        host.write(
            "host.toml",
            &format!(
                "[notifier]\n[[notifier.notify]]\nkind = 'ntfy'\n\
                 url = 'https://ntfy.example.com/SECRET-TOPIC'\n\
                 [notifier.hub]\nurl = 'nats://127.0.0.1:1'\ncredential = {cred_dir:?}\n"
            ),
        );
        let (code, checks, value) = host.health();
        assert_eq!(code, command::EXIT_FAIL);
        assert_eq!(checks, ["settings ok", "credential fail"], "{value}");
        let detail = value["checks"][1]["detail"].as_str().unwrap();
        assert!(detail.contains("is not a file"), "{detail}");

        host.write("notifier.nk", "SECRET-SEED");
        let cred = host.at("notifier.nk");
        host.write(
            "host.toml",
            &format!(
                "[notifier]\n[[notifier.notify]]\nkind = 'ntfy'\n\
                 url = 'https://ntfy.example.com/SECRET-TOPIC'\n\
                 [notifier.hub]\nurl = '   '\ncredential = {cred:?}\n"
            ),
        );
        let (code, checks, value) = host.health();
        assert_eq!(code, command::EXIT_FAIL);
        assert_eq!(checks, ["settings ok", "credential fail"], "{value}");
        let detail = value["checks"][1]["detail"].as_str().unwrap();
        assert!(detail.contains("url is empty"), "{detail}");

        host.write(
            "host.toml",
            &format!(
                "[notifier]\n[[notifier.notify]]\nkind = 'ntfy'\n\
                 url = 'https://ntfy.example.com/SECRET-TOPIC'\n\
                 [notifier.hub]\nurl = 'nats://127.0.0.1:1'\ncredential = {cred:?}\n\
                 extra = 'SECRET-EXTRA'\n"
            ),
        );
        let (code, checks, value) = host.health();
        assert_eq!(code, command::EXIT_FAIL);
        assert_eq!(checks, ["settings ok", "credential fail"], "{value}");
        let detail = value["checks"][1]["detail"].as_str().unwrap();
        assert!(!detail.contains("SECRET-EXTRA"), "{detail}");

        host.write("host.toml", "[notifier]\n");
        let (code, checks, value) = host.health();
        assert_eq!(code, command::EXIT_FAIL);
        assert_eq!(
            checks,
            ["settings ok", "channels warn", "credential fail"],
            "{value}"
        );
    }

    #[test]
    fn health_rejects_extra_args_and_request_before_hub() {
        let usage = command::EXIT_USAGE;
        for bad in [
            &["health", "extra"][..],
            &["notifier", "health", "extra"],
            &["health", "--unknown"],
            &["notifier", "health", "--json", "extra"],
            &["health", "--json=true"],
        ] {
            let (code, out, err) = call(bad, "");
            assert_eq!((code, out.as_str()), (usage, ""), "{bad:?}");
            assert!(err.contains("unexpected argument"), "{err}");
            assert!(err.contains(HEALTH_USAGE), "{err}");
        }

        for (args, stdin) in [
            (&["health", "--request", "-"][..], "{}"),
            (&["health", "--request", "-"], "not json"),
            (&["health", "--request=-", "--json"], "{"),
            (&["notifier", "health", "--request", "-"], "not json"),
            (&["notifier", "--request", "missing.json", "health"], ""),
            (&["--host-file", "h.toml", "health", "--request"], ""),
        ] {
            let (code, out, err) = call(args, stdin);
            assert_eq!((code, out.as_str()), (usage, ""), "{args:?}");
            assert!(err.contains("health takes no --request"), "{err}");
            assert!(err.contains(HEALTH_USAGE), "{err}");
        }

        let serve = ["--host-file", "health", "--request", "-", "serve"];
        let serve: Vec<String> = serve.into_iter().map(String::from).collect();
        assert!(raw_usage_error(&serve).is_none());

        for (args, request) in [
            (&["notifier", "health", "extra"][..], None),
            (&["notifier", "health"], Some(serde_json::json!({}))),
        ] {
            let ctx = Ctx {
                args: args.iter().map(|a| (*a).to_owned()).collect(),
                request,
                ..Ctx::default()
            };
            let err = Notifier.run(&ctx).unwrap_err();
            assert!(err.is::<Usage>(), "{args:?}: {err}");
        }
    }

    #[test]
    fn wakes_rejects_request_and_bad_flags_before_hub() {
        let usage = command::EXIT_USAGE;
        for (args, stdin) in [
            (&["wakes", "--request", "-"][..], "{}"),
            (&["wakes", "--request", "-"], "not json"),
            (&["wakes", "--request=-", "--json"], "{"),
            (&["notifier", "--request", "missing.json", "wakes"], ""),
            (&["--host-file", "h.toml", "wakes", "--request"], ""),
        ] {
            let (code, out, err) = call(args, stdin);
            assert_eq!((code, out.as_str()), (usage, ""), "{args:?}");
            assert!(err.contains("wakes takes no --request"), "{err}");
        }
        let serve = ["--host-file", "wakes", "--request", "-", "serve"];
        let serve: Vec<String> = serve.into_iter().map(String::from).collect();
        assert!(raw_usage_error(&serve).is_none());

        for bad in [
            &["wakes", "--unknown"][..],
            &["wakes", "--day", "20261218", "--days", "2"],
            &["notifier", "wakes", "--stage", "bad"],
            &["wakes", "--event", "--open"],
            &["wakes", "--json", "--day", "bad"],
        ] {
            let (code, out, err) = call(bad, "");
            assert_eq!((code, out.as_str()), (usage, ""), "{bad:?}");
            assert!(err.contains("usage: hgl-ai notifier wakes"), "{err}");
        }
    }

    #[test]
    fn tasks_takes_one_id_and_no_request() {
        for (args, want) in [
            (&["tasks"][..], TASKS_USAGE),
            (&["tasks", "a.b"], TASKS_USAGE),
            (&["tasks", "0123456789ABCDEF"], TASKS_USAGE),
            (&["tasks", "0123456789abcdef", "more"], TASKS_USAGE),
            (
                &["tasks", "0123456789abcdef", "--request", "-"],
                "tasks takes no --request",
            ),
        ] {
            let (code, out, err) = call(args, "not json");
            assert_eq!((code, out.as_str()), (command::EXIT_USAGE, ""), "{args:?}");
            assert!(err.contains(want), "{err}");
        }
    }

    #[test]
    fn report_rejects_request_and_bad_flags_before_hub() {
        let usage = command::EXIT_USAGE;
        for (args, stdin) in [
            (&["report", "show", "--request", "-"][..], "{}"),
            (&["report", "show", "--request", "-"], ""),
            (
                &["report", "show", "2", "--request=-", "--json"],
                "not json",
            ),
            (&["report", "show", "--request", "missing.json"], ""),
            (&["--request", "missing.json", "report", "list"], ""),
            (
                &["report", "list", "--from", "seat-a", "--request", "-"],
                "{",
            ),
            (&["report", "post", "--body", "b", "--request", "-"], "{"),
            (
                &["--host-file", "h.toml", "report", "list", "--request"],
                "",
            ),
        ] {
            let (code, out, err) = call(args, stdin);
            assert_eq!((code, out.as_str()), (usage, ""), "{args:?}");
            assert!(err.contains(REPORT_REQUEST), "{err}");
        }
        let serve = ["--host-file", "report", "--request", "-", "serve"];
        let serve: Vec<String> = serve.into_iter().map(String::from).collect();
        assert!(raw_usage_error(&serve).is_none());

        for bad in [
            &["report"][..],
            &["report", "show", "0"],
            &["report", "show", "last"],
            &["report", "show", "1", "2"],
            &["report", "show", "--from", "Seat A"],
            &["report", "show", "--max", "1", "--json"],
            &["report", "list", "--from", "Seat A"],
            &["report", "list", "--from", "a", "--from", "b"],
            &["report", "list", "--from", "a", "--gate-speed"],
        ] {
            let (code, out, err) = call(bad, "");
            assert_eq!((code, out.as_str()), (usage, ""), "{bad:?}");
            assert!(err.contains("usage: hgl-ai report post"), "{err}");
        }
    }
}
