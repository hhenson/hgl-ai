use std::{
    io::{BufRead, Read, Write},
    sync::Arc,
};

use anyhow::{Context, Result};
use hgl_ai_kit::{UtcClock, command, hub::nats::NatsHub, settings};
use hgl_ai_notifier::{
    report::{self, BODY_BYTES, Body, Cmd},
    sender, service,
    settings::Live,
    wake, way,
};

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

/// `hgl-ai report`. A report is this unit's own document, which the hub lets no other write:
/// `post` goes with `[notifier.hub]`, and `list` reads as [`reader`] has it.
fn report(ctx: &command::Ctx, stdin: &mut dyn BufRead) -> Result<command::Done> {
    if ctx.request.is_some() {
        return Err(command::Usage("report takes no --request".into()).into());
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

struct Notifier;

impl command::Command for Notifier {
    fn unit(&self) -> &str {
        "notifier"
    }

    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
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
            [] | ["serve"] => None,
            _ => {
                let text = "usage: hgl-ai notifier serve | health | wakes [OPTIONS] | override\n\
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

/// Whether raw CLI arguments invoke `wakes` with `--request` (in either form).
/// Checked before `command::parse` reads and decodes the request payload, so
/// malformed or unreadable payloads still fail with `Usage` (exit 2).
fn wakes_has_request(args: &[String]) -> bool {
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
    let words = words.strip_prefix(&["notifier"]).unwrap_or(&words);
    has_request && matches!(words, ["wakes", ..])
}

fn run_args(
    args: &[String],
    parse: impl FnOnce(&[String], &mut dyn Read) -> Result<command::Ctx>,
    stdin: &mut dyn Read,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let parsed = if wakes_has_request(args) {
        Err(command::Usage("wakes takes no --request".into()).into())
    } else {
        parse(args, stdin)
    };
    command::run_parsed(&Notifier, args, parsed, stdin, out, err)
}

fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if wakes_has_request(&args) {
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
        assert!(!wakes_has_request(&serve));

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
}
