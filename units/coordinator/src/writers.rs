//! Workflow 3. Keep only the bridge's link evidence, never notes or actions.
use crate::{Rules, Task, worker::valid_family};
use hgl_ai_kit::Message;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Writers {
    starts: BTreeMap<String, Link>,
    #[serde(default)]
    first_worker: Option<(u64, String)>,
    // A recovery can publish the completion before we recover the owing end.
    ends: BTreeMap<String, Link>,
    done: BTreeMap<String, Link>,
    conflict: bool,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Link {
    id: String,
    host: String,
    seat: Value,
    binding: Option<u64>,
    family: Option<String>,
    model: Option<String>,
    role: Option<String>,
    start_head: Option<String>,
    end_head: Option<String>,
    forge_has: Option<bool>,
    carried: Option<String>,
    wrote: Option<Vec<String>>,
    from_turn: Option<String>,
    task: Option<Task>,
}

impl Writers {
    pub fn contributors(&self) -> Result<BTreeSet<String>, String> {
        use hgl_ai_kit::Seat;
        self.ends
            .values()
            .map(|end| {
                let seat: Seat = serde_json::from_value(end.seat.clone())
                    .map_err(|_| "invalid contributor seat")?;
                match seat {
                    Seat::Topic { name, .. } => Seat::Control { name }.key(),
                    Seat::Worker { ref role, .. } if matches!(role.as_str(), "impl" | "pin") => {
                        seat.key()
                    }
                    _ => Err("unknown contributor".into()),
                }
            })
            .collect()
    }

    pub fn author(&self, name: &str, role: &str, rules: &Rules) -> bool {
        rules
            .seat
            .iter()
            .any(|s| s.name == name && s.role.as_deref() == Some(role))
            && self.ends.values().any(|end| {
                end.seat["kind"] == "topic"
                    && end.seat["name"] == name
                    && end.role.as_deref() == Some(role)
            })
    }

    pub fn record(&mut self, m: &Message) -> anyhow::Result<bool> {
        let b = &m.body;
        // A skipped delivery can put the first worker start after later
        // turns in this fold. Keep the original EVT order for carried work.
        let earlier = b["can_write"] == true
            && b["phase"] == "started"
            && b["seat"]["kind"] == "worker"
            && self
                .first_worker
                .as_ref()
                .is_none_or(|(at, _)| m.place.seq < *at);
        if earlier {
            self.first_worker = Some((m.place.seq, b["id"].as_str().unwrap().into()));
        }
        let (table, key) = if b["phase"] == "round-end-done" {
            (&mut self.done, b["from_turn"].as_str().unwrap())
        } else if b["can_write"] != true {
            return Ok(false);
        } else if b["phase"] == "started" {
            (&mut self.starts, b["id"].as_str().unwrap())
        } else {
            (&mut self.ends, m.env.id.as_str())
        };
        let link: Link = serde_json::from_value(b.clone())?;
        if let Some(previous) = table.get(key) {
            if previous == &link || self.conflict {
                return Ok(earlier);
            }
            self.conflict = true;
        } else {
            table.insert(key.into(), link);
        }
        Ok(true)
    }

    // Git proves ancestry of the first start on main only at the lander.
    // Here every observed writer must be accounted for, up to this exact tip.
    pub fn chain(
        &self,
        task: &Task,
        head: &str,
        rules: &Rules,
    ) -> Result<BTreeSet<String>, &'static str> {
        if self.conflict {
            return Err("conflicting turn evidence");
        }
        if self.done.keys().any(|id| !self.ends.contains_key(id)) {
            return Err("missing owing turn");
        }
        let mut writers = BTreeSet::new();
        let mut links = BTreeMap::new();
        let mut starts = BTreeSet::new();
        let mut carried = None;
        let mut tips = BTreeMap::new();
        let mut completed = BTreeSet::new();
        for (id, turn) in &self.ends {
            let began = self.starts.get(&turn.id);
            if !completed.insert(&turn.id)
                || began.is_some_and(|s| {
                    s.task != turn.task
                        || s.host != turn.host
                        || s.model != turn.model
                        || s.role != turn.role
                        || (s.from_turn.is_some()
                            && turn.from_turn.is_some()
                            && s.from_turn != turn.from_turn)
                        || s.seat != turn.seat
                        || s.family != turn.family
                        || s.binding != turn.binding
                        || s.start_head != turn.start_head
                        || ((turn.carried.is_some() || turn.wrote.is_some())
                            && (s.carried.is_some() || s.wrote.is_some())
                            && (s.carried != turn.carried || s.wrote != turn.wrote))
                })
            {
                return Err("conflicting writer turn");
            }
            if turn.task.as_ref() != Some(task) || turn.binding.unwrap_or_default() == 0 {
                return Err("missing turn task or binding");
            }
            let start = turn
                .start_head
                .as_deref()
                .filter(|h| crate::events::commit(h))
                .ok_or("missing turn start head")?;
            let end = match (turn.forge_has, self.done.get(id)) {
                (Some(true), None) => turn.end_head.as_deref(),
                (Some(false), Some(done))
                    if turn.id == done.id
                        && turn.host == done.host
                        && turn.seat == done.seat
                        && turn.binding == done.binding
                        && turn.family == done.family
                        && turn.task == done.task
                        && (turn.end_head.is_none() || turn.end_head == done.end_head) =>
                {
                    done.end_head.as_deref()
                }
                (Some(false), None) => return Err("round end owed"),
                _ => return Err("missing or conflicting round end"),
            }
            .filter(|h| crate::events::commit(h))
            .ok_or("missing turn end head")?;
            tips.insert(id, end);
            starts.insert(start);
            if start != end && links.insert(end, start).is_some() {
                return Err("conflicting writer chain");
            }
            let origin = began
                .filter(|s| s.carried.is_some() || s.wrote.is_some())
                .unwrap_or(turn);
            match (&origin.carried, &origin.wrote) {
                (Some(base), Some(wrote))
                    if base == start
                        && turn.binding == Some(1)
                        && turn.seat["kind"] == "worker"
                        && self
                            .first_worker
                            .as_ref()
                            .is_some_and(|(_, first)| first == &turn.id)
                        && !wrote.is_empty()
                        && wrote.iter().all(|f| valid_family(f)) =>
                {
                    if carried.replace(start).is_some() {
                        return Err("conflicting carried head");
                    }
                    writers.extend(wrote.iter().cloned());
                }
                (None, None) => (),
                _ => return Err("incomplete carried authors"),
            }
            if turn.seat["role"] == "pin" && turn.family.is_none() && turn.model.is_none() {
                continue;
            }
            let family = turn
                .family
                .as_ref()
                .filter(|s| valid_family(s))
                .ok_or("unknown writer family")?;
            let model = turn.model.as_deref().ok_or("missing writer model")?;
            if rules.family(model).ok() != Some(family) {
                return Err("unknown or conflicting model family");
            }
            writers.insert(family.clone());
        }
        if self.starts.keys().any(|id| !completed.contains(id)) {
            return Err("missing writer end");
        }
        let mut prior = BTreeMap::new();
        for (id, turn) in &self.ends {
            if let Some(from) = turn
                .from_turn
                .as_ref()
                .or_else(|| self.starts.get(&turn.id).and_then(|s| s.from_turn.as_ref()))
            {
                if tips.get(from).copied() != turn.start_head.as_deref() {
                    return Err("missing prior writer turn");
                }
                prior.insert(id, from);
            }
        }
        // A no-change turn adds no SHA edge, but its predecessor must
        // still lead to a beginning. Visit each link at most once.
        let mut checked = BTreeSet::new();
        for id in prior.keys() {
            let mut path = BTreeSet::new();
            let mut cursor = *id;
            while let Some(&from) = prior.get(cursor) {
                if checked.contains(cursor) {
                    break;
                }
                if !path.insert(cursor) {
                    return Err("cyclic prior writer turns");
                }
                cursor = from;
            }
            checked.extend(path);
        }
        if !tips.values().any(|end| *end == head) {
            return Err("no writer end at current head");
        }
        let mut cursor = head;
        let mut seen = BTreeSet::new();
        while let Some(previous) = links.remove(cursor) {
            seen.insert(cursor);
            starts.remove(cursor);
            cursor = previous;
            if seen.contains(cursor) {
                return Err("cyclic writer chain");
            }
        }
        starts.remove(cursor);
        if !links.is_empty() || !starts.is_empty() || carried.is_some_and(|h| h != cursor) {
            return Err("gap in writer chain");
        }
        Ok(writers)
    }
}
