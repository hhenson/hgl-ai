//! `hgl-ai GROUP handled [--unit UNIT] [--host HOST] [--json]`: the messages that a running
//! service handled last, each with what it cost (kit/README.md, "What a handled message cost").

use anyhow::{Context as _, Result, anyhow, bail};
use chrono::Duration;
use serde_json::json;

use super::{Ctx, Done, Usage, hub};
use crate::hub::{Answer, Draft, Hub, is_host, is_kind};
use crate::settings;
use crate::way::{Check, Reply, State};

/// A service answers between two messages, and one message can take many seconds.
const WAIT: Duration = Duration::seconds(60);

/// The service that is asked, and which instance of it.
#[derive(Debug, PartialEq)]
pub(super) struct Asked {
    unit: String,
    host: Option<String>,
}

/// Whether the words ask for it, in the program of `unit`. The front passes on the group that
/// was typed, which need not be the unit's name (`land` is the lander's), and the kit does not
/// know a program's groups: so any one word can come before `handled`. Words after it that are
/// no options are left to the unit, where the first word is not its name.
pub(super) fn asked(unit: &str, ctx: &Ctx) -> Result<Option<Asked>> {
    let words: Vec<&str> = ctx.args.iter().map(String::as_str).collect();
    let (group, rest) = match words.as_slice() {
        ["handled", rest @ ..] => (unit, rest),
        [group, "handled", rest @ ..] => (*group, rest),
        _ => return Ok(None),
    };
    if group != unit && rest.first().is_some_and(|word| !word.starts_with("--")) {
        return Ok(None);
    }
    let usage = || {
        Usage(format!(
            "usage: hgl-ai {group} handled [--unit UNIT] [--host HOST] [--json]"
        ))
    };
    if ctx.request.is_some() {
        return Err(usage().into());
    }
    let (mut of, mut host) = (None, None);
    let mut rest = rest.iter();
    while let Some(flag) = rest.next() {
        let value = rest.next().ok_or_else(usage)?;
        let (slot, good) = match *flag {
            "--unit" => (&mut of, is_unit(value)),
            "--host" => (&mut host, is_host(value)),
            _ => return Err(usage().into()),
        };
        if !good || slot.replace((*value).to_owned()).is_some() {
            return Err(usage().into());
        }
    }
    Ok(Some(Asked {
        unit: of.unwrap_or_else(|| unit.to_owned()),
        host,
    }))
}

fn is_unit(name: &str) -> bool {
    !name.contains('.') && is_kind(&format!("req.{name}.health"))
}

/// Ask as the operator, whose host file names the hub in `[hub]`.
pub(super) fn run(asked: &Asked, ctx: &Ctx) -> Result<Done> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let settings = || Ok(settings::load_from(&ctx.host_file()?, "hub")?);
            let hub = hub(ctx, settings).await?;
            show(hub.as_ref(), &asked.unit, asked.host.as_deref()).await
        })
}

async fn show(hub: &dyn Hub, unit: &str, host: Option<&str>) -> Result<Done> {
    let mut ask = Draft::new(format!("req.{unit}.health"), json!({ "handled": true }));
    if let Some(host) = host {
        ask = ask.host(host);
    }
    let Answer::Reply(m) = hub.request(ask, hub.clock().now() + WAIT).await? else {
        bail!(
            "{unit} did not answer within {} s: it may be at a message, or not run",
            WAIT.num_seconds()
        );
    };
    let (_, reply) = Reply::of(&m.body).context("invalid reply")?;
    if reply.state != State::Done {
        let why = reply.with_reason().reason.unwrap_or_default();
        bail!("{unit} refused: {why}");
    }
    let value = reply.value.context("no health in the reply")?;
    let checks: Vec<Check> = serde_json::from_value(value["checks"].clone())?;
    let row = checks.into_iter().find(|c| c.name == "handled");
    let row = row.ok_or_else(|| anyhow!("this version of {unit} does not keep what it handled"))?;
    Ok(Done::new(value, row.detail + "\n"))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;

    use super::*;
    use crate::clock::Clock as _;
    use crate::command::{Command, EXIT_FAIL, parse, run_parsed};
    use crate::hub::memory::MemoryHub;
    use crate::{Handled, Message, Service, Unit};

    #[test]
    fn the_words_name_the_service_and_its_host() {
        let of = |words: &[&str]| {
            let args: Vec<_> = words.iter().map(|w| (*w).to_owned()).collect();
            asked("demo", &parse(&args, &mut std::io::empty()).unwrap())
        };
        let is = |unit: &str, host: Option<&str>| {
            let (unit, host) = (unit.to_owned(), host.map(str::to_owned));
            Some(Asked { unit, host })
        };
        // `show` is a group of the unit by another name.
        for group in [&[][..], &["demo"], &["show"]] {
            let of = |rest: &[&str]| of(&[group, &["handled"], rest].concat()).unwrap();
            assert_eq!(of(&["--json"]), is("demo", None));
            assert_eq!(of(&["--host", "host-a"]), is("demo", Some("host-a")));
            let other = ["--host", "host-a", "--unit", "seat-b"];
            assert_eq!(of(&other), is("seat-b", Some("host-a")));
        }
        for other in [&[][..], &["demo"], &["show", "handled", "x"]] {
            assert_eq!(of(other).unwrap(), None, "{other:?}");
        }
        for bad in [
            &["handled", "x"][..],
            &["handled", "--host"],
            &["handled", "--host", "a b"],
            &["handled", "--unit", "a.b"],
            &["handled", "--unit", "a", "--unit", "b"],
            &["show", "handled", "--other", "a"],
        ] {
            assert!(of(bad).unwrap_err().is::<Usage>(), "{bad:?}");
        }
    }

    /// The lander's program: its group is `land`.
    struct Land;

    impl Command for Land {
        fn unit(&self) -> &str {
            "lander"
        }
        fn version(&self) -> &str {
            "v1"
        }
        fn run(&self, _: &Ctx) -> Result<Done> {
            bail!("the unit has the words")
        }
    }

    /// Through the dispatcher of every program, as the front starts it. The relay cannot be
    /// used, so its error shows that the kit took the words.
    #[test]
    fn a_group_by_another_name_reaches_the_command() {
        let call = |args: &[&str]| {
            let args: Vec<_> = args.iter().map(|a| (*a).to_owned()).collect();
            let mut ctx = parse(&args, &mut std::io::empty()).unwrap();
            ctx.env.insert("HGL_AI_RELAY".into(), "hub:4222".into());
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let stdin = &mut std::io::empty();
            let code = run_parsed(&Land, &args, Ok(ctx), stdin, &mut out, &mut err);
            assert_eq!(code, EXIT_FAIL);
            String::from_utf8(err).unwrap()
        };
        for args in [
            &["land", "handled"][..],
            &["land", "handled", "--unit", "builder", "--host", "host-w"],
        ] {
            let err = call(args);
            assert!(err.contains("HGL_AI_RELAY"), "{args:?}: {err}");
        }
        let err = call(&["land", "status"]);
        assert_eq!(err, "lander: the unit has the words\n");
    }

    struct Worker;

    #[async_trait]
    impl Unit for Worker {
        async fn handle(&self, ctx: &crate::Ctx, _: &Message) -> Handled {
            ctx.hub.doc_get("doc.demo.a").await.unwrap();
            Handled::Done
        }
    }

    /// More than the row of an ordinary health names, so none hides another.
    #[tokio::test(start_paused = true)]
    async fn the_operator_reads_every_message_kept_the_newest_first() {
        let (bus, clock) = MemoryHub::scripted();
        bus.only("req.demo.health", &["operator"]);
        let demo = Arc::new(bus.connect("demo"));
        let mut running = Service::new("demo", "v1", demo.clone())
            .boot(clock.now(), None)
            .consume(&["evt.demo.x"])
            .history(7)
            .start(Worker)
            .await
            .unwrap();
        let operator = bus.connect("operator");
        let none = show(&operator, "demo", None).await.unwrap();
        assert_eq!(none.text, "no message yet\n");
        for n in 1..=8 {
            let draft = Draft::new("evt.demo.x", json!({})).id(format!("m{n}"));
            demo.publish(draft).await.unwrap();
        }
        running
            .wait(|s| s.handled.last().is_some_and(|h| h.1 == "m8"))
            .await;
        let done = show(&operator, "demo", None).await.unwrap();
        let lines: Vec<_> = (2..=8)
            .rev()
            .map(|n| format!("evt.demo.x m{n}: 0 ms, 1 hub calls, 0 writes\n"))
            .collect();
        let text = format!("the last 7, the newest first:\n{}", lines.concat());
        assert_eq!(done.text, text);
        assert_eq!(done.value["unit"], "demo");
        running.stop().await.unwrap();
    }
}
