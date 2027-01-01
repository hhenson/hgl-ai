//! Workflow 3. Keep only the bridge's link evidence, never notes or actions.
use crate::{Rules, Task, evt::At, worker::valid_family};
use hgl_ai_kit::{Hub, Message, Seat, hub};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct Writers {
    starts: BTreeMap<String, Link>,
    #[serde(default)]
    first_worker: Option<(u64, String)>,
    // A recovery can publish the completion before we recover the owing end.
    ends: BTreeMap<String, Link>,
    done: BTreeMap<String, Link>,
    #[serde(default)]
    originals: Originals,
    // Slice 2 keys stay legacy for good. A timeline behind the row can
    // later expose another candidate the old row already acknowledged.
    #[serde(default)]
    legacy: Legacy,
    conflict: bool,
    // Set by recovery: the timeline has not yet folded through the migration
    // bound, or a retained row inside it can no longer be read.
    #[serde(skip)]
    uncovered: bool,
    #[serde(skip)]
    unreadable: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Legacy {
    starts: BTreeSet<String>,
    done: BTreeSet<String>,
    #[serde(default)]
    ends: BTreeSet<String>,
    // The newest legacy copy held for recovery.
    #[serde(default)]
    through: Option<u64>,
    // The EVT place of this task's migration decision. It follows every
    // event slice 2 acknowledged, which no delivered place can show: a
    // delivery may be delayed, and a saved Ready may never fold again.
    // Only a timeline folded through both bounds holds every candidate.
    #[serde(default)]
    park: Option<u64>,
    // Every EVT place from the task's first turn through this one was read
    // and compared, so a later expiry cannot reopen it.
    #[serde(default)]
    verified: Option<u64>,
    // The first of those places that EVT no longer holds.
    #[serde(default)]
    gap: Option<u64>,
}

/// One task-scoped decision, published once after the upgrade. A timeline
/// folded through its place has folded all slice 2 history for the task.
pub(crate) fn migration(task: &Task) -> String {
    format!("migrate-{}", crate::review::scope(task))
}

async fn park(hub: &dyn Hub, task: &Task, trigger: u64) -> anyhow::Result<u64> {
    let id = migration(task);
    if let Some(m) = hub.fetch(&id).await? {
        anyhow::ensure!(
            m.env.sender == hub.identity() && m.env.kind == "evt.coordinator.decision",
            "migration decision id already used"
        );
        return Ok(m.place.seq);
    }
    let body = serde_json::json!({"trigger":trigger,"rule":"slice-2-migration","action":"park",
        "state":"not-acted","to":null,"candidates":[],
        "reason":"waiting for retained writer history"});
    let event = hgl_ai_kit::Draft::new("evt.coordinator.decision", body)
        .v(2)
        .id(id)
        .about(hgl_ai_kit::About {
            repo: Some(task.repo.clone()),
            issue: Some(task.issue),
            ..Default::default()
        });
    Ok(hub.publish(event).await?.place.seq)
}

// The projected links omit notes, actions and envelope fields. Remember
// their identity without retaining those payloads in the pool or archive.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Originals {
    events: BTreeMap<String, String>,
    starts: BTreeMap<String, String>,
    completions: BTreeMap<String, String>,
    // A completion can arrive before the end that supplies its writer.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    completion_stamps: BTreeMap<String, Stamps>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Stamps {
    role: Option<String>,
    account: Option<String>,
    model: Option<String>,
}

impl Stamps {
    fn matches(&self, turn: &Link) -> bool {
        (self.role.is_none() || self.role == turn.role)
            && (self.account.is_none() || self.account == turn.account)
            && (self.model.is_none() || self.model == turn.model)
    }
}

pub(crate) fn authenticated(m: &Message) -> bool {
    m.place.stream == hub::EVENTS
        && m.place.seq > 0
        && m.env.kind == "evt.bridge.turn"
        && matches!(m.env.v, 2 | 3)
        && m.env
            .sender
            .strip_prefix("bridge.")
            .is_some_and(hub::is_host)
        && m.env.check().is_ok()
}

pub(crate) fn fixed(m: &Message) -> Value {
    let mut stamp = m.env.fixed();
    // A takeover bridge may publish the very same decided end, and a newer one
    // may state it as v3. The saved digests are of v2.
    if matches!(
        m.body["phase"].as_str(),
        Some("ended" | "failed" | "round-end-done")
    ) && authenticated(m)
    {
        stamp["sender"] = Value::Null;
        stamp["v"] = 2.into();
    }
    stamp
}

impl Originals {
    fn record(&mut self, m: &Message) -> anyhow::Result<bool> {
        let b = &m.body;
        let digest = |bytes: Vec<u8>| format!("{:x}", Sha256::digest(bytes));
        let event = digest(serde_json::to_vec(&(fixed(m), b))?);
        if let Some(previous) = self.events.get(&m.env.id) {
            return Ok(previous == &event);
        }
        self.events.insert(m.env.id.clone(), event);
        Ok(match b["phase"].as_str() {
            Some("started") => {
                let body = digest(serde_json::to_vec(b)?);
                let turn = b["id"].as_str().unwrap();
                self.starts
                    .entry(turn.into())
                    .or_insert_with(|| body.clone())
                    == &body
            }
            Some("round-end-done") => {
                let owed = b["from_turn"].as_str().unwrap();
                if m.env.role.is_some() || m.env.account.is_some() || m.env.model.is_some() {
                    self.completion_stamps.insert(
                        owed.into(),
                        Stamps {
                            role: m.env.role.clone(),
                            account: m.env.account.clone(),
                            model: m.env.model.clone(),
                        },
                    );
                }
                self.completions
                    .entry(owed.into())
                    .or_insert_with(|| m.env.id.clone())
                    == &m.env.id
            }
            _ => true,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Link {
    id: String,
    host: String,
    seat: Value,
    binding: Option<u64>,
    family: Option<String>,
    model: Option<String>,
    account: Option<String>,
    runtime: Option<String>,
    started_at: Option<String>,
    role: Option<String>,
    start_head: Option<String>,
    end_head: Option<String>,
    forge_has: Option<bool>,
    carried: Option<String>,
    wrote: Option<Vec<String>>,
    from_turn: Option<String>,
    task: Option<Task>,
}

impl Link {
    // Older links omitted these three fields together. Restore them only
    // from the original turn and check every field the old row did keep.
    fn restore(&mut self, m: &Message) -> anyhow::Result<bool> {
        let original: Self = serde_json::from_value(m.body.clone())?;
        if self.started_at.is_none() {
            self.account.clone_from(&original.account);
            self.runtime.clone_from(&original.runtime);
            self.started_at.clone_from(&original.started_at);
        }
        Ok(!invalid_stamp(m) && *self == original)
    }

    fn contributor(&self) -> Result<String, &'static str> {
        let seat: Seat =
            serde_json::from_value(self.seat.clone()).map_err(|_| "invalid contributor seat")?;
        let role = self.role.as_deref().ok_or("missing writer role")?;
        match &seat {
            Seat::Worker { role: worker, .. }
                if matches!(
                    (worker.as_str(), role),
                    ("impl", "implementor") | ("pin", "pin-updater")
                ) =>
            {
                seat.key()
            }
            Seat::Topic { name, .. }
                if matches!(
                    role,
                    "controller" | "architect" | "designer" | "triage" | "screen"
                ) =>
            {
                Seat::Control { name: name.clone() }.key()
            }
            _ => return Err("conflicting writer seat and role"),
        }
        .map_err(|_| "invalid contributor seat")
    }
}

// Check every supplied head even when another phase supplies the link.
// A pin adds a contributor but no family. Validate before projecting the
// link, since the envelope and field presence are lost in the row.
fn invalid_stamp(m: &Message) -> bool {
    let b = &m.body;
    if b["phase"] != "round-end-done"
        && [
            ("role", &m.env.role),
            ("account", &m.env.account),
            ("model", &m.env.model),
        ]
        .into_iter()
        .any(|(key, stamp)| stamp.as_ref().is_some_and(|s| b[key] != *s))
    {
        return true;
    }
    if let Some(parts) = &m.env.seat_parts
        && serde_json::from_value::<Seat>(b["seat"].clone())
            .ok()
            .as_ref()
            != Some(&parts.seat)
    {
        return true;
    }
    if ["start_head", "end_head", "carried"].iter().any(|field| {
        b.get(field)
            .is_some_and(|v| !v.as_str().is_some_and(crate::events::commit))
    }) {
        return true;
    }
    b["seat"]["role"] == "pin"
        && (b["seat"]["kind"] != "worker"
            || (b["phase"] != "round-end-done" && b["role"] != "pin-updater")
            || !b.get("family").is_some_and(Value::is_null)
            || b.get("account").is_some()
            || b.get("model").is_some()
            || m.env.account.is_some()
            || m.env.model.is_some())
}

impl Writers {
    // Slice 2 stored links without their original events or EVT places.
    // Each such legacy key stays pending until retained evidence resolves
    // it. Compare every retained candidate for the key, not just the first,
    // since the old row may already have acknowledged a contradictory one.
    pub async fn recover(
        &mut self,
        hub: &dyn Hub,
        task: &Task,
        trigger: Option<u64>,
        history_reads: usize,
    ) -> anyhow::Result<()> {
        self.uncovered = false;
        self.unreadable = false;
        if self.conflict {
            return Ok(());
        }
        // New folds record each original with its link, so a link without
        // one came from slice 2 or is a delivery waiting for recovery.
        for (id, end) in &mut self.ends {
            if !self.originals.events.contains_key(id) {
                self.legacy.ends.insert(id.clone());
            }
            if !self.originals.events.contains_key(id)
                && let Some(m) = hub.fetch(id).await?
                && m.place.stream == hub::EVENTS
                && m.place.seq > 0
                && matches!(m.body["phase"].as_str(), Some("ended" | "failed"))
                && m.body["can_write"] == true
                && matches!(crate::events::fact(&m), Ok(crate::events::Fact::Turn(t)) if t == *task)
            {
                self.conflict |= !end.restore(&m)? || !self.originals.record(&m)?;
            }
        }
        for id in self.starts.keys() {
            if !self.originals.starts.contains_key(id) {
                self.legacy.starts.insert(id.clone());
            }
        }
        for id in self.done.keys() {
            if !self.originals.completions.contains_key(id) {
                self.legacy.done.insert(id.clone());
            }
        }
        let mut starts = self.legacy.starts.clone();
        if self.first_worker.is_none() {
            starts.extend(
                self.starts
                    .iter()
                    .filter(|(_, start)| start.seat["kind"] == "worker")
                    .map(|(id, _)| id.clone()),
            );
        }
        let owed = self.legacy.done.clone();
        let legacy =
            !self.legacy.starts.is_empty() || !owed.is_empty() || !self.legacy.ends.is_empty();
        if legacy && self.legacy.park.is_none() {
            self.legacy.park = Some(park(hub, task, trigger.unwrap_or(0)).await?);
        }
        if starts.is_empty() && !legacy {
            return Ok(());
        }
        let mut first = self.first_worker.clone();
        let mut found = BTreeSet::new();
        let mut considered = BTreeSet::new();
        let mut consider = |m: &Message| -> anyhow::Result<()> {
            if !considered.insert(m.place.seq) {
                return Ok(());
            }
            // One ID has one event, even where a copy names another task.
            if self.originals.events.contains_key(&m.env.id) {
                self.conflict |= !self.originals.record(m)?;
            }
            if !authenticated(m)
                || !matches!(crate::events::fact(m), Ok(crate::events::Fact::Turn(t)) if t == *task)
            {
                return Ok(());
            }
            if m.body["phase"] == "round-end-done" {
                let id = m.body["from_turn"].as_str().unwrap();
                if owed.contains(id) {
                    self.conflict |=
                        !self.done.get_mut(id).unwrap().restore(m)? || !self.originals.record(m)?;
                }
                return Ok(());
            }
            let id = m.body["id"].as_str().unwrap();
            if m.body["phase"] != "started" || m.body["can_write"] != true || !starts.contains(id) {
                return Ok(());
            }
            self.conflict |=
                !self.starts.get_mut(id).unwrap().restore(m)? || !self.originals.record(m)?;
            found.insert(id.to_owned());
            if m.body["seat"]["kind"] == "worker"
                && first.as_ref().is_none_or(|(at, _)| m.place.seq < *at)
            {
                first = Some((m.place.seq, id.to_owned()));
            }
            Ok(())
        };
        // Bridge starts normally use the turn ID as the event ID. The task
        // timeline indexes every retained event, including a separate ID.
        for id in &starts {
            if let Some(m) = hub.fetch(id).await? {
                consider(&m)?;
            }
        }
        let (retained, folded) = crate::timeline::events(hub, task, "evt.bridge.turn").await?;
        let bound = self.legacy.park.max(self.legacy.through);
        self.uncovered = legacy && !matches!((bound, folded), (Some(at), Some((f, _))) if f >= at);
        // Read each row at its own place: a copy under an earlier ID is not
        // what that ID resolves to. A retained row inside the bound that EVT
        // no longer holds could be a contradicting copy. It withholds the
        // chain unless an earlier recovery already compared it.
        let mut unreadable = false;
        for (id, place) in &retained {
            let at = hgl_ai_kit::Place::new(hub::EVENTS, *place);
            match hub.read_at(&at).await? {
                Some(m) if m.env.id == *id => consider(&m)?,
                _ => {
                    unreadable |= legacy
                        && bound.is_some_and(|b| *place <= b)
                        && self.legacy.verified.is_none_or(|v| *place > v);
                }
            }
        }
        // State indexes an event ID once. Slice 2 can have acknowledged a
        // contradicting copy at a later place that no row names, so read
        // every place from the first turn through the bound.
        let mut clash = false;
        if legacy && !self.uncovered && self.legacy.verified < bound {
            let first = retained.first().map(|(_, place)| *place);
            if let (Some(first), Some(bound)) = (first.filter(|f| Some(*f) <= bound), bound)
                && !unreadable
                && self.legacy.gap.is_none()
            {
                let mut turns = Vec::new();
                self.legacy.gap = crate::evt::read_history(hub, first - 1, bound, history_reads, |m| {
                    let ours = matches!(crate::events::fact(&m), Ok(crate::events::Fact::Turn(t)) if t == *task);
                    if ours || retained.iter().any(|(id, _)| *id == m.env.id) {
                        turns.push(m);
                    }
                })
                .await?;
                for m in &turns {
                    // This ID was first used outside the task's timeline.
                    if !retained.iter().any(|(id, _)| *id == m.env.id)
                        && let Some(first) = hub.fetch(&m.env.id).await?
                    {
                        clash |= fixed(&first) != fixed(m) || first.body != m.body;
                    }
                    consider(m)?;
                }
                if self.legacy.gap.is_none() {
                    self.legacy.verified = Some(bound);
                }
            } else {
                unreadable = true;
            }
            unreadable |= self.legacy.gap.is_some();
        }
        self.unreadable = unreadable;
        self.conflict |= clash;
        if starts.iter().all(|id| found.contains(id)) {
            self.first_worker = first;
        }
        Ok(())
    }

    pub fn contributors(&self) -> Result<BTreeSet<String>, &'static str> {
        self.ends.values().map(Link::contributor).collect()
    }

    /// The control seat or pin worker that wrote this change, for a task
    /// with no implementor bound. A control seat's own work stays its own,
    /// even where another turn pushed later.
    pub fn unassigned_author(&self, head: &str) -> Result<Seat, &'static str> {
        let mut topics = BTreeSet::new();
        let mut tip = None;
        let mut pin = None;
        for (id, turn) in &self.ends {
            let seat: Seat = serde_json::from_value(turn.seat.clone())
                .map_err(|_| "invalid contributor seat")?;
            let end = self
                .done
                .get(id)
                .and_then(|d| d.end_head.as_deref())
                .or(turn.end_head.as_deref());
            match &seat {
                Seat::Topic { .. } => {
                    if end == Some(head) && turn.start_head.as_deref() != end {
                        tip = Some(seat.clone());
                    }
                    topics.insert(seat);
                }
                Seat::Worker { role, .. } if role == "pin" => pin = Some(seat),
                _ => return Err("the implementor that wrote the change is not bound"),
            }
        }
        if let Some(seat) = tip {
            return Ok(seat);
        }
        if topics.len() > 1 {
            return Err("several control seats wrote the change");
        }
        topics.pop_first().or(pin).ok_or("unknown author")
    }

    /// The control seat whose topic wrote the change at this head, for a task
    /// with no implementor bound. With no open pull request there is no head,
    /// and the last topic that wrote has the task. A topic that moved no head
    /// wrote nothing.
    pub fn control(&self, head: Option<&str>) -> Option<String> {
        let author = head.map(|h| self.unassigned_author(h)).transpose().ok()?;
        let mut last = None;
        for (id, turn) in &self.ends {
            let seat: Seat = serde_json::from_value(turn.seat.clone()).ok()?;
            let name = match &seat {
                Seat::Topic { name, .. } => name.clone(),
                Seat::Worker { role, .. } if role == "pin" => continue,
                // An implementor wrote too, so the task is no control seat's own.
                _ => return None,
            };
            let done = self.done.get(id).and_then(|d| d.end_head.as_ref());
            let end = done.or(turn.end_head.as_ref());
            let wrote = end.is_some() && end != turn.start_head.as_ref();
            if wrote && author.as_ref().is_none_or(|a| *a == seat) {
                last = last.max(Some((turn.started_at.clone(), id, name)));
            }
        }
        last.map(|(_, _, name)| name)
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

    fn pending(&self, m: &Message) -> bool {
        let b = &m.body;
        let key = |field: &str| b[field].as_str().unwrap_or_default();
        match b["phase"].as_str() {
            Some("round-end-done") => {
                let id = key("from_turn");
                self.done.contains_key(id) && !self.originals.completions.contains_key(id)
            }
            _ if b["can_write"] != true => false,
            Some("started") => {
                let id = key("id");
                self.starts.contains_key(id) && !self.originals.starts.contains_key(id)
            }
            _ => {
                self.ends.contains_key(&m.env.id) && !self.originals.events.contains_key(&m.env.id)
            }
        }
    }

    /// The place the task timeline must be folded through before slice 2
    /// history can be judged.
    pub fn waiting_for(&self) -> Option<u64> {
        self.uncovered
            .then(|| self.legacy.park.max(self.legacy.through))
            .flatten()
    }

    pub fn mark_conflict(&mut self) -> bool {
        !std::mem::replace(&mut self.conflict, true)
    }

    /// Whether this worker has a folded `started` turn after this place.
    pub(crate) async fn started_after(
        &self,
        hub: &dyn Hub,
        seat: &Value,
        place: At,
    ) -> anyhow::Result<bool> {
        for id in self.originals.events.keys() {
            if let Some(m) = hub.fetch(id).await?
                && m.body["phase"] == "started"
                && m.body["seat"] == *seat
                && At::read(hub, &m).await?.newer(&place)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether a turn with this ID has an `ended` or `failed` link recorded.
    pub(crate) fn has_ended(&self, turn_id: &str) -> bool {
        self.ends.values().any(|link| link.id == turn_id)
    }

    pub fn record(&mut self, m: &Message) -> anyhow::Result<bool> {
        let b = &m.body;
        // A legacy key lacks its original event. A new delivery cannot show
        // which retained event the saved row acknowledged, so leave the key
        // pending for recovery to compare every retained candidate.
        if self.pending(m) {
            self.legacy.through = self.legacy.through.max(Some(m.place.seq));
            return Ok(false);
        }
        if (b["can_write"] == true || b["phase"] == "round-end-done")
            && (invalid_stamp(m) || !self.originals.record(m)?)
        {
            return Ok(self.mark_conflict());
        }
        // A skipped delivery can put the first worker start after later
        // turns in this fold. Keep the original EVT order for carried work.
        let earlier = b["can_write"] == true
            && b["phase"] == "started"
            && b["seat"]["kind"] == "worker"
            && self.first_worker.as_ref().map_or_else(
                || !self.starts.values().any(|s| s.seat["kind"] == "worker"),
                |(at, _)| m.place.seq < *at,
            );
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

    // The lander proves which writer heads are on main.
    // Here every observed writer must be accounted for, up to this exact tip.
    pub fn chain(
        &self,
        task: &Task,
        head: &str,
        rules: &Rules,
    ) -> Result<BTreeSet<String>, String> {
        self.chain_with(task, head, rules, None)
    }

    pub fn chain_with(
        &self,
        task: &Task,
        head: &str,
        rules: &Rules,
        aside: Option<&str>,
    ) -> Result<BTreeSet<String>, String> {
        if self.conflict {
            return Err("conflicting turn evidence".into());
        }
        if self.uncovered {
            return Err("waiting for retained writer history".into());
        }
        if self.unreadable {
            return Err("retained writer history unavailable".into());
        }
        if self.done.keys().any(|id| !self.ends.contains_key(id)) {
            return Err("missing owing turn".into());
        }
        if self
            .starts
            .keys()
            .any(|id| !self.originals.starts.contains_key(id))
            || self
                .ends
                .keys()
                .any(|id| !self.originals.events.contains_key(id))
            || self
                .done
                .keys()
                .any(|id| !self.originals.completions.contains_key(id))
        {
            return Err("unverified retained writer evidence".into());
        }
        let mut writers = BTreeSet::new();
        let mut links = BTreeMap::new();
        let mut carried = None;
        let mut tips = BTreeMap::new();
        let mut completed = BTreeSet::new();
        for (id, turn) in &self.ends {
            turn.contributor()?;
            let began = self.starts.get(&turn.id);
            if !completed.insert(&turn.id)
                || began.is_some_and(|s| {
                    s.task != turn.task
                        || s.host != turn.host
                        || s.model != turn.model
                        || s.account != turn.account
                        || s.runtime != turn.runtime
                        || s.started_at.is_none()
                        || s.started_at != turn.started_at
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
                return Err("conflicting writer turn".into());
            }
            if turn.task.as_ref() != Some(task) || turn.binding.unwrap_or_default() == 0 {
                return Err("missing turn task or binding".into());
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
                        && self
                            .originals
                            .completion_stamps
                            .get(id)
                            .is_none_or(|s| s.matches(turn))
                        && (turn.end_head.is_none() || turn.end_head == done.end_head) =>
                {
                    done.end_head.as_deref()
                }
                (Some(false), None) => return Err("round end owed".into()),
                _ => return Err("missing or conflicting round end".into()),
            }
            .filter(|h| crate::events::commit(h))
            .ok_or("missing turn end head")?;
            tips.insert(id, end);
            if start != end && links.insert(end, start).is_some() {
                return Err("conflicting writer chain".into());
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
                    if carried.replace((start, start == end)).is_some() {
                        return Err("conflicting carried head".into());
                    }
                    writers.extend(wrote.iter().cloned());
                }
                (None, None) => (),
                _ => return Err("incomplete carried authors".into()),
            }
            if turn.seat["role"] == "pin" {
                if turn.role.as_deref() != Some("pin-updater")
                    || turn.family.is_some()
                    || turn.model.is_some()
                {
                    return Err("conflicting pin evidence".into());
                }
                continue;
            }
            let family = turn
                .family
                .as_ref()
                .filter(|s| valid_family(s))
                .ok_or("unknown writer family")?;
            let model = turn.model.as_deref().ok_or("missing writer model")?;
            if rules.family(model).ok() != Some(family) {
                return Err("unknown or conflicting model family".into());
            }
            writers.insert(family.clone());
        }
        if self.starts.keys().any(|id| !completed.contains(id)) {
            return Err("missing writer end".into());
        }
        let mut prior = BTreeMap::new();
        for (id, turn) in &self.ends {
            if let Some(from) = turn
                .from_turn
                .as_ref()
                .or_else(|| self.starts.get(&turn.id).and_then(|s| s.from_turn.as_ref()))
            {
                if tips.get(from).copied() != turn.start_head.as_deref() {
                    return Err("missing prior writer turn".into());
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
                    return Err("cyclic prior writer turns".into());
                }
                cursor = from;
            }
            checked.extend(path);
        }
        if !tips.values().any(|end| *end == head) {
            return Err("no writer end at current head".into());
        }
        let mut cursor = head;
        let mut seen = BTreeSet::new();
        while let Some(previous) = links.remove(cursor) {
            seen.insert(cursor);
            cursor = previous;
            if seen.contains(cursor) {
                return Err("cyclic writer chain".into());
            }
        }
        // The lander checks that a stationary carried head off both lines is on main.
        let carried_fits = |seen: &BTreeSet<&str>, detached_root| {
            carried.is_none_or(|(h, stationary)| {
                h == cursor || Some(h) == detached_root || stationary && !seen.contains(h)
            })
        };
        if links.is_empty() && carried_fits(&seen, None) {
            return Ok(writers);
        }

        let predecessors: BTreeSet<_> = links.values().copied().collect();
        let detached: Vec<_> = links
            .keys()
            .copied()
            .filter(|end| !predecessors.contains(end))
            .collect();
        let commits = if let [tip] = detached.as_slice() {
            if aside == Some(*tip) {
                let mut end = *tip;
                while let Some(start) = links.remove(end) {
                    seen.insert(end);
                    end = start;
                }
                if links.is_empty() && carried_fits(&seen, Some(end)) {
                    return Ok(writers);
                }
            }
            tip.to_string()
        } else if !detached.is_empty() {
            detached.join(", ")
        } else if !links.is_empty() {
            links.keys().copied().collect::<Vec<_>>().join(", ")
        } else {
            carried.map_or(cursor, |(h, _)| h).into()
        };
        Err(format!("gap in writer chain to {head}: {commits}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reassignment_can_set_aside_a_detached_tip_and_keep_both_families() {
        let task = Task {
            repo: "demo".into(),
            issue: 1,
        };
        let main = "1".repeat(40);
        let detached = "2".repeat(40);
        let head = "3".repeat(40);
        let rules: Rules = serde_json::from_value(serde_json::json!({
            "models": {"first": {"family": "gpt"}, "second": {"family": "claude"}}
        }))
        .unwrap();
        let mut evidence = Writers::default();
        for (id, host, binding, model, family, tip) in [
            ("turn-a", "host-a", 1, "first", "gpt", &detached),
            ("turn-b", "host-b", 2, "second", "claude", &head),
        ] {
            let turn = Link {
                id: id.into(),
                host: host.into(),
                seat: serde_json::to_value(task.worker("impl").seat()).unwrap(),
                binding: Some(binding),
                family: Some(family.into()),
                model: Some(model.into()),
                account: None,
                runtime: None,
                started_at: Some("20261229T023700Z".into()),
                role: Some("implementor".into()),
                start_head: Some(main.clone()),
                end_head: Some(tip.clone()),
                forge_has: Some(true),
                carried: None,
                wrote: None,
                from_turn: None,
                task: Some(task.clone()),
            };
            evidence.starts.insert(id.into(), turn.clone());
            evidence.originals.starts.insert(id.into(), id.into());
            evidence.ends.insert(id.into(), turn);
            evidence.originals.events.insert(id.into(), id.into());
        }

        let gap = format!("gap in writer chain to {head}: {detached}");
        assert_eq!(evidence.chain(&task, &head, &rules), Err(gap.clone()));
        assert_eq!(
            evidence.chain_with(&task, &head, &rules, Some(&head)),
            Err(gap)
        );
        assert_eq!(
            evidence.chain_with(&task, &head, &rules, Some(&detached)),
            Ok(BTreeSet::from(["claude".into(), "gpt".into()]))
        );
        evidence.ends.remove("turn-a");
        assert_eq!(
            evidence.chain_with(&task, &head, &rules, Some(&detached)),
            Err("missing writer end".into())
        );
    }
}
