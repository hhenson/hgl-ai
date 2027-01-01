//! `hgl-ai forge override WAY ITEM --reason "..." [--thread ID] [--id ID]`
//! (design/v3/3-contracts.md, "One command shape"): the operator's side of
//! `req.forge.override`. After the notifier's `way.rs`. The arguments are checked before
//! the hub is reached.
use crate::text::plain;
use anyhow::{Context as _, Result, anyhow, bail};
use chrono::Duration;
use hgl_ai_kit::{
    Answer, Draft, Hub, Override, Reply, State, UtcClock,
    command::{self, Command, Ctx, Done, Usage, WithValue},
    hub::{is_id, is_repo, nats::NatsHub},
    settings,
    way::{SKIP, UNSKIP},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;

pub(crate) const READ: &str = "read";
const WAYS: [&str; 3] = [READ, SKIP, UNSKIP];

/// `[forge.override]` of the host file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Figures {
    /// How long `hgl-ai forge override` waits for the answer.
    pub answer_wait_s: u32,
}

impl Default for Figures {
    fn default() -> Self {
        Self { answer_wait_s: 300 }
    }
}

impl Figures {
    pub(crate) fn valid(self) -> crate::Result<Self> {
        if self.answer_wait_s == 0 {
            return Err(crate::invalid("a figure of [forge.override] is 0"));
        }
        Ok(self)
    }

    /// The figures of the host file for one command run. Most operator hosts have no
    /// `[forge]`, and a bad table must not hold up a way out, so defaults stay in force
    /// with the reason why.
    pub(crate) fn for_command(file: &Path) -> (Self, Option<String>) {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Table {
            #[serde(rename = "override")]
            overrides: Figures,
        }
        if !file.exists() {
            return (Self::default(), None);
        }
        let read = settings::load_from::<Table>(file, "forge")
            .map_err(|e| e.to_string())
            .and_then(|table| table.overrides.valid().map_err(|e| e.to_string()));
        match read {
            Ok(figures) => (figures, None),
            Err(why) => {
                let first = why.lines().next().unwrap_or_default().to_owned();
                (Self::default(), Some(first))
            }
        }
    }
}

const TEXT: &str =
    "usage: hgl-ai forge override read REPO N --reason REASON [--thread ID] [--id ID]
       hgl-ai forge override <skip|unskip> MESSAGE --reason REASON [--thread ID] [--id ID]
read: the adaptor reads the issue or pull request on the forge and states it again.
skip: sets aside one message that the adaptor cannot get past. unskip: gives it again.";

fn usage(why: impl std::fmt::Display) -> anyhow::Error {
    Usage(format!("{why}\n{TEXT}")).into()
}

/// One override as the operator typed it, checked and not sent.
#[derive(Debug, Clone, PartialEq)]
pub struct Order {
    /// The way and its item, for the answer's line.
    what: String,
    id: Option<String>,
    body: Value,
}

/// The unit's ways: `hgl-ai forge override` alone.
pub fn list() -> Done {
    Done::new(json!(WAYS), WAYS.join("\n") + "\n")
}

/// Read the arguments after `override`.
pub fn parse(args: &[&str]) -> Result<Order> {
    let (what, way, item, options) = match args {
        [READ, repo, number, options @ ..] => {
            if !is_repo(repo) {
                return Err(usage(format!("{repo:?} is not a repository")));
            }
            let n = number.parse::<u64>().ok().filter(|n| *n > 0);
            let n = n.ok_or_else(|| {
                usage(format!(
                    "{number:?} is not the number of an issue or a pull request"
                ))
            })?;
            let item = json!({ "repo": repo, "number": n });
            (format!("{READ} {repo}#{n}"), READ, item, options)
        }
        [way @ (SKIP | UNSKIP), message, options @ ..] => {
            if !is_id(message) {
                return Err(usage(format!("{message:?} is not a message id")));
            }
            let item = json!({ "id": message });
            (format!("{way} {message}"), *way, item, options)
        }
        [way, ..] if !WAYS.contains(way) => {
            return Err(usage(format!("{way:?} is not a way of forge")));
        }
        _ => return Err(usage("override needs a way and its item")),
    };
    let (mut reason, mut thread, mut id) = (None, None, None);
    let mut rest = options;
    while let [flag, tail @ ..] = rest {
        let slot = match *flag {
            "--reason" => &mut reason,
            "--thread" => &mut thread,
            "--id" => &mut id,
            _ => return Err(usage(format!("unexpected argument {flag:?}"))),
        };
        let [value, tail @ ..] = tail else {
            return Err(usage(format!("{flag} needs a value")));
        };
        if slot.replace((*value).to_owned()).is_some() {
            return Err(usage(format!("{flag} is given twice")));
        }
        rest = tail;
    }
    let reason = reason
        .filter(|r| !r.trim().is_empty())
        .ok_or_else(|| usage("an override needs --reason"))?;
    if let Some(id) = id.as_deref().filter(|id| !is_id(id)) {
        return Err(usage(format!("--id {id:?} is not a request id")));
    }
    let mut body = json!({ "way": way, "item": item, "reason": reason });
    if let Some(thread) = thread {
        body["thread"] = json!(thread);
    }
    // `override.v1`'s own rules, such as the thread's length.
    serde_json::from_value::<Override>(body.clone())?
        .check()
        .map_err(usage)?;
    Ok(Order { what, id, body })
}

impl Order {
    /// The request's body: `override.v1`, or `override.forge.v1` for `read`.
    pub fn body(&self) -> &Value {
        &self.body
    }

    /// Send it as `hub`'s identity, which has to be the operator's, and wait for the answer.
    pub async fn send(&self, hub: &dyn Hub, wait: &(Figures, Option<String>)) -> Result<Done> {
        let mut draft = Draft::new("req.forge.override", self.body.clone());
        if let Some(id) = &self.id {
            draft = draft.id(id);
        }
        let until = hub.clock().now() + Duration::seconds(wait.0.answer_wait_s.into());
        let (id, reply) = match hub.request(draft, until).await? {
            Answer::Reply(m) => Reply::of(&m.body).context("invalid reply")?,
            Answer::NoAnswer { id } => {
                let id = plain(&id, false);
                let wrong = wait.1.as_ref().map(|why| format!(", the default: {why}"));
                bail!(
                    "no answer to {id} in {} s ([forge.override] answer_wait_s{}), so its \
                     outcome is not known: ask again with --id {id}",
                    wait.0.answer_wait_s,
                    wrong.unwrap_or_default()
                )
            }
        };
        let value = reply.body(&id);
        // What the hub gave is another's text.
        let id = plain(&id, false);
        let what = &self.what;
        let state = match reply.state {
            State::Refused => {
                let reason = reply.with_reason().reason.unwrap_or_default();
                let reason = plain(&reason, false);
                let why = anyhow!("{what} refused: {reason} ({id})");
                return Err(WithValue::new(why, value).into());
            }
            State::Done => "done",
            State::Accepted => "accepted, its record follows",
        };
        Ok(Done::new(value, format!("{what} {state} ({id})\n")))
    }
}

/// The command group `hgl-ai forge`.
pub struct Forge;

impl Command for Forge {
    fn unit(&self) -> &str {
        "forge"
    }

    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn run(&self, ctx: &Ctx) -> Result<Done> {
        let args: Vec<&str> = ctx.args.iter().map(String::as_str).collect();
        let args = args.strip_prefix(&["forge"]).unwrap_or(&args);
        // A way out is read whole before the hub is reached, and its list needs no hub.
        let order = match args {
            ["override", ..] if ctx.request.is_some() => {
                return Err(usage("override takes no --request"));
            }
            ["override"] => return Ok(list()),
            ["override", rest @ ..] => parse(rest)?,
            _ => return Err(usage("forge has one command, override")),
        };
        // The hub takes an override from the operator alone, so it goes with the caller's
        // own `[hub]` and never by a seat's relay.
        let host = ctx.host_file()?;
        let cfg: settings::HubSettings = settings::load_from(&host, "hub")?;
        let wait = Figures::for_command(&host);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let hub =
                    NatsHub::connect(&cfg.url, &cfg.credential_path()?, Arc::new(UtcClock)).await?;
                use crate::adaptor::rules::{RECORD, command_wait};
                let live = match hub.doc_get(RECORD).await {
                    Ok(Some(doc)) => command_wait(&doc.value, wait.0),
                    Ok(None) => Ok(None),
                    Err(_) => Err(crate::invalid("cannot read the rules record")),
                };
                let wait = match live {
                    Ok(Some(figures)) => (figures, None),
                    Ok(None) => wait,
                    Err(error) => {
                        tracing::warn!(%error, "using the local forge override wait");
                        wait
                    }
                };
                order.send(&hub, &wait).await
            })
    }
}

/// The program as `hgl-ai forge`.
pub fn main() -> std::process::ExitCode {
    command::main(&Forge)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt as _;
    use hgl_ai_kit::hub::memory::MemoryHub;

    #[test]
    fn the_arguments_become_the_request() {
        let read = parse(&["read", "demo", "12", "--reason", "a webhook was lost"]).unwrap();
        assert_eq!(
            read.body(),
            &json!({"way":"read","item":{"repo":"demo","number":12},"reason":"a webhook was lost"})
        );
        for way in [SKIP, UNSKIP] {
            let args = [
                way, "m-1", "--thread", "c-1", "--reason", "x", "--id", "o-1",
            ];
            let order = parse(&args).unwrap();
            assert_eq!(
                order.body(),
                &json!({"way":way,"item":{"id":"m-1"},"reason":"x","thread":"c-1"})
            );
            assert_eq!(order.id.as_deref(), Some("o-1"));
        }
        assert_eq!(list().text, "read\nskip\nunskip\n");
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_is_printed_without_what_steers_a_terminal() {
        let (bus, _) = MemoryHub::scripted();
        bus.only("req.forge.override", &["operator"]);
        let forge = bus.connect("forge");
        let mut requests = forge.requests("forge").await.unwrap();
        let operator = bus.connect("operator");
        let order = parse(&["read", "demo", "12", "--reason", "x", "--id", "o-1"]).unwrap();
        let served = async {
            let given = requests.next().await.unwrap().unwrap();
            let msg = given.message.clone().unwrap();
            let reply = Reply::refused("not \u{1b}[2J\u{202e}now\nread demo#12 done");
            forge.answer(&msg, reply.body(&msg.env.id)).await.unwrap();
        };
        let wait = (Figures::default(), None);
        let (sent, ()) = tokio::join!(order.send(&operator, &wait), served);
        assert_eq!(
            sent.unwrap_err().to_string(),
            "read demo#12 refused: not  [2J now read demo#12 done (o-1)"
        );
    }

    #[test]
    fn wrong_arguments_are_a_usage_error() {
        for args in [
            &["read"][..],
            &["read", "demo", "--reason", "x"],
            &["read", "demo", "0", "--reason", "x"],
            &["read", "owner/demo", "12", "--reason", "x"],
            &["skip"],
            &["skip", "m 1", "--reason", "x"],
            &["skip", "m-1"],
            &["skip", "m-1", "--reason", " "],
            &["skip", "m-1", "--reason", "x", "--reason", "y"],
            &["skip", "m-1", "--reason"],
            &["skip", "m-1", "--reason", "x", "--id", "a b"],
            &["skip", "m-1", "--reason", "x", "--force"],
            &["renew", "demo", "--reason", "x"],
        ] {
            assert!(parse(args).unwrap_err().is::<Usage>(), "{args:?}");
        }
    }

    #[test]
    fn override_figures_are_validated_and_bad_host_files_fall_back_to_defaults() {
        assert_eq!(Figures::default().valid().unwrap().answer_wait_s, 300);
        assert!(Figures { answer_wait_s: 0 }.valid().is_err());

        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("absent.toml");
        assert_eq!(Figures::for_command(&missing), (Figures::default(), None));

        let file = dir.path().join("host.toml");
        std::fs::write(&file, "[forge.override]\nanswer_wait_s = 45\n").unwrap();
        assert_eq!(
            Figures::for_command(&file),
            (Figures { answer_wait_s: 45 }, None)
        );

        for bad in [
            "[forge.override]\nanswer_wait_s = 0\n",
            "[forge.override]\nanswer_wait_s = 'x'\n",
            "[forge.override]\nunknown = 1\n",
        ] {
            std::fs::write(&file, bad).unwrap();
            let (figures, wrong) = Figures::for_command(&file);
            assert_eq!(figures, Figures::default(), "{bad}");
            assert!(wrong.is_some(), "{bad}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_answer_that_does_not_come_waits_as_the_setting_says() {
        let (bus, clock) = MemoryHub::scripted();
        bus.only("req.forge.override", &["operator"]);
        let order = parse(&["skip", "m-1", "--reason", "r", "--id", "o-1"]).unwrap();
        let operator = bus.connect("operator");
        let wait = (Figures { answer_wait_s: 20 }, Some("it is bad".to_owned()));
        let mut sent = std::pin::pin!(order.send(&operator, &wait));
        clock.advance(Duration::zero());
        assert!(futures::poll!(sent.as_mut()).is_pending());
        clock.advance(Duration::seconds(19));
        assert!(futures::poll!(sent.as_mut()).is_pending());
        clock.advance(Duration::seconds(1));
        let error = sent.await.unwrap_err().to_string();
        for part in [
            "in 20 s",
            "[forge.override] answer_wait_s, the default: it is bad",
            "--id o-1",
        ] {
            assert!(error.contains(part), "{error}");
        }
    }
}
