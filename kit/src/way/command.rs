//! The operator's `override skip` and `override unskip` commands.

use anyhow::{Context, Result, anyhow, bail};
use chrono::Duration;
use serde_json::{Value, json};

use super::{Item, Override, Reply, SKIP, State, UNSKIP};
use crate::command::{Done, Usage, WithValue};
use crate::hub::{Answer, Draft, Hub, is_id};

const WAYS: [&str; 2] = [SKIP, UNSKIP];
const LITERAL: &str = "--message=";

/// The two ways common to every service.
pub fn list() -> Done {
    Done::new(json!(WAYS), WAYS.join("\n") + "\n")
}

/// The message as it appears in a command shown to the operator.
pub fn typed(id: &str) -> String {
    if id.starts_with("--") {
        format!("{LITERAL}{id}")
    } else {
        id.to_owned()
    }
}

/// A checked request for one service.
#[derive(Debug, Clone, PartialEq)]
pub struct Order {
    unit: String,
    way: &'static str,
    message: String,
    id: Option<String>,
    body: Value,
}

/// Read the words after `override`. The unit names the service that will receive the request.
pub fn parse(unit: &str, args: &[&str]) -> Result<Order> {
    let usage = |why: &str| {
        Usage(format!(
            "{why}\nusage: hgl-ai {unit} override <skip|unskip> MESSAGE \
             --reason REASON [--thread ID] [--id ID]\n\
             A message whose id begins with -- is written --message=ID."
        ))
    };
    let [way, message, options @ ..] = args else {
        return Err(usage("override needs a way and a message").into());
    };
    let Some(way) = WAYS.into_iter().find(|w| w == way) else {
        return Err(usage(&format!("{way:?} is not a way of {unit}")).into());
    };
    let message = message.strip_prefix(LITERAL).unwrap_or(message);
    if !is_id(message) {
        return Err(usage(&format!("{message:?} is not a message id")).into());
    }
    let (mut reason, mut thread, mut id) = (None, None, None);
    let mut options = options.iter().copied();
    while let Some(flag) = options.next() {
        let slot = match flag {
            "--reason" => &mut reason,
            "--thread" => &mut thread,
            "--id" => &mut id,
            _ => return Err(usage(&format!("unexpected argument {flag:?}")).into()),
        };
        let Some(value) = options.next() else {
            return Err(usage(&format!("{flag} needs a value")).into());
        };
        if slot.replace(value.to_owned()).is_some() {
            return Err(usage(&format!("{flag} is given twice")).into());
        }
    }
    let reason = reason
        .filter(|r| !r.trim().is_empty())
        .ok_or_else(|| usage("an override needs --reason"))?;
    if let Some(id) = id.as_deref().filter(|id| !is_id(id)) {
        return Err(usage(&format!("--id {id:?} is not a request id")).into());
    }
    let request = Override {
        way: way.to_owned(),
        item: Item::id(message),
        reason,
        thread,
        value: None,
        extra: Default::default(),
    };
    request.check().map_err(|why| usage(&why))?;
    Ok(Order {
        unit: unit.to_owned(),
        way,
        message: message.to_owned(),
        id,
        body: serde_json::to_value(request)?,
    })
}

impl Order {
    /// The request's `override.v1` body.
    pub fn body(&self) -> &Value {
        &self.body
    }

    /// Send as the operator, using the service's validated wait for this request.
    // new-copy: exception: #6485 moves the units to this reply handler in separate changes.
    pub async fn send(&self, hub: &dyn Hub, wait: Duration) -> Result<Done> {
        let mut draft = Draft::new(format!("req.{}.override", self.unit), self.body.clone());
        if let Some(id) = &self.id {
            draft = draft.id(id);
        }
        let until = hub.clock().now() + wait;
        let (id, reply) = match hub.request(draft, until).await? {
            Answer::Reply(m) => Reply::of(&m.body).context("invalid reply")?,
            Answer::NoAnswer { id } => {
                bail!("no answer to {id}, so its outcome is not known: ask again with --id {id}")
            }
        };
        let value = reply.body(&id);
        let (way, message) = (self.way, &self.message);
        let state = match reply.state {
            State::Refused => {
                let reason = reply.with_reason().reason.unwrap_or_default();
                let why = anyhow!("{way} {message} refused: {reason} ({id})");
                return Err(WithValue::new(why, value).into());
            }
            State::Done => "done",
            State::Accepted => "accepted, its record follows",
        };
        let mut text = format!("{way} {message} {state} ({id})\n");
        for what in reply.set_aside().unwrap_or_default() {
            text += &format!("  set aside: {}\n", what.replace(char::is_control, " "));
        }
        Ok(Done::new(value, text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Clock;
    use crate::hub::memory::MemoryHub;
    use crate::testing::schema::Schemas;
    use futures::StreamExt as _;
    use std::path::Path;

    #[test]
    fn the_ways_match_their_contract() {
        let mut schemas = Schemas::built();
        let schema = Path::new("contracts/common/override.v1.schema.json");
        assert_eq!(list().text, "skip\nunskip\n");
        assert_eq!(list().value, json!(["skip", "unskip"]));
        for way in WAYS {
            let order = parse(
                "demo",
                &[
                    way,
                    "evt-1",
                    "--thread",
                    "q-1",
                    "--reason",
                    "it is stuck",
                    "--id",
                    "o-1",
                ],
            )
            .unwrap();
            let errors = schemas.validate(schema, order.body());
            assert!(errors.is_empty(), "{way}: {errors:?}");
            assert_eq!(
                order.body(),
                &json!({
                    "way": way, "item": {"id": "evt-1"}, "reason": "it is stuck", "thread": "q-1"
                })
            );
            assert_eq!(order.id.as_deref(), Some("o-1"));
        }
        for bad in [
            &["skip"][..],
            &["skip", "evt-1"],
            &["skip", "evt-1", "--reason", " "],
            &["merge", "evt-1", "--reason", "r"],
            &["skip", "evt-1", "--reason", "r", "--id", "a b"],
            &["skip", "evt-1", "--reason", "r", "--reason", "s"],
            &["skip", "evt-1", "--reason", "r", "--thread", ""],
            &[
                "skip",
                "evt-1",
                "--reason",
                "r",
                "--thread",
                &"x".repeat(129),
            ],
            &["skip", "evt-1", "--reason", "r", "--id"],
            &["skip", "evt-1", "--reason", "r", "--force"],
            &["skip", "--message=", "--reason", "r"],
            &["skip", "--message=a b", "--reason", "r"],
        ] {
            assert!(parse("demo", bad).unwrap_err().is::<Usage>(), "{bad:?}");
        }
    }

    fn routed(words: &[&str]) -> (Order, bool) {
        let args = ["forge", "override"]
            .into_iter()
            .chain(words.iter().copied())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let ctx = crate::command::parse(&args, &mut std::io::empty()).unwrap();
        let words = ctx.args[2..].iter().map(String::as_str).collect::<Vec<_>>();
        (parse("forge", &words).unwrap(), ctx.json)
    }

    #[test]
    fn a_value_named_thread_leaves_the_trailing_output_flag_in_place() {
        for way in WAYS {
            let (order, json) = routed(&[
                way, "m-1", "--reason", "restore", "--id", "--thread", "--json",
            ]);
            assert_eq!(order.id.as_deref(), Some("--thread"));
            assert!(json);
            let (order, json) = routed(&[way, "m-1", "--reason", "--thread", "--json"]);
            assert_eq!(order.body()["reason"], "--thread");
            assert!(json);
        }
    }

    #[test]
    fn a_reason_or_an_id_named_as_a_global_flag_is_kept() {
        for way in WAYS {
            for flag in ["--json", "--request", "--host-file"] {
                let words = [way, "m-1", "--reason", "restore", "--id", flag];
                let (order, json) = routed(&words);
                assert_eq!(order.id.as_deref(), Some(flag));
                assert!(!json);
                let (order, json) = routed(&[&words[..], &["--json"]].concat());
                assert_eq!(order.id.as_deref(), Some(flag));
                assert!(json);
                let (order, json) = routed(&[way, "m-1", "--reason", flag, "--json"]);
                assert_eq!(order.body()["reason"], flag);
                assert!(json);
            }
        }
    }

    #[test]
    fn global_flags_cannot_move_another_message_into_the_order() {
        for way in WAYS {
            let words = [way, "--json", "--thread", "--json", "--reason", "restore"];
            let direct = parse("forge", &words).unwrap();
            assert_eq!(direct.body()["item"]["id"], "--json");
            assert_eq!(direct.body()["thread"], "--json");
            assert_eq!(routed(&words), (direct.clone(), false));
            assert_eq!(
                routed(&[
                    way,
                    "--message=--json",
                    "--thread",
                    "--json",
                    "--reason",
                    "restore"
                ]),
                (direct, false)
            );

            for id in [
                "m-1",
                "--json",
                "--request",
                "--host-file",
                "--message",
                "--thread",
            ] {
                let word = typed(id);
                let (order, json) = routed(&[way, &word, "--reason", "restore", "--json"]);
                assert_eq!(order.body()["item"]["id"], id);
                assert!(json);
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_operator_gets_the_reply_and_its_request_id() {
        let (bus, clock) = MemoryHub::scripted();
        bus.only("req.demo.override", &["operator"]);
        let service = bus.connect("demo");
        let mut requests = service.requests("demo").await.unwrap();
        let operator = bus.connect("operator");
        for (seconds, id, reply, text) in [
            (42, "o-1", Reply::done(), "skip m-1 done (o-1)\n"),
            (
                300,
                "o-2",
                Reply::accepted(),
                "skip m-1 accepted, its record follows (o-2)\n",
            ),
            (
                300,
                "o-3",
                Reply::refused("busy"),
                "skip m-1 refused: busy (o-3)",
            ),
            // Asked again. There is no record to read here: the reply alone tells it.
            (
                300,
                "o-4",
                Reply::value(json!({"set_aside": ["hold of\nd-1", "ask q-1"]})).repeated(),
                "skip m-1 done (o-4)\n  set aside: hold of d-1\n  set aside: ask q-1\n",
            ),
        ] {
            let order = parse("demo", &["skip", "m-1", "--reason", "r", "--id", id]).unwrap();
            let value = reply.body(id);
            let wait = Duration::seconds(seconds);
            let served = async {
                let given = requests.next().await.unwrap().unwrap();
                let msg = given.message.as_ref().unwrap();
                assert_eq!(msg.env.kind, "req.demo.override");
                assert_eq!(msg.env.id, id);
                assert_eq!(msg.env.until, Some(clock.now() + wait));
                assert_eq!(&msg.body, order.body());
                service.answer(msg, value.clone()).await.unwrap();
                given.ack().await.unwrap();
            };
            let (sent, ()) = tokio::join!(order.send(&operator, wait), served);
            if reply.state == State::Refused {
                let error = sent.unwrap_err();
                assert_eq!(error.to_string(), text);
                assert_eq!(error.downcast_ref::<WithValue>().unwrap().value, value);
            } else {
                let done = sent.unwrap();
                assert_eq!(done.text, text);
                assert_eq!(done.value, value);
            }
        }
    }
}
