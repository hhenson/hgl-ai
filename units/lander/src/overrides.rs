//! Operator client. Only the service can authorize or apply the request.
use crate::{git::full_head, redact::redact, schema, standing::LINE};
use anyhow::{Context, Result, bail, ensure};
use hgl_ai_kit::{
    Answer, Draft, Hub, Reply, State,
    command::{Done, WithValue},
    hub,
    way::{Item, Override, SKIP, UNSKIP},
};
use serde_json::{Value, json};

/// Sets the last attempt aside, where it holds up every other (#4297). It has a way of
/// its own since v2 of the contract (#4321).
pub const SET_ASIDE: &str = "set-aside";
/// Sets aside one merge event that cannot be recorded (hgl-ai#4375). It came with v2 of
/// the contract.
pub const SKIP_MERGE: &str = "skip-merge";
/// Gets past a saved queue that cannot be read (hgl-ai#4581). It came with v3 of the
/// contract.
pub const QUEUE_RENEW: &str = "queue-renew";
pub const WAYS: [&str; 7] = [
    "merge",
    "drop",
    SET_ASIDE,
    SKIP_MERGE,
    QUEUE_RENEW,
    SKIP,
    UNSKIP,
];

/// The command of a `queue-renew`, as the health check shows it.
pub(crate) fn renewal(repo: &str, at: u64, receiver: &str) -> String {
    format!(
        "hgl-ai land override {QUEUE_RENEW} {repo} --at {at} --receiver {receiver} --reason TEXT"
    )
}

/// What the operator says became of an attempt that is not over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Landed,
    Missed,
}

impl Outcome {
    pub(crate) fn word(self) -> &'static str {
        match self {
            Self::Landed => "landed",
            Self::Missed => "missed",
        }
    }
}

/// What `set-aside` names beside the attempt's ask: the attempt, the identity that it
/// was made for and the one that the forge has now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Aside {
    pub attempt: String,
    pub was: String,
    pub receiver: String,
    pub outcome: Option<Outcome>,
}

const NOT_A_DROP: &str =
    "a drop names no attempt, was, receiver or outcome: the way set-aside does";
const ASIDE: [&str; 4] = ["attempt", "was", "receiver", "outcome"];

impl Aside {
    /// `None` for another way. A `drop` that has any of these is refused: v1's lander set
    /// an attempt aside by them, and v2 of the contract refuses only `attempt`.
    pub(crate) fn of(way: &str, item: &Item) -> Result<Option<Self>> {
        let named = ASIDE.map(|k| item.extra.get(k));
        if way != SET_ASIDE {
            ensure!(
                way != "drop" || named.iter().all(Option::is_none),
                NOT_A_DROP
            );
            return Ok(None);
        }
        let outcome = match named[3].map(Value::as_str) {
            None => None,
            Some(Some("landed")) => Some(Outcome::Landed),
            Some(Some("missed")) => Some(Outcome::Missed),
            Some(_) => bail!("the outcome is landed or missed"),
        };
        let id = |v: Option<&Value>| {
            let id = v.and_then(Value::as_str).filter(|id| hub::is_id(id));
            let id = id.context("name the attempt, was and the receiver, each by its ID")?;
            Ok::<_, anyhow::Error>(id.to_owned())
        };
        Ok(Some(Self {
            attempt: id(named[0])?,
            was: id(named[1])?,
            receiver: id(named[2])?,
            outcome,
        }))
    }
}

fn number(s: &str) -> Result<u64> {
    s.parse::<u64>()
        .ok()
        .filter(|n| *n > 0)
        .context("expected a positive number")
}

/// The queue entry's ID and the override's own ID are distinct. Never
/// substitute a newly read queue row for the one the operator named.
pub fn draft(args: &[String], request: Option<&Value>) -> Result<Draft> {
    let (mut body, flags) = if let Some(body) = request {
        ensure!(
            args.is_empty() || matches!(args, [k,_] if k=="--id"),
            "override --request FILE [--id ID]"
        );
        (body.clone(), args)
    } else {
        match args {
            [way, target, head, flags @ ..]
                if matches!(way.as_str(), "merge" | "drop" | SET_ASIDE) =>
            {
                let (repo, pr) = target.rsplit_once('#').context("expected REPO#PR HEAD")?;
                (
                    json!({"way":way,"item":{"repo":repo,"pr":number(pr)?,"head":head}}),
                    flags,
                )
            }
            [way, target, event, flags @ ..] if way == SKIP_MERGE => {
                let (repo, pr) = target.rsplit_once('#').context("expected REPO#PR EVENT")?;
                (
                    json!({"way":way,"item":{"repo":repo,"pr":number(pr)?,"id":event}}),
                    flags,
                )
            }
            [way, repo, flags @ ..] if way == QUEUE_RENEW => {
                (json!({"way":way,"item":{"repo":repo}}), flags)
            }
            [way, id, flags @ ..] if way == SKIP || way == UNSKIP => {
                (json!({"way":way,"item":{"id":id}}), flags)
            }
            _ => bail!(
                "expected override merge|drop|set-aside REPO#PR HEAD, skip-merge REPO#PR EVENT, \
                 queue-renew REPO or skip|unskip ID"
            ),
        }
    };
    let mut id = None;
    let aside = body["way"] == SET_ASIDE;
    let entry = aside || body["way"] == "drop";
    let renew = body["way"] == QUEUE_RENEW;
    let (pairs, rest) = flags.as_chunks::<2>();
    ensure!(rest.is_empty(), "missing override option value");
    for [flag, value] in pairs {
        match flag.as_str() {
            "--id" if id.is_none() && hub::is_id(value) => id = Some(value.clone()),
            "--reason" if body.get("reason").is_none() => body["reason"] = json!(value),
            "--thread" if body.get("thread").is_none() => body["thread"] = json!(value),
            "--at" if (entry || renew) && body["item"].get("at").is_none() => {
                body["item"]["at"] = json!(number(value)?)
            }
            "--ask-id" if entry && body["item"].get("id").is_none() => {
                body["item"]["id"] = json!(value)
            }
            "--attempt" | "--was" | "--receiver" | "--outcome"
                if aside && body["item"].get(&flag[2..]).is_none() =>
            {
                body["item"][&flag[2..]] = json!(value)
            }
            "--receiver" if renew && body["item"].get("receiver").is_none() => {
                body["item"]["receiver"] = json!(value)
            }
            // The command of the lander before #4321, as an older status shows it.
            "--attempt" | "--was" | "--receiver" | "--outcome" if body["way"] == "drop" => {
                bail!(NOT_A_DROP)
            }
            _ => bail!("invalid or repeated override option"),
        }
    }
    ensure!(
        body.is_object() && body["item"].is_object(),
        "expected an override object and item"
    );
    let ov: Override = serde_json::from_value(body.clone())
        .map_err(|_| anyhow::anyhow!("expected an override with a reason"))?;
    // Item::check can include Debug-escaped request values in its error.
    ensure!(ov.check().is_ok(), "invalid override request");
    ensure!(!ov.reason.trim().is_empty(), "override requires a reason");
    match ov.way.as_str() {
        "merge" | "drop" => {
            ensure!(
                schema::accepts("override.lander.v1", &body)
                    && ov.item.head.as_deref().is_some_and(full_head),
                "expected REPO#PR HEAD and, for drop, --at REVISION --ask-id LAND_ID"
            );
            Aside::of(&ov.way, &ov.item)?;
        }
        SET_ASIDE => {
            Aside::of(&ov.way, &ov.item)?;
            ensure!(
                schema::accepts("override.lander.v2", &body),
                "expected REPO#PR HEAD --at REVISION --ask-id LAND_ID --attempt NONCE \
                 --was OLD_ID --receiver NEW_ID"
            );
        }
        SKIP_MERGE => ensure!(
            schema::accepts("override.lander.v2", &body),
            "expected REPO#PR EVENT, the ID of the merge event"
        ),
        QUEUE_RENEW => ensure!(
            schema::accepts("override.lander.v3", &body),
            "expected REPO --at REVISION --receiver ID, as the health check landing has them"
        ),
        SKIP | UNSKIP => ensure!(
            ov.item.id.as_deref().is_some_and(hub::is_id),
            "expected a message ID"
        ),
        _ => bail!("unknown lander override"),
    }
    let v = match ov.way.as_str() {
        SET_ASIDE | SKIP_MERGE => 2,
        QUEUE_RENEW => 3,
        _ => 1,
    };
    let draft = Draft::new("req.lander.override", body).v(v);
    Ok(draft.id(id.unwrap_or_else(hub::new_id)))
}

/// What a refusal can hold to be shown.
pub(crate) fn is_plain(c: char) -> bool {
    c.is_ascii_alphanumeric() || " .,:;()#_-".contains(c)
}

/// A peer's reason is untrusted. Show it only as short plain words that
/// redaction leaves unchanged. Never try to mask part of an escaped value.
pub(crate) fn refusal_reason(reason: Option<&str>) -> String {
    let plain = |s: &str| !s.trim().is_empty() && s.len() <= LINE && s.chars().all(is_plain);
    match reason {
        None => "refused".into(),
        Some(s) if plain(s) && redact(s) == s => s.into(),
        Some(_) => "reason withheld".into(),
    }
}

/// `wait`: how long the lander has to answer.
pub async fn send(h: &dyn Hub, draft: Draft, wait: chrono::Duration) -> Result<Done> {
    let id = draft.id.clone().context("missing override ID")?;
    let until = h.clock().now() + wait;
    let unknown =
        || format!("outcome unknown for override {id}, retry the same request with --id {id}");
    let unanswered = || WithValue::new(anyhow::anyhow!(unknown()), json!({"id":id}));
    let answer = h
        .request(draft, until)
        .await
        .with_context(unknown)
        .map_err(|e| WithValue::new(e, json!({"id":id})))?;
    let Answer::Reply(m) = answer else {
        return Err(unanswered().into());
    };
    let (_, reply) = Reply::of(&m.body)
        .filter(|(answered, _)| {
            answered == &id
                && m.env.sender == "lander"
                && m.env.kind == "reply.lander.override"
                && m.env.v == 1
        })
        .ok_or_else(unanswered)?;
    match reply.state {
        State::Done => Ok(Done::new(reply.body(&id), format!("override {id} done"))),
        State::Refused => {
            let why = refusal_reason(reply.reason.as_deref());
            let mut refusal = Reply::refused(&why);
            refusal.repeated = reply.repeated;
            Err(WithValue::new(
                anyhow::anyhow!("override {id} refused: {why}"),
                refusal.body(&id),
            )
            .into())
        }
        State::Accepted => Err(unanswered().into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use hgl_ai_kit::hub::memory::MemoryHub;

    fn args(input: &str) -> Vec<String> {
        input.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn operator_forms_reproduce_the_lander_contract() -> Result<()> {
        for (raw, target) in [
            (
                include_str!("../../../contracts/lander/override.lander.v1.examples/ok/merge.json"),
                "merge hgl-ai#2411",
            ),
            (
                include_str!("../../../contracts/lander/override.lander.v1.examples/ok/drop.json"),
                "drop hgl-ai#2376",
            ),
            (
                include_str!(
                    "../../../contracts/lander/override.lander.v1.examples/ok/drop-after-retry.json"
                ),
                "drop hgl-ai#2376",
            ),
        ] {
            let m: Value = serde_json::from_str(raw)?;
            let id = m["env"]["id"].as_str().unwrap();
            let body = &m["body"];
            let mut words = args(target);
            words.push(body["item"]["head"].as_str().unwrap().into());
            if let Some(ask) = body["item"]["id"].as_str() {
                words.extend(args(&format!("--at 1 --ask-id {ask}")));
            }
            let retry = args(&format!("--id {id}"));
            words.extend(retry.clone());
            words.extend(["--reason".into(), body["reason"].as_str().unwrap().into()]);
            if let Some(t) = body["thread"].as_str() {
                words.extend(args(&format!("--thread {t}")));
            }
            for req in [draft(&words, None)?, draft(&retry, Some(body))?] {
                assert_eq!(req.id.as_deref(), Some(id));
                assert_eq!(req.kind, m["env"]["kind"]);
                assert_eq!(req.v, 1);
                assert_eq!(&req.body, body);
            }
        }
        Ok(())
    }

    #[test]
    fn drop_cannot_infer_a_queue_identity_or_accept_an_ambiguous_retry() {
        let base = format!("drop demo#34 {} --reason gone", "a".repeat(40));
        for tail in [
            "--at 1",
            "--ask-id old",
            "--ask-id old --at 0",
            "--at 1 --ask-id old --at 2",
            "--at 1 --ask-id old --reason other",
            "--at 1 --ask-id old --id a --id b",
        ] {
            assert!(
                draft(&args(&format!("{base} {tail}")), None).is_err(),
                "{tail}"
            );
        }
        let words = args(&format!("{base} --at 1 --ask-id old"));
        let request = draft(&words, None).unwrap();
        assert_ne!(request.id.as_deref(), Some("old"));
        assert!(draft(&words, Some(&request.body)).is_err());
        assert!(draft(&args("merge demo#34 short --reason why"), None).is_err());
        assert!(
            draft(
                &args(&format!("merge demo#34 {} --reason why", "0".repeat(40))),
                None
            )
            .is_err()
        );
        for way in [SKIP, UNSKIP] {
            let req = draft(&args(&format!("{way} event-1 --reason why")), None).unwrap();
            assert_eq!(
                req.body,
                json!({"way":way,"item":{"id":"event-1"},"reason":"why"})
            );
        }
    }

    #[test]
    fn a_skipped_merge_is_named_by_its_event() -> Result<()> {
        let m: Value = serde_json::from_str(include_str!(
            "../../../contracts/lander/override.lander.v2.examples/ok/skip-merge.json"
        ))?;
        let (id, body) = (m["env"]["id"].as_str().unwrap(), &m["body"]);
        let event = body["item"]["id"].as_str().unwrap();
        let retry = args(&format!("--id {id}"));
        let mut words = args(&format!("skip-merge hgl-ai#2412 {event} --id {id}"));
        for name in ["reason", "thread"] {
            words.extend([format!("--{name}"), body[name].as_str().unwrap().into()]);
        }
        for req in [draft(&words, None)?, draft(&retry, Some(body))?] {
            assert_eq!(req.id.as_deref(), Some(id));
            assert_eq!((req.kind.as_str(), req.v), ("req.lander.override", 2));
            assert_eq!(&req.body, body);
        }
        for bad in [
            "skip-merge demo#34 --reason why",
            "skip-merge demo event-1 --reason why",
            "skip-merge demo#0 event-1 --reason why",
            "skip-merge demo#34 event/1 --reason why",
            "skip-merge demo#34 event-1",
            "skip-merge demo#34 event-1 --reason why --at 1",
        ] {
            assert!(draft(&args(bad), None).is_err(), "{bad}");
        }
        Ok(())
    }

    #[test]
    fn a_renewed_queue_is_named_by_its_revision_and_the_receiver() -> Result<()> {
        let m: Value = serde_json::from_str(include_str!(
            "../../../contracts/lander/override.lander.v3.examples/ok/queue-renew.json"
        ))?;
        let (id, body) = (m["env"]["id"].as_str().unwrap(), &m["body"]);
        let item = &body["item"];
        let (at, receiver) = (item["at"].as_u64().unwrap(), item["receiver"].as_str());
        // The command that the health check shows, with the operator's reason.
        let command = renewal(item["repo"].as_str().unwrap(), at, receiver.unwrap());
        let command = command.strip_prefix("hgl-ai land override ").unwrap();
        let mut words = args(command.strip_suffix(" --reason TEXT").unwrap());
        for name in ["reason", "thread"] {
            words.extend([format!("--{name}"), body[name].as_str().unwrap().into()]);
        }
        let retry = args(&format!("--id {id}"));
        words.extend(retry.clone());
        for req in [draft(&words, None)?, draft(&retry, Some(body))?] {
            assert_eq!(req.id.as_deref(), Some(id));
            assert_eq!((req.kind.as_str(), req.v), ("req.lander.override", 3));
            assert_eq!(&req.body, body);
        }
        for bad in [
            "queue-renew demo --reason why",
            "queue-renew demo --at 7 --reason why",
            "queue-renew demo --receiver r-1 --reason why",
            "queue-renew demo --at 0 --receiver r-1 --reason why",
            "queue-renew demo --at 7 --receiver r/1 --reason why",
            "queue-renew demo --at 7 --receiver r-1",
            "queue-renew demo#34 --at 7 --receiver r-1 --reason why",
            "queue-renew demo --at 7 --receiver r-1 --ask-id a --reason why",
        ] {
            assert!(draft(&args(bad), None).is_err(), "{bad}");
        }
        Ok(())
    }

    #[test]
    fn a_set_aside_names_an_attempt_whole_and_a_drop_none() -> Result<()> {
        let named = format!(
            "demo#34 {} --at 2 --ask-id old --reason renewed",
            "a".repeat(40)
        );
        let by = |way: &str, tail: &str| draft(&args(&format!("{way} {named} {tail}")), None);
        let of = |tail: &str| by(SET_ASIDE, tail);
        let ids = "--attempt n-1 --was r-1 --receiver r-2";
        for (tail, outcome) in [
            ("", None),
            (" --outcome landed", Some(Outcome::Landed)),
            (" --outcome missed", Some(Outcome::Missed)),
        ] {
            let request = of(&format!("{ids}{tail}"))?;
            assert_eq!(request.v, 2);
            let body = request.body;
            assert_eq!(body["way"], SET_ASIDE);
            let ov: Override = serde_json::from_value(body.clone())?;
            let named = Aside {
                attempt: "n-1".into(),
                was: "r-1".into(),
                receiver: "r-2".into(),
                outcome,
            };
            assert_eq!(Aside::of(&ov.way, &ov.item)?, Some(named));
            assert_eq!(draft(&[], Some(&body))?.body, body);
        }
        let plain = by("drop", "")?;
        assert_eq!(plain.v, 1);
        let ov: Override = serde_json::from_value(plain.body.clone())?;
        assert_eq!(Aside::of(&ov.way, &ov.item)?, None);
        for (name, word) in [
            ("attempt", "n-1"),
            ("was", "r-1"),
            ("receiver", "r-2"),
            ("outcome", "missed"),
        ] {
            let mut body = plain.body.clone();
            body["item"][name] = json!(word);
            for refused in [
                by("drop", &format!("--{name} {word}")),
                draft(&[], Some(&body)),
            ] {
                assert_eq!(refused.err().unwrap().to_string(), NOT_A_DROP, "{name}");
            }
        }
        for tail in [
            "",
            "--attempt n-1",
            "--outcome missed",
            "--attempt n-1 --receiver r-2",
            "--attempt n/1 --was r-1 --receiver r-2",
            "--attempt n-1 --was r-1 --receiver r-2 --receiver r-3",
            "--attempt n-1 --was r-1 --receiver r-2 --outcome lost",
        ] {
            assert!(of(tail).is_err(), "{tail}");
        }
        Ok(())
    }

    #[test]
    fn the_command_of_a_set_aside_reproduces_the_contract() -> Result<()> {
        for raw in [
            include_str!("../../../contracts/lander/override.lander.v2.examples/ok/set-aside.json"),
            include_str!(
                "../../../contracts/lander/override.lander.v2.examples/ok/set-aside-landed.json"
            ),
            include_str!(
                "../../../contracts/lander/override.lander.v2.examples/ok/set-aside-missed-same-receiver.json"
            ),
        ] {
            let m: Value = serde_json::from_str(raw)?;
            let (id, body) = (m["env"]["id"].as_str().unwrap(), &m["body"]);
            let item = &body["item"];
            let text = |name: &str| item[name].as_str().unwrap();
            let mut words = args(&format!(
                "set-aside {}#{} {} --at {} --ask-id {} --id {id}",
                text("repo"),
                item["pr"],
                text("head"),
                item["at"],
                text("id")
            ));
            let named = ASIDE.map(|name| (name, &item[name]));
            let said = ["reason", "thread"].map(|name| (name, &body[name]));
            for (name, word) in named.into_iter().chain(said) {
                if let Some(word) = word.as_str() {
                    words.extend([format!("--{name}"), word.into()]);
                }
            }
            let req = draft(&words, None)?;
            assert_eq!(req.id.as_deref(), Some(id));
            assert_eq!((req.kind.as_str(), req.v), ("req.lander.override", 2));
            assert_eq!(&req.body, body);
        }
        Ok(())
    }

    #[test]
    fn refusals_show_only_plain_reasons() {
        assert_eq!(refusal_reason(None), "refused");
        assert_eq!(refusal_reason(Some("already handled")), "already handled");
        for reason in [
            r#"token=\"example\""#,
            r#"token=\\\"example\\\""#,
            "token=example",
            "seed: example",
            "see /home/someone/key",
            "line\nbreak",
            " ",
            "a".repeat(LINE + 1).as_str(),
        ] {
            assert_eq!(refusal_reason(Some(reason)), "reason withheld", "{reason}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_missing_answer_returns_the_same_id_for_retry() -> Result<()> {
        let (hub, clock) = MemoryHub::scripted();
        hub.rights(&toml::from_str(include_str!(
            "../../../contracts/common/hub.toml"
        ))?);
        let op = hub.connect("operator");
        let h = hub.connect("lander");
        let mut deliveries = h.requests("lander").await?;
        let first = draft(&args("skip event-1 --reason why"), None)?;
        let id = first.id.clone().unwrap();
        let wait = chrono::Duration::minutes(5);
        let pending = send(&op, first, wait);
        tokio::pin!(pending);
        let d = tokio::select! {
            result = &mut pending => panic!("ended before delivery {:?}", result.err()),
            next = deliveries.next() => next.unwrap()?,
        };
        assert_eq!(d.message.as_ref().unwrap().env.id, id);
        clock.advance(wait);
        d.ack().await?;
        let err = pending.await.err().unwrap();
        assert_eq!(err.downcast_ref::<WithValue>().unwrap().value["id"], id);
        let message = err.to_string();
        assert!(
            message.contains("outcome unknown") && message.contains(&format!("--id {id}")),
            "{message}"
        );
        let retry = draft(&args(&format!("skip event-1 --reason why --id {id}")), None)?;
        let reply = send(&op, retry, wait);
        tokio::pin!(reply);
        let again = tokio::select! {
            result = &mut reply => panic!("ended before retry {:?}", result.err()),
            next = deliveries.next() => next.unwrap()?,
        };
        let m = again.message.as_ref().unwrap();
        assert_eq!(m.env.id, id);
        let mut refusal = Reply::refused("already handled");
        refusal.repeated = true;
        h.answer(m, refusal.body(&id)).await?;
        again.ack().await?;
        let err = reply.await.err().unwrap();
        assert_eq!(
            err.downcast_ref::<WithValue>().unwrap().value,
            refusal.body(&id)
        );
        assert!(err.to_string().contains("already handled"));
        Ok(())
    }
}
