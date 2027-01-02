//! A member that a red train sent back is set aside: its head is not taken again until the
//! author says Ready once more, the operator asks for its landing or the branch has another
//! visit. The place in EVT at which it went back says what is later.
use super::*;
use crate::contract_read::by_operator;
use crate::evidence::{Target, originals, ready};
use crate::journal::SetAside;

/// The place of what a member was set aside for. Another visit has another.
fn key_of(repo: &str, pr: u64, visit: &str) -> Result<String> {
    let visit = crate::attempt::digest(visit.as_bytes());
    let repo = crate::queue::token(repo)?;
    Ok(format!("doc.lander.aside.{repo}.{pr}.{}", &visit[..24]))
}

/// Whether the author or the operator asked for this head again after this place. EVT can have
/// an event once more at a later place, and that is no new word: the first one counts.
fn asked_anew<M: std::borrow::Borrow<Message>>(
    ask: &LandAsk,
    events: &[M],
    after: u64,
) -> Result<bool> {
    let target = Target {
        repo: &ask.repo,
        issue: ask.task(),
        pr: ask.pr,
        head: &ask.head,
        // Neither of the two is about a `main`.
        main: "",
    };
    let events = originals(events).map_err(anyhow::Error::msg)?;
    let mut later = events.into_iter().filter(|m| m.place.seq > after);
    Ok(later.any(|m| ready(m, target) || by_operator(m, target)))
}

impl Lander {
    /// Why this head is not taken again, if a train set it aside and nobody asked anew.
    pub(super) async fn set_aside_before(
        &self,
        ask: &LandAsk,
        visit: &str,
        view: &View,
    ) -> Result<Option<String>> {
        let key = key_of(&ask.repo, ask.pr, visit)?;
        let Some(doc) = self.hub.doc_get(&key).await? else {
            return Ok(None);
        };
        let v = &doc.value;
        ensure!(
            v["head"] == ask.head && v["visit"] == visit,
            "{key} is of another head"
        );
        // An earlier lander named no place, so there only another visit counts.
        if let Some(through) = v["through"].as_u64() {
            let made = self.evidence.read().made();
            // In an EVT that was made since then every place is later.
            let after = if v["made"] == json!(made) { through } else { 0 };
            if asked_anew(ask, &view.events, after)? {
                return Ok(None);
            }
        }
        let why = v["why"].as_str();
        Ok(Some(
            why.with_context(|| format!("{key} has no reason"))?.into(),
        ))
    }
}

/// What keeps this visit out once the decision that has it is saved. `through`: the place that
/// EVT was read to. The reason is bounded as on the line of the refusal.
pub(super) fn set_aside(
    ask: &LandAsk,
    visit: &str,
    (through, made): (u64, Time),
    why: &str,
) -> Result<SetAside> {
    Ok(SetAside {
        key: key_of(&ask.repo, ask.pr, visit)?,
        row: json!({
            "repo":ask.repo, "pr":ask.pr, "head":ask.head, "visit":visit,
            "through":through, "made":made, "why":crate::standing::line(why)
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::train::formation::tests::member;
    use hgl_ai_kit::Place;

    #[test]
    fn another_visit_of_a_pull_request_has_another_place() -> Result<()> {
        let of = |repo: &str, pr, visit: &str| key_of(repo, pr, visit);
        let first = of("demo", 7, "visit-1")?;
        assert!(first.starts_with("doc.lander.aside."), "{first}");
        assert_eq!(first, of("demo", 7, "visit-1")?);
        for other in [
            of("demo", 7, "visit-2")?,
            of("demo", 8, "visit-1")?,
            of("next", 7, "visit-1")?,
        ] {
            assert_ne!(first, other);
        }
        Ok(())
    }

    #[test]
    fn only_a_later_ready_or_operators_step_at_that_head_asks_anew() -> Result<()> {
        let (mut ask, _) = member(7, "bravo");
        ask.issue = Some(12);
        let event = |sender: &str, kind: &str, v: u32, body: &Value| {
            let about = json!({"repo":"demo","issue":12,"pr":7,"head":ask.head});
            json!({"env":{"id":"e-1","kind":kind,"v":v,"time":"20261219T150000Z",
                "sender":sender,"about":about,"role":"implementor"}, "body":body})
        };
        let text = json!({"text":"claude: Ready again"});
        let ready = event("bridge.host-a", "evt.roles.ready", 1, &text);
        let step = json!({"trigger":6,"rule":"ready-review","action":"land","to":null,
            "reason":"rules r1: reviewed; the operator: its fault was elsewhere",
            "candidates":[],"state":"applied","override":{"request":"ov-1"}});
        let step = event("coordinator", "evt.coordinator.decision", 2, &step);
        let asks = |event: &Value, seq| -> Result<bool> {
            let m = Message::decode(&serde_json::to_vec(event)?, Place::new("EVT", seq));
            asked_anew(&ask, &[m.map_err(anyhow::Error::msg)?], 40)
        };
        for event in [&ready, &step] {
            assert!(asks(event, 41)?, "{event}");
            // The one that it was in the train by.
            assert!(!asks(event, 40)?);
            for (at, value) in [
                ("/env/sender", json!("builder.host-a")),
                ("/env/about/head", json!("9".repeat(40))),
                ("/env/about/repo", json!("next")),
                ("/env/about/issue", json!(13)),
                ("/env/kind", json!("evt.roles.other")),
            ] {
                let mut other = event.clone();
                *other.pointer_mut(at).unwrap() = value;
                assert!(!asks(&other, 41)?, "{at}");
            }
        }
        // Only a seat that the coordinator takes a Ready from.
        let worker = |role: &str, issue: u64| json!({"kind":"worker","role":role,"repo":"demo","issue":issue});
        let topic =
            |issue: u64| json!({"kind":"topic","name":"designer","repo":"demo","issue":issue});
        for (seat, role, counts) in [
            (Value::Null, json!("implementor"), true),
            (Value::Null, Value::Null, false),
            (Value::Null, json!("reviewer"), false),
            (worker("impl", 12), json!("implementor"), true),
            (worker("pin", 12), json!("pin-updater"), true),
            (worker("impl", 13), json!("implementor"), false),
            (worker("review", 12), json!("reviewer"), false),
            (topic(12), json!("designer"), true),
            (topic(13), json!("designer"), false),
            (topic(12), json!("reviewer"), false),
        ] {
            let mut other = ready.clone();
            for (key, value) in [("seat_parts", &seat), ("role", &role)] {
                let env = other["env"].as_object_mut().unwrap();
                env.remove(key);
                if !value.is_null() {
                    env.insert(key.into(), value.clone());
                }
            }
            assert_eq!(asks(&other, 41)?, counts, "{seat} {role}");
        }
        // The coordinator's own step follows what the lander says.
        let mut own = step.clone();
        own["body"].as_object_mut().unwrap().remove("override");
        assert!(!asks(&own, 41)?);

        // The same event once more at a later place is no other word.
        for event in [&ready, &step] {
            let at =
                |seq| Message::decode(&serde_json::to_vec(event).unwrap(), Place::new("EVT", seq));
            let twice = [40, 60].map(|seq| at(seq).unwrap());
            assert!(!asked_anew(&ask, &twice, 50)?, "{event}");
            assert!(asked_anew(&ask, &twice, 39)?, "{event}");
        }
        Ok(())
    }
}
