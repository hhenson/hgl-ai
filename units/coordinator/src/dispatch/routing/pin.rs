//! The pin updater can push and then refuse Ready. Its blocked event goes
//! out before the bridge saves the end, and can arrive after that end.
use super::*;
use crate::redact::quoted;

pub(super) const RULE: &str = "pin-ready-blocked";

#[derive(Serialize, Deserialize)]
pub(super) struct Block {
    pub at: At,
    pub head: String,
    pub text: String,
    pub branch: String,
    turn: String,
    binding: u64,
    host: String,
}

pub(super) enum Proof {
    Running,
    Pushed,
    Missing,
}

impl Block {
    pub fn read(m: &Message, at: At, turn: String, binding: u64) -> Option<Self> {
        let head = m.env.about.as_ref()?.head.as_ref()?;
        let text = m.body["text"].as_str()?;
        let prefix = format!("[pin-updater] Pins pushed at {head} on ");
        let (branch, reason) = text
            .strip_prefix(&prefix)?
            .split_once(" and Ready blocked. ")?;
        if m.env.role.as_deref() != Some("pin-updater")
            || m.env.account.is_some()
            || m.env.model.is_some()
            || !crate::events::commit(head)
            || branch.is_empty()
            || branch.contains(char::is_whitespace)
            || reason.trim().is_empty()
        {
            return None;
        }
        Some(Self {
            at,
            head: head.clone(),
            text: quoted(text, usize::MAX),
            branch: branch.into(),
            turn,
            binding,
            host: m.env.sender.strip_prefix("bridge.")?.to_owned(),
        })
    }

    pub async fn proof(&self, hub: &dyn Hub, row: &Row) -> Result<Proof> {
        let worker = row.task.worker("pin");
        let Some(doc) = closing::worker_doc(hub, &worker).await? else {
            return Ok(Proof::Missing);
        };
        let bound = doc["bindings"].as_array().into_iter().flatten().any(|b| {
            b["number"] == self.binding && b["host"] == self.host && b["released"] != true
        });
        if !bound || row.current_binding(&worker, &doc)? != Some(self.binding) {
            return Ok(Proof::Missing);
        }
        let running = &doc["turn"];
        if running["id"].is_string() {
            return Ok(
                if running["id"] == self.turn && running["binding"] == self.binding {
                    Proof::Running
                } else {
                    Proof::Missing
                },
            );
        }
        let Some(last) = doc["turns"].as_array().and_then(|all| all.last()) else {
            return Ok(Proof::Missing);
        };
        let b = &last["body"];
        Ok(
            if b["id"] == self.turn
                && b["seat"] == doc["seat"]
                && b["task"] == json!(row.task)
                && b["binding"] == self.binding
                && b["host"] == self.host
                && b["role"] == "pin-updater"
                && b["family"].is_null()
                && b.get("account").is_none()
                && b.get("model").is_none()
                && b["phase"] == "ended"
                && b["outcome"] == "blocked"
                && b["can_write"] == true
                && b["forge_has"] == true
                && b["end_head"] == self.head
            {
                Proof::Pushed
            } else {
                Proof::Missing
            },
        )
    }
}

impl Row {
    pub(in crate::dispatch) fn has_pin_correction(&self) -> bool {
        self.pin_block().is_some()
            && !self
                .routing
                .sendback
                .as_ref()
                .is_some_and(|o| o.sent && o.intent.action == "sendback" && self.visits(o))
    }

    pub(super) fn pin_block(&self) -> Option<&Block> {
        let pin = self.routing.pin.as_deref()?;
        let ready = self
            .review
            .newest_ready()
            .is_some_and(|(at, _)| at.newer(&pin.at));
        let moved = self
            .review
            .visit()
            .is_some_and(|v| v.head != pin.head || !v.holds(pin.at));
        (!self.work.ended && !ready && !moved).then_some(pin)
    }
}
