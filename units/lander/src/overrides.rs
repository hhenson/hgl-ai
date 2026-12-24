//! Operator client. Only the service can authorize or apply the request.
use crate::{git::full_head, redact::redact, schema};
use anyhow::{Context, Result, bail, ensure};
use hgl_ai_kit::{
    Answer, Draft, Hub, Reply, State,
    command::{Done, WithValue},
    hub,
    way::{Item, Override, SKIP, UNSKIP},
};
use serde_json::{Value, json};

pub const WAYS: [&str; 4] = ["merge", "drop", SKIP, UNSKIP];

/// What `drop` also names where the forge's `renew` came before an attempt was
/// over (#4297): that attempt, and the identity that the repository has now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Renewed {
    pub attempt: String,
    pub receiver: String,
}

impl Renewed {
    pub(crate) fn of(item: &Item) -> Result<Option<Self>> {
        let named = ["attempt", "receiver"].map(|k| item.extra.get(k));
        if named == [None, None] {
            return Ok(None);
        }
        let ids = named.map(|v| v.and_then(Value::as_str).filter(|id| hub::is_id(id)));
        let [Some(attempt), Some(receiver)] = ids else {
            bail!("name both the attempt and the receiver, each by its ID");
        };
        Ok(Some(Self {
            attempt: attempt.into(),
            receiver: receiver.into(),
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
            [way, target, head, flags @ ..] if way == "merge" || way == "drop" => {
                let (repo, pr) = target.rsplit_once('#').context("expected REPO#PR HEAD")?;
                (
                    json!({"way":way,"item":{"repo":repo,"pr":number(pr)?,"head":head}}),
                    flags,
                )
            }
            [way, id, flags @ ..] if way == SKIP || way == UNSKIP => {
                (json!({"way":way,"item":{"id":id}}), flags)
            }
            _ => bail!("expected override merge|drop REPO#PR HEAD or skip|unskip ID"),
        }
    };
    let mut id = None;
    let (pairs, rest) = flags.as_chunks::<2>();
    ensure!(rest.is_empty(), "missing override option value");
    for [flag, value] in pairs {
        match flag.as_str() {
            "--id" if id.is_none() && hub::is_id(value) => id = Some(value.clone()),
            "--reason" if body.get("reason").is_none() => body["reason"] = json!(value),
            "--thread" if body.get("thread").is_none() => body["thread"] = json!(value),
            "--at" if body["way"] == "drop" && body["item"].get("at").is_none() => {
                body["item"]["at"] = json!(number(value)?)
            }
            "--ask-id" if body["way"] == "drop" && body["item"].get("id").is_none() => {
                body["item"]["id"] = json!(value)
            }
            "--attempt" if body["way"] == "drop" && body["item"].get("attempt").is_none() => {
                body["item"]["attempt"] = json!(value)
            }
            "--receiver" if body["way"] == "drop" && body["item"].get("receiver").is_none() => {
                body["item"]["receiver"] = json!(value)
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
            if ov.way == "drop" {
                Renewed::of(&ov.item)?;
            }
        }
        SKIP | UNSKIP => ensure!(
            ov.item.id.as_deref().is_some_and(hub::is_id),
            "expected a message ID"
        ),
        _ => bail!("unknown lander override"),
    }
    Ok(Draft::new("req.lander.override", body).id(id.unwrap_or_else(hub::new_id)))
}

/// A peer's reason is untrusted. Show it only as short plain words that
/// redaction leaves unchanged. Never try to mask part of an escaped value.
fn refusal_reason(reason: Option<&str>) -> String {
    let plain = |s: &str| {
        !s.trim().is_empty()
            && s.len() <= 200
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || " .,:;()#_-".contains(c))
    };
    match reason {
        None => "refused".into(),
        Some(s) if plain(s) && redact(s) == s => s.into(),
        Some(_) => "reason withheld".into(),
    }
}

pub async fn send(h: &dyn Hub, draft: Draft) -> Result<Done> {
    let id = draft.id.clone().context("missing override ID")?;
    let until = h.clock().now() + chrono::Duration::minutes(5);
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
    fn a_drop_names_a_renewed_attempt_whole_or_not_at_all() -> Result<()> {
        let base = format!(
            "drop demo#34 {} --at 2 --ask-id old --reason renewed",
            "a".repeat(40)
        );
        let of = |tail: &str| draft(&args(&format!("{base} {tail}")), None);
        let body = of("--attempt n-1 --receiver r-2")?.body;
        let ov: Override = serde_json::from_value(body.clone())?;
        let named = Renewed::of(&ov.item)?.unwrap();
        assert_eq!((&*named.attempt, &*named.receiver), ("n-1", "r-2"));
        assert_eq!(draft(&[], Some(&body))?.body, body);
        let plain: Override = serde_json::from_value(of("")?.body)?;
        assert_eq!(Renewed::of(&plain.item)?, None);
        for tail in [
            "--attempt n-1",
            "--receiver r-2",
            "--attempt n/1 --receiver r-2",
            "--attempt n-1 --receiver r-2 --receiver r-3",
        ] {
            assert!(of(tail).is_err(), "{tail}");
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
            "a".repeat(201).as_str(),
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
        let pending = send(&op, first);
        tokio::pin!(pending);
        let d = tokio::select! {
            result = &mut pending => panic!("ended before delivery {:?}", result.err()),
            next = deliveries.next() => next.unwrap()?,
        };
        assert_eq!(d.message.as_ref().unwrap().env.id, id);
        clock.advance(chrono::Duration::minutes(5));
        d.ack().await?;
        let err = pending.await.err().unwrap();
        assert_eq!(err.downcast_ref::<WithValue>().unwrap().value["id"], id);
        let message = err.to_string();
        assert!(
            message.contains("outcome unknown") && message.contains(&format!("--id {id}")),
            "{message}"
        );
        let retry = draft(&args(&format!("skip event-1 --reason why --id {id}")), None)?;
        let reply = send(&op, retry);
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
