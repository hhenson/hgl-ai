//! `hgl-ai bridge end turn|wait`: the operator's side of `req.bridge.run`, for a turn or a
//! wait that will not end by itself (hgl-ai#4388). Any bridge takes it, and the one that
//! serves the seat does it ([`routing`]).
use super::*;
use kit::{
    State,
    command::{Done, Usage, WithValue},
    hub::{Seat, is_id},
};

const TEXT: &str = "usage: hgl-ai bridge end turn TURN --reason REASON [--id ID]
       hgl-ai bridge end wait SEAT ASK [--task REPO#ISSUE] --reason REASON [--id ID]
  SEAT  a control seat's name, worker.ROLE.REPO.ISSUE or topic.NAME.REPO.ISSUE
  ASK   the build or the test run that the seat waits for: `hgl-ai bridge status` lists it
  --task  the task of the ask, for a control seat alone";

fn usage(why: impl std::fmt::Display) -> anyhow::Error {
    Usage(format!("{why}\n{TEXT}")).into()
}

/// One end as the operator typed it, checked and not sent.
#[derive(Debug, PartialEq)]
pub(super) struct End {
    body: Value,
    id: Option<String>,
    /// What it ends, for a person.
    what: String,
}

/// Read the words after `end`.
pub(super) fn parse(args: &[&str], contracts: &mut Contracts) -> Result<End> {
    let (words, mut rest) = args.split_at(args.iter().take_while(|a| !a.starts_with("--")).count());
    let mut given: BTreeMap<&str, &str> = BTreeMap::new();
    while let [flag, tail @ ..] = rest {
        if !matches!(*flag, "--reason" | "--id" | "--task") {
            return Err(usage(format!("end takes no {flag:?}")));
        }
        let [value, tail @ ..] = tail else {
            return Err(usage(format!("{flag} needs a value")));
        };
        if given.insert(flag, value).is_some() {
            return Err(usage(format!("{flag} is given twice")));
        }
        rest = tail;
    }
    let task = given.get("--task");
    let (what, named, value) = match words {
        ["turn", _] if task.is_some() => return Err(usage("a turn takes no --task")),
        ["turn", turn] => (format!("turn {turn}"), "turn", json!(turn)),
        ["wait", name, ask] => {
            let seat = seat::parts(name).map_err(|why| usage(format!("{name:?}: {why}")))?;
            let task = match (&seat, task) {
                (Seat::Control { .. }, Some(task)) => super::command::task(task)
                    .map_err(|_| usage(format!("--task {task:?} is not REPO#ISSUE")))?,
                (Seat::Control { .. }, None) => {
                    return Err(usage(
                        "a control seat's wait needs --task, the task of the ask",
                    ));
                }
                (_, Some(_)) => {
                    return Err(usage(format!("{name} is of one task: it takes no --task")));
                }
                (_, None) => seat::task(&seat),
            };
            let wait = json!({"seat":seat,"task":task,"ask":ask});
            (format!("the wait of {name} for {ask}"), "wait", wait)
        }
        _ => return Err(usage("end needs a turn, or a seat and its ask")),
    };
    let reason = given.get("--reason").filter(|r| !r.trim().is_empty());
    let reason = reason.ok_or_else(|| usage("an end needs --reason"))?;
    let id = given.get("--id").map(|id| (*id).to_owned());
    if let Some(id) = id.as_ref().filter(|id| !is_id(id)) {
        return Err(usage(format!("--id {id:?} is not a request id")));
    }
    let mut body = json!({"decision":{"action":"end"},"reason":reason});
    body[named] = value;
    if !contracts.check_value("req.bridge.run.v1", &body).is_empty() {
        return Err(usage(format!("req.bridge.run takes no such end: {body}")));
    }
    Ok(End { body, id, what })
}

impl End {
    /// Send it as `hub`'s identity, which has to be the operator's, and wait for the
    /// answer as long as for that of an override.
    pub async fn send(&self, hub: &dyn Hub, tuning: &tuning::InForce) -> Result<Done> {
        let mut draft = Draft::new("req.bridge.run", self.body.clone());
        if let Some(id) = &self.id {
            draft = draft.id(id);
        }
        let (id, reply) = super::command::answer(hub, draft, tuning).await?;
        let what = &self.what;
        let value = reply.body(&id);
        if reply.state == State::Refused {
            let reason = reply.with_reason().reason.unwrap_or_default();
            let why = format!("the end of {what} is refused: {reason} ({id})");
            return Err(WithValue::new(anyhow::Error::msg(why), value).into());
        }
        if value["value"]["running"] == false {
            let why = format!("{what} runs on no host, so nothing is ended ({id})");
            return Err(WithValue::new(anyhow::Error::msg(why), value).into());
        }
        let done = match reply.state {
            State::Accepted => "is told to end",
            _ => "is ended",
        };
        Ok(Done::new(value, format!("{what} {done} ({id})\n")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contracts() -> Contracts {
        Contracts::open(&["../../contracts".into()]).unwrap()
    }

    #[test]
    fn an_end_names_one_turn_or_one_wait_as_its_contract_has_it() {
        let mut contracts = contracts();
        let demo = json!({"repo":"demo","issue":12});
        for (args, key, value) in [
            ("turn t-1", "turn", json!("t-1")),
            (
                "wait worker.impl.demo.12 a-1",
                "wait",
                json!({"seat":{"kind":"worker","role":"impl","repo":"demo","issue":12},
                    "task":demo,"ask":"a-1"}),
            ),
            (
                "wait topic.desk.demo.12 a-1",
                "wait",
                json!({"seat":{"kind":"topic","name":"desk","repo":"demo","issue":12},
                    "task":demo,"ask":"a-1"}),
            ),
            (
                "wait desk a-1 --task demo#12",
                "wait",
                json!({"seat":{"kind":"control","name":"desk"},"task":demo,"ask":"a-1"}),
            ),
        ] {
            let mut args: Vec<_> = args.split(' ').collect();
            args.extend(["--reason", "it hangs", "--id", "r1"]);
            let end = parse(&args, &mut contracts).unwrap();
            let mut body = json!({"decision":{"action":"end"},"reason":"it hangs"});
            body[key] = value;
            assert_eq!(end.body, body);
            assert_eq!(end.id.as_deref(), Some("r1"));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_operator_is_told_what_became_of_the_turn() {
        let p = kit::testing::player::Player::new(&["../../contracts".into()]).unwrap();
        let (hub, bridge) = (p.connect("operator"), p.connect(&p.identity("bridge")));
        let mut asked = bridge.requests("bridge").await.unwrap();
        let tuning = tuning::InForce::default();
        for (id, reply, says) in [
            ("r1", Reply::accepted(), "turn t-1 is told to end (r1)"),
            (
                "r2",
                Reply::value(json!({"running":false})),
                "turn t-1 runs on no host",
            ),
            ("r3", Reply::refused("no seat"), "is refused: no seat (r3)"),
        ] {
            let args = ["turn", "t-1", "--reason", "it hangs", "--id", id];
            let end = parse(&args, &mut contracts()).unwrap();
            let answer = async {
                let given = asked.next().await.unwrap().unwrap();
                let msg = given.message.as_ref().unwrap();
                assert_eq!(msg.body, end.body);
                bridge.answer(msg, reply.body(id)).await.unwrap();
                given.ack().await.unwrap();
            };
            let (sent, ()) = tokio::join!(end.send(&*hub, &tuning), answer);
            let said = match sent {
                Ok(done) => done.text,
                Err(error) => error.to_string(),
            };
            assert!(said.contains(says), "{said}");
        }
    }

    #[test]
    fn what_names_no_one_turn_or_wait_is_a_usage_error() {
        let mut contracts = contracts();
        for args in [
            "turn t-1",
            "turn --reason r",
            "turn t-1 --task demo#12 --reason r",
            "wait desk a-1 --reason r",
            "wait desk a-1 --task demo --reason r",
            "wait worker.impl.demo.12 a-1 --task demo#13 --reason r",
            "wait worker.impl.demo a-1 --reason r",
            "wait worker.impl.demo.12 a.1 --reason r",
            "turn t-1 --reason r --reason r",
            "turn t-1 --at 4 --reason r",
            "turn t-1 --reason r --id a.b",
            "seat desk --reason r",
        ] {
            let args: Vec<_> = args.split(' ').collect();
            let error = parse(&args, &mut contracts).unwrap_err();
            assert!(error.is::<Usage>(), "{args:?}: {error:#}");
        }
    }
}
