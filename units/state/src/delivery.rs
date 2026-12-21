//! A bridge notice records custody, independently of whether a decision
//! or an admission has arrived. A move changes custody, not the issuer's
//! original recipient. A drop or a particular turn ends the delivery.
use super::*;

pub(super) struct Delivery {
    pub(super) origin: Recipient,
    seat: String,
    task: Option<Task>,
    kind: Option<String>,
    dropped: bool,
    pub(super) moved: bool,
    pub(super) turn: Option<String>,
}

impl Delivery {
    fn check_task(&self, e: &Event) -> Option<()> {
        if self.task.is_some() && self.task != e.task() {
            return None;
        }
        Some(())
    }

    pub(super) fn check_turn(&self, e: &Event, note: &mut Value) -> Option<()> {
        self.check_task(e)?;
        if self.dropped
            || self.seat != fleet::address(&e.b["seat"])
            || self.turn.as_ref().is_some_and(|turn| e.b["id"] != *turn)
        {
            return None;
        }
        if let Some(kind) = &self.kind {
            if !note["kind"].is_null() && note["kind"] != *kind {
                return None;
            }
            note["kind"] = json!(kind);
        }
        Some(())
    }

    pub(super) fn check_decision(&self, e: &Event, kind: &str) -> Option<()> {
        self.check_task(e)?;
        self.kind.as_deref().is_none_or(|k| k == kind).then_some(())
    }
}

impl Picture {
    pub(super) fn notice(&self, e: &Event) -> Option<Delivery> {
        let b = e.b;
        let id = text(&b["note"]);
        let seat = &b["seat"];
        let task = e.task();
        let prior = self.deliveries.get(id);
        let kind = b["kind"].as_str().and_then(|k| k.strip_prefix("note."));
        let end = if b["state"] == "ended" {
            text(&b["end"])
        } else {
            ""
        };
        let destination = if end == "move" { &b["moved_to"] } else { seat };
        if let Some(known) = task
            .as_ref()
            .and_then(|t| self.work.get(t))
            .and_then(|work| work.evidence.get(id))
        {
            known.complete(&mut json!({"kind":kind}))?;
        }
        if self
            .note_tasks
            .get(id)
            .is_some_and(|t| Some(t) != task.as_ref())
            || Task::read(destination).is_some_and(|t| Some(&t) != task.as_ref())
            || (end == "move" && destination["kind"] == "topic")
        {
            return None;
        }
        if let Some(old) = prior {
            old.check_task(e)?;
            if old.seat != fleet::address(seat)
                || old.kind.as_deref().zip(kind).is_some_and(|(a, b)| a != b)
                || (old.dropped && end != "drop")
                || old.turn.as_ref().is_some_and(|t| match end {
                    "turn" => b["turn"] != *t,
                    "move" | "drop" => true,
                    _ => false,
                })
            {
                return None;
            }
        }
        let delivery = Delivery {
            origin: prior
                .map(|old| old.origin.clone())
                .unwrap_or_else(|| Recipient {
                    name: control_name(seat).map(str::to_owned),
                    parts: Some(fleet::address(seat)),
                }),
            seat: fleet::address(destination),
            task,
            kind: kind.or_else(|| prior?.kind.as_deref()).map(str::to_owned),
            dropped: end == "drop",
            moved: end == "move" || prior.is_some_and(|old| old.moved),
            turn: if end == "turn" {
                Some(text(&b["turn"]).into())
            } else {
                prior.and_then(|old| old.turn.clone())
            },
        };
        if self
            .recipients
            .get(id)
            .is_some_and(|recipient| !delivery.origin.agrees(recipient))
        {
            return None;
        }
        Some(delivery)
    }
}
