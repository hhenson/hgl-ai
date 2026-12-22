//! Who asked for a run: one seat and the envelope id of its ask. The plan
//! frozen in `asked` decides. A summary's target can only repeat it.
use anyhow::{Context, Result, bail, ensure};
use hgl_ai_kit::{Envelope, hub::Seat};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq)]
pub struct Asker {
    pub seat: Seat,
    pub ask: String,
}

pub fn from_bridge(sender: &str) -> bool {
    sender == "bridge" || sender.starts_with("bridge.")
}

/// `notify` names a control seat. `notify_parts` holds a worker or topic.
pub fn target(v: &Value) -> Result<Option<Seat>> {
    let given = |k: &str| v.get(k).filter(|v| !v.is_null());
    let seat = match (given("notify"), given("notify_parts")) {
        (None, None) => return Ok(None),
        (Some(Value::String(name)), None) => Seat::Control { name: name.clone() },
        (None, Some(parts)) => {
            let seat = serde_json::from_value(parts.clone()).context("invalid asking seat")?;
            ensure!(
                !matches!(seat, Seat::Control { .. }),
                "a control seat is asked by name"
            );
            seat
        }
        _ => bail!("ambiguous asking seat"),
    };
    seat.check().map_err(anyhow::Error::msg)?;
    Ok(Some(seat))
}

fn requested(asked: &Value) -> Result<Option<Asker>> {
    let env: Envelope =
        serde_json::from_value(asked["env"].clone()).context("invalid original request")?;
    let stated = target(&asked["body"])?;
    if !from_bridge(&env.sender) {
        ensure!(stated.is_none(), "unexpected destination");
        return Ok(None);
    }
    ensure!(
        asked["body"]["kind"] == "custom",
        "no seat asks for this run"
    );
    let seat = env.from_seat().context("missing seat")?;
    // Only a control seat may repeat its stamped name.
    ensure!(
        stated.is_none_or(|s| s == seat && matches!(s, Seat::Control { .. })),
        "destination is not the asking seat"
    );
    Ok(Some(Asker { seat, ask: env.id }))
}

fn planned(event: &Value) -> Result<Option<Asker>> {
    let seat = target(event)?;
    let ask = event["ask"].as_str();
    if matches!(
        event["purpose"].as_str(),
        Some("ready" | "iterate" | "custom")
    ) {
        return Ok(Some(Asker {
            seat: seat.context("missing asking seat")?,
            ask: ask.context("missing original ask")?.into(),
        }));
    }
    ensure!(seat.is_none() && ask.is_none(), "no seat asks for this run");
    Ok(None)
}

/// The asker of a run record, in either version's form.
pub fn of(r: &Value) -> Result<Option<Asker>> {
    let asked = &r["asked"];
    let asker = match asked.get("request") {
        Some(request) => requested(request)?,
        None => planned(&asked["event"])?,
    };
    let stated = target(r)?;
    ensure!(
        stated.is_none() || stated.as_ref() == asker.as_ref().map(|a| &a.seat),
        "destination is not the asking seat"
    );
    if let (Some(a), Some(ask)) = (&asker, r["about"]["ask"].as_str()) {
        ensure!(a.ask == ask, "correlation is not the original ask");
    }
    Ok(asker)
}

/// A build event restates its request. Check it against the builder's record.
pub fn check_build(r: &Value, b: &Value) -> Result<()> {
    if r["asked"]["event"]["kind"] != "evt.builder.built" {
        return Ok(());
    }
    let (Some(asker), Some(request)) = (of(r)?, b["asked"].get("request")) else {
        return Ok(());
    };
    let env: Envelope =
        serde_json::from_value(request["env"].clone()).context("invalid build request")?;
    let seat = match env.from_seat() {
        Some(seat) => Some(seat),
        None => target(&request["body"])?,
    };
    ensure!(
        seat.as_ref() == Some(&asker.seat) && env.id == asker.ask,
        "build answers another ask"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::testing::player::Player;
    use serde_json::json;

    #[test]
    fn each_record_names_the_seat_that_its_contract_does() {
        let examples = crate::examples::Examples::new();
        let p = Player::new(&examples.roots()).unwrap();
        for v in ["doc.tester.run.v1", "doc.tester.run.v2"] {
            let (good, _) = p.contracts.examples(v).unwrap();
            assert!(!good.is_empty());
            for e in good {
                let asker = of(&e.value).unwrap_or_else(|err| panic!("{:?}: {err}", e.file));
                let asked = &e.value["asked"];
                let ask = asked["event"]["ask"].as_str();
                match asker {
                    Some(a) => assert_eq!(
                        Some(a.ask.as_str()),
                        ask.or_else(|| asked["request"]["env"]["id"].as_str())
                    ),
                    None => assert!(ask.is_none(), "{:?}", e.file),
                }
            }
        }
        // Each of these is wrong in who asked. v1 accepts three of them.
        let (_, bad) = p.contracts.examples("doc.tester.run.v2").unwrap();
        assert_eq!(bad.len(), 10);
        for e in bad {
            assert!(of(&e.value).is_err(), "{:?}", e.file);
        }
    }

    #[test]
    fn a_summary_only_repeats_the_original_seat_and_ask() {
        let examples = crate::examples::Examples::new();
        let p = Player::new(&examples.roots()).unwrap();
        for (file, other) in [
            ("ready-worker.json", json!({"notify":"demo-7-impl"})),
            ("ready-control.json", json!({"notify":"seat-b"})),
            // These two seats have the same rendered name.
            (
                "custom-final-review-x.json",
                json!({"notify_parts":{"kind":"worker","role":"review","repo":"final-x","issue":7}}),
            ),
            (
                "direct-topic.json",
                json!({"notify_parts":{"kind":"topic","name":"designer","repo":"demo","issue":8}}),
            ),
        ] {
            let (good, _) = p.contracts.examples("doc.tester.run.v2").unwrap();
            let good = good.into_iter().find(|e| e.file.ends_with(file)).unwrap();
            let asker = of(&good.value).unwrap();
            let mut r = good.value.clone();
            for k in ["notify", "notify_parts"] {
                r.as_object_mut().unwrap().remove(k);
            }
            assert_eq!(of(&r).unwrap(), asker, "{file}");
            for (k, v) in other.as_object().unwrap() {
                r[k] = v.clone();
            }
            assert!(of(&r).is_err(), "{file}");
            let mut r = good.value;
            r["about"] = json!({"ask":"another-ask"});
            assert!(of(&r).is_err(), "{file}");
        }
    }
}
