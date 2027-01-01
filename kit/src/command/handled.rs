//! `hgl-ai <unit> handled [--host HOST] [--json]`: the messages that a running service
//! handled last, each with what it cost (kit/README.md, "What a handled message cost").

use anyhow::{Context as _, Result, anyhow, bail};
use chrono::Duration;
use serde_json::json;

use super::{Ctx, Done, Usage, hub};
use crate::hub::{Answer, Draft, Hub, is_host};
use crate::settings;
use crate::way::{Check, Reply, State};

/// A service answers between two messages, and one message can take many seconds.
const WAIT: Duration = Duration::seconds(60);

/// Whether the words ask for it, and of which host.
pub(super) fn asked(unit: &str, ctx: &Ctx) -> Result<Option<Option<String>>> {
    let words: Vec<&str> = ctx.args.iter().map(String::as_str).collect();
    let rest = match words.as_slice() {
        ["handled", rest @ ..] => rest,
        [group, "handled", rest @ ..] if *group == unit => rest,
        _ => return Ok(None),
    };
    match rest {
        [] if ctx.request.is_none() => Ok(Some(None)),
        ["--host", host] if ctx.request.is_none() && is_host(host) => {
            Ok(Some(Some((*host).to_owned())))
        }
        _ => Err(Usage(format!(
            "usage: hgl-ai {unit} handled [--host HOST] [--json]"
        ))
        .into()),
    }
}

/// Ask as the operator, whose host file names the hub in `[hub]`.
pub(super) fn run(unit: &str, host: Option<&str>, ctx: &Ctx) -> Result<Done> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let settings = || Ok(settings::load_from(&ctx.host_file()?, "hub")?);
            show(hub(ctx, settings).await?.as_ref(), unit, host).await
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
    use crate::command::parse;
    use crate::hub::memory::MemoryHub;
    use crate::{Handled, Message, Service, Unit};

    #[test]
    fn the_words_name_the_service_and_its_host() {
        let of = |words: &[&str]| {
            let args: Vec<_> = words.iter().map(|w| (*w).to_owned()).collect();
            asked("demo", &parse(&args, &mut std::io::empty()).unwrap())
        };
        assert_eq!(of(&["handled"]).unwrap(), Some(None));
        assert_eq!(of(&["demo", "handled", "--json"]).unwrap(), Some(None));
        let host = Some(Some("host-a".to_owned()));
        assert_eq!(of(&["demo", "handled", "--host", "host-a"]).unwrap(), host);
        for other in [&[][..], &["demo"], &["show", "handled"]] {
            assert_eq!(of(other).unwrap(), None, "{other:?}");
        }
        for bad in [
            &["handled", "x"][..],
            &["handled", "--host"],
            &["handled", "--host", "a b"],
        ] {
            assert!(of(bad).unwrap_err().is::<Usage>(), "{bad:?}");
        }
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
