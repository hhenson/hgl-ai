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
    Superseded,
    Missing,
}

pub(super) enum Recheck {
    Unchanged,
    WaitForEnd,
    Removed,
}

/// The bridge leaves the writer's end intact when a later round pays its
/// debt. Only the completion of this particular end proves its push.
pub(super) fn pushed_head(turn: &Value) -> Option<&str> {
    let body = &turn["body"];
    let done = &turn["owed"]["done"]["body"];
    let proof = if body["forge_has"] == true {
        body
    } else if done["phase"] == "round-end-done"
        && done["forge_has"] == true
        && turn["id"].is_string()
        && done["from_turn"] == turn["id"]
        && ["id", "seat", "binding", "host", "task"]
            .iter()
            .all(|&key| done[key] == body[key])
        && turn["owed"]["committed"]
            .as_str()
            .or_else(|| body["end_head"].as_str())
            .is_none_or(|head| done["end_head"] == head)
    {
        done
    } else {
        return None;
    };
    proof["end_head"]
        .as_str()
        .filter(|head| crate::events::commit(head))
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
        // A successor can already have pushed and sent its own refusal
        // before its end is stored. An unprepared turn can still write.
        if running["id"].is_string() {
            if running["binding"] != self.binding {
                return Ok(Proof::Missing);
            }
            let prepared = running["prepared"].is_object() || running["retained"] == true;
            if running["id"] == self.turn || !prepared || running["start"]["can_write"] != false {
                return Ok(Proof::Running);
            }
        }
        // A later turn alone says nothing about the branch. Only a
        // confirmed change of head supersedes the blocked push.
        let Some(turns) = doc["turns"].as_array() else {
            return Ok(Proof::Missing);
        };
        let Some(index) = turns.iter().rposition(|t| t["body"]["id"] == self.turn) else {
            return Ok(Proof::Missing);
        };
        let b = &turns[index]["body"];
        let matches = b["seat"] == doc["seat"]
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
            && b["end_head"] == self.head;
        if !matches {
            return Ok(Proof::Missing);
        }
        if turns[index + 1..].iter().any(|t| {
            let b = &t["body"];
            b["seat"] == doc["seat"]
                && b["binding"] == self.binding
                && b["can_write"] == true
                && pushed_head(t).is_some_and(|head| head != self.head)
        }) {
            return Ok(Proof::Superseded);
        }
        Ok(Proof::Pushed)
    }

    fn lost(&self, row: &Row, rules: &Rules, tuning: &Tuning) -> Report {
        let halt = report::Halted {
            at: self.at,
            worker: row.task.worker("pin"),
            head: Some(self.head.clone()),
            rule: "worker-blocked",
            what: format!(
                "the bridge no longer confirms the pin push in turn {}",
                self.turn
            ),
            said: Vec::new(),
            message: Some(self.text.clone()),
        };
        let to = report::Decides::Control(control(rules, "controller"));
        let mut report = Report::new(halt, to, tuning);
        report.at_stop(row, self.binding);
        report
    }
}

impl Row {
    /// The original stop was consumed when the push was verified. If that
    /// proof disappears while waiting, put the stop back for the controller.
    pub(super) async fn recheck_pin(
        &mut self,
        hub: &dyn Hub,
        reading: &Reading,
        tuning: &Tuning,
    ) -> Result<Recheck> {
        let Some(pin) = self.pending_pin() else {
            return Ok(Recheck::Unchanged);
        };
        match pin.proof(hub, self).await? {
            Proof::Running => return Ok(Recheck::WaitForEnd),
            Proof::Pushed => return Ok(Recheck::Unchanged),
            Proof::Superseded => (),
            Proof::Missing => {
                let report = pin.lost(self, &reading.rules(hub).await?.rules, tuning);
                self.reports.push(report);
            }
        }
        self.routing.pin = None;
        Ok(Recheck::Removed)
    }

    pub(in crate::dispatch) fn has_pin_correction(&self) -> bool {
        self.pending_pin().is_some()
    }

    fn pending_pin(&self) -> Option<&Block> {
        let pin = self.pin_block()?;
        let sent = self.routing.sendback.as_ref().is_some_and(|o| {
            o.sent
                && o.intent.action == "sendback"
                && o.intent.rule.as_deref() == Some(RULE)
                && o.visit().is(&pin.at)
        });
        (!sent).then_some(pin)
    }

    pub(super) fn pin_block(&self) -> Option<&Block> {
        let pin = self.routing.pin.as_deref()?;
        if self.work.ended || self.review.issue_state.closed() || self.review.awaits_record() {
            return None;
        }
        let ready = self
            .review
            .newest_ready()
            .is_some_and(|(at, _)| at.newer(&pin.at));
        let moved = self
            .review
            .visit()
            .is_some_and(|v| v.head != pin.head || !v.holds(pin.at));
        (!ready && !moved).then_some(pin)
    }
}
