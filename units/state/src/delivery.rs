//! Bridge notices record the seat holding a note. Only non-coordinator
//! notes can move. A drop or a particular turn ends the delivery.
use super::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Delivery {
    pub(super) origin: Recipient,
    seat: String,
    task: Option<Task>,
    kind: Option<String>,
    ask: Option<String>,
    control_sender: Option<String>,
    dropped: bool,
    coordinator: bool,
    pub(super) moved: bool,
    turn: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retry: Option<DistilRetry>,
}

#[derive(Clone, Serialize, Deserialize)]
enum DistilRetry {
    FirstNotice,
    Available,
    Started(String),
}

impl Delivery {
    pub(super) fn retry_origin(&self, e: &Event) -> Option<&str> {
        let first = self.turn.as_deref()?;
        if e.kind != "evt.bridge.turn"
            || e.task().is_some()
            || e.b["seat"]["kind"] != "control"
            || e.b["role"] == "deputy"
            || self.seat != note_address(&e.b["seat"])
            || e.b["id"] == first
        {
            return None;
        }
        match &self.retry {
            Some(DistilRetry::Available) if e.b["phase"] == "started" => Some(first),
            Some(DistilRetry::Started(turn)) if e.b["id"] == *turn => Some(first),
            _ => None,
        }
    }

    pub(super) fn observe_turn(&mut self, e: &Event) {
        let id = text(&e.b["id"]);
        // The bridge keeps the first turn as the note's sole delivery end.
        // Its saved retry row and forge writes are private to the bridge.
        if self.retry_origin(e).is_some() {
            self.retry = Some(DistilRetry::Started(id.into()));
            return;
        }
        if matches!(self.retry, Some(DistilRetry::FirstNotice))
            && self.turn.as_deref() == Some(id)
            && e.task().is_none()
            && e.b["seat"]["kind"] == "control"
            && e.b["role"] != "deputy"
            && matches!(text(&e.b["phase"]), "ended" | "failed")
            && e.b["outcome"] != "clean"
            && e.b["ending"]["kind"] != "controller-ended"
        {
            self.retry = Some(DistilRetry::Available);
        }
        self.turn = Some(id.into());
    }

    fn check_task(&self, e: &Event) -> Option<()> {
        if self.task.is_some() && self.task != e.task() {
            return None;
        }
        Some(())
    }

    pub(super) fn check_turn(&self, e: &Event, note: &mut Value) -> Option<()> {
        self.check_task(e)?;
        if self.dropped
            || self.seat != note_address(&e.b["seat"])
            || (e.b["seat"]["kind"] == "topic" && self.task.is_none())
            || (self.turn.as_ref().is_some_and(|turn| e.b["id"] != *turn)
                && self.retry_origin(e).is_none())
        {
            return None;
        }
        if let Some(kind) = &self.kind {
            if !note["kind"].is_null() && note["kind"] != *kind {
                return None;
            }
            note["kind"] = json!(kind);
        }
        if let Some(ask) = &self.ask {
            if !note["ask"].is_null() && note["ask"] != *ask {
                return None;
            }
            note["ask"] = json!(ask);
        }
        // The topic can execute a note taken by its control inbox. Only
        // original deliveries by the service that sends this kind qualify.
        if !self.moved
            && e.b["seat"]["kind"] == "topic"
            && let Some(sender) = self.control_sender.as_deref()
        {
            match self.kind.as_deref() {
                Some("test") if requests::is_tester(sender) => {
                    note["test_inbox"] = json!(self.seat);
                }
                Some("report")
                    if sender
                        .strip_prefix("bridge.")
                        .is_some_and(hgl_ai_kit::hub::is_host) =>
                {
                    note["report_inbox"] = json!(self.seat);
                }
                _ => {}
            }
        }
        Some(())
    }

    pub(super) fn check_decision(&self, e: &Event, kind: &str) -> Option<()> {
        self.check_task(e)?;
        (!self.moved && self.kind.as_deref().is_none_or(|k| k == kind)).then_some(())
    }
}

impl Picture {
    pub(super) fn notice(&self, e: &Event) -> Option<Delivery> {
        let b = e.b;
        let id = text(&b["note"]);
        let seat = &b["seat"];
        let task = e.task();
        let prior = self.deliveries.get(id);
        let sender = b["sender"].as_str();
        let kind = b["kind"].as_str().and_then(|k| k.strip_prefix("note."));
        let ask = e.about["ask"].as_str();
        let end = if b["state"] == "ended" {
            text(&b["end"])
        } else {
            ""
        };
        let destination = if end == "move" { &b["moved_to"] } else { seat };
        let moved = end == "move" || prior.is_some_and(|old| old.moved);
        let mut coordinator = kind.is_some_and(coordinator_note)
            || b["sender"] == "coordinator"
            || prior.is_some_and(|old| old.coordinator);
        if let Some(known) = task
            .as_ref()
            .and_then(|t| self.work.get(t))
            .and_then(|work| work.evidence.get(id))
            .or_else(|| self.inbox.get(id).map(|(_, evidence)| evidence))
        {
            known.complete(&mut json!({"kind":kind,"ask":ask}))?;
            coordinator |= known.coordinator;
        }
        if (moved && coordinator)
            || self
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
            if old.seat != note_address(seat)
                || old
                    .control_sender
                    .as_deref()
                    .zip(sender)
                    .is_some_and(|(a, b)| a != b)
                || old.kind.as_deref().zip(kind).is_some_and(|(a, b)| a != b)
                || old.ask.as_deref().zip(ask).is_some_and(|(a, b)| a != b)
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
        let retry = prior.and_then(|old| old.retry.clone()).or_else(|| {
            (end == "turn"
                && task.is_none()
                && seat["kind"] == "control"
                && kind.or_else(|| prior?.kind.as_deref()) == Some("distil"))
            .then_some(DistilRetry::FirstNotice)
        });
        let delivery = Delivery {
            origin: prior
                .map(|old| old.origin.clone())
                .unwrap_or_else(|| Recipient {
                    name: control_name(seat).map(str::to_owned),
                    parts: Some(note_address(seat)),
                }),
            seat: note_address(destination),
            task,
            kind: kind.or_else(|| prior?.kind.as_deref()).map(str::to_owned),
            ask: ask.or_else(|| prior?.ask.as_deref()).map(str::to_owned),
            control_sender: sender
                .or_else(|| prior?.control_sender.as_deref())
                .filter(|_| seat["kind"] == "control")
                .map(str::to_owned),
            dropped: end == "drop",
            moved,
            coordinator,
            retry,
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
