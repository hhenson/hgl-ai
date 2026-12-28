//! A member that a red train sent back is set aside: its head is not taken again until the
//! author says Ready once more, the operator asks for its landing or the branch has another
//! visit. The place in EVT at which it went back says what is later.
use super::*;
use crate::contract_read::by_operator;
use crate::evidence::{Target, ready};

/// The place of what a member was set aside for. Another visit has another.
fn key_of(repo: &str, pr: u64, visit: &str) -> Result<String> {
    let visit = crate::attempt::digest(visit.as_bytes());
    let repo = crate::queue::token(repo)?;
    Ok(format!("doc.lander.aside.{repo}.{pr}.{}", &visit[..24]))
}

/// Whether the author or the operator asked for this head again after this place.
fn asked_anew(ask: &LandAsk, events: &[Message], after: u64) -> bool {
    let target = Target {
        repo: &ask.repo,
        issue: ask.task(),
        pr: ask.pr,
        head: &ask.head,
        // Neither of the two is about a `main`.
        main: "",
    };
    let mut later = events.iter().filter(|m| m.place.seq > after);
    later.any(|m| ready(m, target) || by_operator(m, target))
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
            let made = self.history.lock().await.made();
            // In an EVT that was made since then every place is later.
            let after = if v["made"] == json!(made) { through } else { 0 };
            if asked_anew(ask, &view.events, after) {
                return Ok(None);
            }
        }
        let why = v["why"].as_str();
        Ok(Some(
            why.with_context(|| format!("{key} has no reason"))?.into(),
        ))
    }

    /// From here on this head only ends, whoever holds the lease. `through`: the place that
    /// EVT was read to.
    pub(super) async fn set_aside(
        &self,
        ask: &LandAsk,
        visit: &str,
        (through, made): (u64, Time),
        why: &str,
    ) -> Result<()> {
        let key = key_of(&ask.repo, ask.pr, visit)?;
        let row = json!({
            "repo":ask.repo, "pr":ask.pr, "head":ask.head, "visit":visit,
            "through":through, "made":made, "why":crate::redact::redact(why)
        });
        // One that is there was lifted, or its member would not have been in the train.
        match self.hub.doc_get(&key).await? {
            Some(old) => self.hub.doc_update(&key, row, old.revision).await?,
            None => self.hub.doc_create(&key, row).await?,
        };
        Ok(())
    }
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
                "sender":sender,"about":about}, "body":body})
        };
        let text = json!({"text":"claude: Ready again"});
        let ready = event("bridge.host-a", "evt.roles.ready", 1, &text);
        let step = json!({"trigger":6,"rule":"ready-review","action":"land","to":null,
            "reason":"rules r1: reviewed; the operator: its fault was elsewhere",
            "candidates":[],"state":"applied","override":{"request":"ov-1"}});
        let step = event("coordinator", "evt.coordinator.decision", 2, &step);
        let asks = |event: &Value, seq| -> Result<bool> {
            let m = Message::decode(&serde_json::to_vec(event)?, Place::new("EVT", seq));
            Ok(asked_anew(&ask, &[m.map_err(anyhow::Error::msg)?], 40))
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
            ] {
                let mut other = event.clone();
                *other.pointer_mut(at).unwrap() = value;
                assert!(!asks(&other, 41)?, "{at}");
            }
        }
        // The coordinator's own step follows what the lander says.
        let mut own = step;
        own["body"].as_object_mut().unwrap().remove("override");
        assert!(!asks(&own, 41)?);
        Ok(())
    }
}
