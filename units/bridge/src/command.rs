//! `hgl-ai bridge override WAY ITEM --reason "..." [--thread ID] [--id ID]`
//! (design/v3/3-contracts.md, "One command shape"): the operator's side of
//! `req.bridge.override`. The words are read whole before the hub is reached.
use super::*;
use kit::{
    Answer, Override, State,
    command::{Done, Usage, WithValue},
    hub::is_id,
    way::{SKIP, UNSKIP},
};
use ways::{DELIVER, DROP, MOVE, READY, TREE_REMOVE, TREE_SET_BRANCH, TURNS};

const TEXT: &str = "usage: hgl-ai bridge override WAY ITEM --reason REASON [--thread ID] [--id ID]
  deliver NOTE --at REVISION|none     start this note's turn though its seat is held or limited
  drop NOTE --at REVISION|none        give the note up: it starts no turn
  move NOTE SEAT --at REVISION|none   give the note to a control seat, or to a worker of its task
                                      (worker.ROLE.REPO.ISSUE)
  ready REPO#ISSUE HEAD [--pr N]      publish Ready for HEAD though no test said pass
                                      (--pr where the task has a pull request)
  tree remove TREE                    remove the task's place on its host, its work saved first
  tree set-branch TREE BRANCH         register the branch of a task's tree
  turns REPO#ISSUE                    publish the ends of the task's writing turns again
  skip|unskip MESSAGE                 set a stuck message aside, or give it again";

fn usage(why: impl std::fmt::Display) -> anyhow::Error {
    Usage(format!("{why}\n{TEXT}")).into()
}

/// The unit's ways: `hgl-ai bridge override` alone.
pub(super) fn list() -> Done {
    let ways = [&ways::WAYS[..], &[SKIP, UNSKIP]].concat();
    Done::new(json!(ways), format!("{TEXT}\n"))
}

/// One override as the operator typed it, checked and not sent.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Order {
    body: Value,
    id: Option<String>,
    /// The host whose bridge alone can do it.
    host: Option<String>,
}

pub(super) fn task(text: &str) -> Result<Value> {
    let parts = text.rsplit_once('#');
    let issue = parts.and_then(|(_, n)| n.parse::<u64>().ok());
    match (parts, issue) {
        (Some((repo, _)), Some(issue)) => Ok(json!({"repo":repo,"issue":issue})),
        _ => Err(usage(format!("{text:?} is not REPO#ISSUE"))),
    }
}

/// Read the words after `override`.
pub(super) fn parse(args: &[&str], contracts: &mut Contracts) -> Result<Order> {
    let (words, mut rest) = args.split_at(args.iter().take_while(|a| !a.starts_with("--")).count());
    let (mut value, mut host) = (None, None);
    let on = |tree: &str| tree.split(['=', '.']).next().map(str::to_owned);
    let (way, mut item) = match words {
        [way @ (DELIVER | DROP), note] => (*way, json!({"id":note})),
        [MOVE, note, seat] => {
            let seat = seat::parts(seat).map_err(|why| usage(format!("{seat:?}: {why}")))?;
            value = Some(json!(seat));
            (MOVE, json!({"id":note}))
        }
        [READY, of, head] => {
            let mut item = task(of)?;
            item["head"] = json!(head);
            (READY, item)
        }
        ["tree", "remove", tree] | [TREE_REMOVE, tree] => {
            host = on(tree);
            (TREE_REMOVE, json!({"id":tree,"host":host}))
        }
        ["tree", "set-branch", tree, branch] | [TREE_SET_BRANCH, tree, branch] => {
            host = on(tree);
            value = Some(json!(branch));
            (TREE_SET_BRANCH, json!({"id":tree,"host":host}))
        }
        [TURNS, of] => (TURNS, task(of)?),
        [way @ (SKIP | UNSKIP), message] => (*way, json!({"id":message})),
        _ => return Err(usage("override needs a way and its item")),
    };
    let mut given: BTreeMap<&str, &str> = BTreeMap::new();
    while let [flag, tail @ ..] = rest {
        let known = match *flag {
            "--reason" | "--thread" | "--id" => true,
            "--at" => matches!(way, DELIVER | DROP | MOVE),
            "--pr" => way == READY,
            _ => false,
        };
        if !known {
            return Err(usage(format!("{way} takes no {flag:?}")));
        }
        let [value, tail @ ..] = tail else {
            return Err(usage(format!("{flag} needs a value")));
        };
        if given.insert(flag, value).is_some() {
            return Err(usage(format!("{flag} is given twice")));
        }
        rest = tail;
    }
    match given.get("--at") {
        Some(&"none") => item["at"] = json!("none"),
        Some(at) => {
            let at: u64 = at
                .parse()
                .map_err(|_| usage(format!("--at {at:?} is not a revision or none")))?;
            item["at"] = json!(at);
        }
        None if matches!(way, DELIVER | DROP | MOVE) => {
            return Err(usage(format!(
                "{way} needs --at, the revision of the note's document as you read it"
            )));
        }
        None => {}
    }
    if let Some(pr) = given.get("--pr") {
        let pr: u64 = pr
            .parse()
            .map_err(|_| usage(format!("--pr {pr:?} is no number")))?;
        item["pr"] = json!(pr);
    }
    let reason = given.get("--reason").filter(|r| !r.trim().is_empty());
    let reason = reason.ok_or_else(|| usage("an override needs --reason"))?;
    let id = given.get("--id").map(|id| (*id).to_owned());
    if let Some(id) = id.as_ref().filter(|id| !is_id(id)) {
        return Err(usage(format!("--id {id:?} is not a request id")));
    }
    let mut body = json!({"way":way,"item":item,"reason":reason});
    if let Some(thread) = given.get("--thread") {
        body["thread"] = json!(thread);
    }
    if let Some(value) = value {
        body["value"] = value;
    }
    let read = serde_json::from_value::<Override>(body.clone()).map_err(usage)?;
    read.check().map_err(usage)?;
    let own = !matches!(way, SKIP | UNSKIP);
    if own
        && !contracts
            .check_value("override.bridge.v1", &body)
            .is_empty()
    {
        return Err(usage(format!("{way} takes no such item: {}", body["item"])));
    }
    Ok(Order { body, id, host })
}

/// Ask a bridge as `hub`'s identity, and wait for the answer as long as `[bridge.tuning]
/// override_wait_s` says. The id that it was asked under, and the answer.
pub(super) async fn answer(
    hub: &dyn Hub,
    draft: Draft,
    (tuning, wrong): &tuning::InForce,
) -> Result<(String, Reply)> {
    let until = hub.clock().now() + tuning.override_wait();
    match hub.request(draft, until).await? {
        Answer::Reply(m) => Reply::of(&m.body).context("invalid reply"),
        // The bridge may still do it: a deliver waits for the note's turn.
        Answer::NoAnswer { id } => {
            let wrong = wrong.as_ref().map(|why| format!(", the default: {why}"));
            let why = format!(
                "no answer to {id} in {} s ([bridge.tuning] override_wait_s{}), so its \
                 outcome is not known: ask again with --id {id}",
                tuning.override_wait_s,
                wrong.unwrap_or_default()
            );
            Err(WithValue::new(anyhow::Error::msg(why), json!({"id":id})).into())
        }
    }
}

impl Order {
    /// Send it as `hub`'s identity, which has to be the operator's.
    pub async fn send(&self, hub: &dyn Hub, tuning: &tuning::InForce) -> Result<Done> {
        let mut draft = Draft::new("req.bridge.override", self.body.clone());
        if let Some(id) = &self.id {
            draft = draft.id(id);
        }
        if let Some(host) = &self.host {
            draft = draft.host(host);
        }
        let (id, reply) = answer(hub, draft, tuning).await?;
        let (way, item) = (self.body["way"].as_str().unwrap(), &self.body["item"]);
        let item = match item["id"].as_str() {
            Some(id) => id.to_owned(),
            None => format!("{}#{}", item["repo"].as_str().unwrap_or(""), item["issue"]),
        };
        let value = reply.body(&id);
        if reply.state == State::Refused {
            let reason = reply.with_reason().reason.unwrap_or_default();
            let why = format!("{way} {item} refused: {reason} ({id})");
            return Err(WithValue::new(anyhow::Error::msg(why), value).into());
        }
        Ok(Done::new(value, format!("{way} {item} done ({id})\n")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contracts() -> Contracts {
        Contracts::open(&["../../contracts".into()]).unwrap()
    }

    #[test]
    fn each_way_is_read_as_its_contract_names_it() {
        let mut contracts = contracts();
        let head = "fa523356b2ef823f75069e9e779c685c9378be58";
        let worker = json!({"kind":"worker","role":"impl","repo":"demo","issue":12});
        for (args, body, host) in [
            (
                "deliver n1 --at none",
                json!({"way":DELIVER,"item":{"id":"n1","at":"none"}}),
                None,
            ),
            (
                "drop n1 --at 4",
                json!({"way":DROP,"item":{"id":"n1","at":4}}),
                None,
            ),
            (
                "move n1 worker.impl.demo.12 --at 4",
                json!({"way":MOVE,"item":{"id":"n1","at":4},"value":worker}),
                None,
            ),
            (
                "move n1 desk --at 4",
                json!({"way":MOVE,"item":{"id":"n1","at":4},"value":{"kind":"control","name":"desk"}}),
                None,
            ),
            (
                &format!("ready demo#24 {head} --pr 44"),
                json!({"way":READY,"item":{"repo":"demo","issue":24,"pr":44,"head":head}}),
                None,
            ),
            (
                "tree remove host-a=demo=12",
                json!({"way":TREE_REMOVE,"item":{"id":"host-a=demo=12","host":"host-a"}}),
                Some("host-a"),
            ),
            (
                "tree set-branch host-a=demo=12=test fix",
                json!({"way":TREE_SET_BRANCH,"item":{"id":"host-a=demo=12=test","host":"host-a"},
                    "value":"fix"}),
                Some("host-a"),
            ),
            (
                "turns demo#12",
                json!({"way":TURNS,"item":{"repo":"demo","issue":12}}),
                None,
            ),
            ("skip m1", json!({"way":SKIP,"item":{"id":"m1"}}), None),
        ] {
            let mut args: Vec<_> = args.split(' ').collect();
            args.extend(["--reason", "it is stuck", "--id", "r1"]);
            let order = parse(&args, &mut contracts).unwrap();
            let mut body = body;
            body["reason"] = json!("it is stuck");
            assert_eq!(order.body, body);
            assert_eq!(order.host.as_deref(), host, "{args:?}");
            assert_eq!(order.id.as_deref(), Some("r1"));
        }
    }

    /// No bridge answers. The command says for how long it waited, and what sets that.
    #[tokio::test(start_paused = true)]
    async fn an_answer_that_does_not_come_is_waited_for_as_the_setting_says() {
        let p = kit::testing::player::Player::new(&["../../contracts".into()]).unwrap();
        let args: Vec<_> = "drop n1 --at none --reason r --id r1".split(' ').collect();
        let order = parse(&args, &mut contracts()).unwrap();
        let tuning = Tuning {
            override_wait_s: 20,
            ..Default::default()
        };
        let (hub, wrong) = (p.connect("operator"), Some("it is bad".to_owned()));
        let in_force = (tuning, wrong);
        let mut sent = std::pin::pin!(order.send(&*hub, &in_force));
        p.clock.advance(chrono::Duration::zero());
        assert!(futures::poll!(sent.as_mut()).is_pending());
        p.clock.advance(chrono::Duration::seconds(20));
        let error = sent.await.unwrap_err().to_string();
        for part in [
            "in 20 s",
            "override_wait_s, the default: it is bad",
            "--id r1",
        ] {
            assert!(error.contains(part), "{error}");
        }
    }

    #[test]
    fn what_no_way_takes_is_a_usage_error() {
        let mut contracts = contracts();
        for args in [
            "deliver n1 --reason r",
            "deliver n1 --at 0 --reason r",
            "deliver n1 --at none",
            "drop n1 --at none --reason r --reason r",
            "drop n1 --at none --pr 4 --reason r",
            "move n1 --at none --reason r",
            "move n1 topic.desk.demo.12 --at none --reason r",
            "ready demo#24 fa52 --reason r",
            "tree remove host-a=demo=12=test --reason r",
            "tree prune --reason r",
            "turns demo --reason r",
            "turns demo#12 --reason",
            "turns demo#12 --reason r --id a.b",
            "resend n1 --reason r",
        ] {
            let args: Vec<_> = args.split(' ').collect();
            let error = parse(&args, &mut contracts).unwrap_err();
            assert!(error.is::<Usage>(), "{args:?}: {error:#}");
        }
    }
}
