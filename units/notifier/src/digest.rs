//! The scheduled digest (hgl-ai#2400, hgl-ai#5319): on an `evt.scheduler.tick` of the
//! `digest` schedule, reads the events since the last settled digest by place (`event_next`)
//! — open `p2` questions (v2's `p2_batch` / `p2_prune`), `evt.lander.landed`, non-urgent
//! `evt.<unit>.override` records — together with what `doc.state.unit.*` holds set aside,
//! writes one `doc.notifier.item.<tick id>`, and advances [`RECORD`] only once a channel has
//! taken that item.

use std::collections::BTreeMap;

use hgl_ai_kit::{
    About, Check, EventStep, Hub, HubError, Message, Place, Revision, Time,
    clock::parse_stamp,
    hub::{self, EVENTS},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, to_value};

use crate::{
    item::{Asked, Item, ItemState, PREFIX, QUESTION, Row, about, shown, thread_closed},
    notify::Priority,
    release, schema,
    sender::Queue,
    settings::Settings,
};

/// Durable cursor of the scheduled digest. Private to this unit.
pub const RECORD: &str = "doc.notifier.digest";
/// The schedule name that triggers the digest.
pub const SCHEDULE: &str = "digest";
pub(crate) const TICK: &str = "evt.scheduler.tick";
pub(crate) const LANDED: &str = "evt.lander.landed";
pub(crate) const ANSWER: &str = "evt.owner.answer";
const OVERRIDES: &str = "evt.*.override";
const STATE_UNIT_PREFIX: &str = "doc.state.unit.";

/// How many times a multi-part `doc.state.unit.<unit>` read retries if `state` is mid-write.
const MAX_UNIT_RETRIES: usize = 3;
/// Open `p2` questions shown before counting the rest (v2's `crates/owner/src/digest.rs`).
pub const QUESTIONS: usize = 8;
/// Landings, override groups and set-aside items shown before counting the rest.
const LISTED: usize = 10;
/// Characters to which parts are cut before items are left out.
const LEAST_CHARS: usize = 100;

const SCAN_FILTERS: [&str; 4] = [QUESTION, ANSWER, LANDED, OVERRIDES];

/// Durable digest cursor: `through` only advances once a digest item settles as delivered
/// (or a tick had nothing to deliver).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    #[serde(default)]
    pub through: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<Pending>,
}

/// A digest item created for a tick and not yet confirmed settled.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pending {
    pub item: String,
    pub through: u64,
}

/// One open `p2` question in the digest (v2's `crates/owner/src/digest.rs::Question`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Question {
    pub id: String,
    pub title: String,
}

/// Overrides in the window, counted by unit and way.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OverrideCount {
    pub unit: String,
    pub way: String,
    pub count: u64,
    pub refused: u64,
}

/// One message currently set aside (`skip`) in `doc.state.unit.*`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Aside {
    pub unit: String,
    pub id: String,
    pub kind: String,
}

/// Everything assembled for one scheduled digest.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    pub questions: Vec<Question>,
    pub landings: Vec<String>,
    pub overrides: Vec<OverrideCount>,
    pub aside: Vec<Aside>,
}

impl Summary {
    pub fn is_empty(&self) -> bool {
        self.questions.is_empty()
            && self.landings.is_empty()
            && self.overrides.is_empty()
            && self.aside.is_empty()
    }
}

async fn load(hub: &dyn Hub) -> hub::Result<(Cursor, Option<Revision>)> {
    let Some(doc) = hub.doc_get(RECORD).await? else {
        return Ok((Cursor::default(), None));
    };
    let cursor: Cursor = serde_json::from_value(doc.value)
        .map_err(|e| HubError::Invalid(format!("{RECORD} is not a digest cursor: {e}")))?;
    Ok((cursor, Some(doc.revision)))
}

async fn update(hub: &dyn Hub, mut change: impl FnMut(&mut Cursor) -> bool) -> hub::Result<Cursor> {
    loop {
        let (mut cursor, at) = load(hub).await?;
        if !change(&mut cursor) {
            return Ok(cursor);
        }
        let value = to_value(&cursor).expect("a cursor is JSON");
        let written = match at {
            Some(at) => hub.doc_update(RECORD, value, at).await,
            None => hub.doc_create(RECORD, value).await,
        };
        match written {
            Ok(_) => return Ok(cursor),
            Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e),
        }
    }
}

async fn advance_through(hub: &dyn Hub, through: u64) -> hub::Result<Cursor> {
    update(hub, |cursor| {
        if through <= cursor.through && cursor.pending.is_none() {
            return false;
        }
        cursor.through = cursor.through.max(through);
        cursor.pending = None;
        true
    })
    .await
}

async fn record_pending(hub: &dyn Hub, item: &str, through: u64) -> hub::Result<Cursor> {
    update(hub, |cursor| {
        if cursor.through >= through {
            return false;
        }
        if cursor
            .pending
            .as_ref()
            .is_some_and(|p| p.item == item && p.through == through)
        {
            return false;
        }
        cursor.pending = Some(Pending {
            item: item.to_owned(),
            through,
        });
        true
    })
    .await
}

/// Advance the cursor after a digest item settles as `sent`. Called by [`crate::sender::Sender`]
/// only once `doc.notifier.item.<item_id>` records delivery.
pub(crate) async fn settle(hub: &dyn Hub, item_id: &str, seq: Option<u64>) -> hub::Result<()> {
    update(hub, |cursor| {
        if let Some(pending) = cursor.pending.as_ref().filter(|p| p.item == item_id) {
            cursor.through = cursor.through.max(pending.through);
            cursor.pending = None;
            return true;
        }
        // Crash recovery: item was created and delivered before `pending` was written.
        if let Some(seq) = seq.filter(|&s| s > cursor.through && cursor.pending.is_none()) {
            cursor.through = seq;
            return true;
        }
        false
    })
    .await
    .map(drop)
}

/// Reconcile any pending digest cursor against its item document at startup or before a tick.
/// Advances `through` only if the pending item has already settled; leaves it alone while
/// the item is still `unsent`.
pub(crate) async fn reconcile(hub: &dyn Hub) -> hub::Result<Cursor> {
    let (cursor, _) = load(hub).await?;
    let Some(pending) = cursor.pending.clone() else {
        return Ok(cursor);
    };
    let name = format!("{PREFIX}{}", pending.item);
    let state = match hub.doc_get(&name).await? {
        None => None,
        Some(doc) => match serde_json::from_value::<Item>(doc.value) {
            Ok(item) => Some(item.state),
            Err(e) => {
                tracing::error!(item = name, "not an item, clearing pending digest: {e}");
                None
            }
        },
    };
    match state {
        Some(ItemState::Unsent | ItemState::Pending) => Ok(cursor),
        Some(ItemState::Sent | ItemState::Dropped) => {
            update(hub, |c| {
                if c.pending.as_ref().is_some_and(|p| p.item == pending.item) {
                    c.through = c.through.max(pending.through);
                    c.pending = None;
                    true
                } else {
                    false
                }
            })
            .await
        }
        None => {
            update(hub, |c| {
                if c.pending.as_ref().is_some_and(|p| p.item == pending.item) {
                    c.pending = None;
                    true
                } else {
                    false
                }
            })
            .await
        }
    }
}

/// Handle a validated `evt.scheduler.tick` for the `digest` schedule.
pub(crate) async fn on_tick(
    hub: &dyn Hub,
    msg: &Message,
    from: Time,
    rows: &[Row],
    settings: &Settings,
    queue: &Queue,
) -> hub::Result<()> {
    let cursor = reconcile(hub).await?;
    let now = hub.clock().now();
    if let Some(pending) = &cursor.pending {
        if pending.item == msg.env.id {
            let name = format!("{PREFIX}{}", pending.item);
            if let Some(doc) = hub.doc_get(&name).await?
                && let Ok(item) = serde_json::from_value::<Item>(doc.value)
                && item.state == ItemState::Unsent
            {
                queue.add(&item, now, None);
            }
        }
        return Ok(());
    }
    if msg.place.seq <= cursor.through {
        return Ok(());
    }
    // Crash recovery: item was created before `pending` was written.
    let item_name = format!("{PREFIX}{}", msg.env.id);
    if let Some(doc) = hub.doc_get(&item_name).await?
        && let Ok(item) = serde_json::from_value::<Item>(doc.value)
    {
        match item.state {
            ItemState::Unsent => {
                record_pending(hub, &msg.env.id, msg.place.seq).await?;
                queue.add(&item, now, None);
            }
            ItemState::Sent | ItemState::Dropped => {
                advance_through(hub, msg.place.seq).await?;
            }
            ItemState::Pending => {}
        }
        return Ok(());
    }
    let not_after = msg.body["not_after"].as_str().and_then(parse_stamp);
    if not_after.is_some_and(|until| now > until) {
        return Ok(());
    }
    let summary = assemble(hub, cursor.through, msg.place.seq, from, rows).await?;
    if summary.is_empty() {
        advance_through(hub, msg.place.seq).await?;
        return Ok(());
    }
    let (title, priority, link) = render(&summary, settings);
    let item = Item::digest(msg, title, priority, link, now);
    let value = to_value(&item).expect("an item is JSON");
    let stored = match hub.doc_create(&item_name, value).await {
        Ok(_) => Some(item),
        Err(HubError::Conflict { .. }) => {
            let doc = hub.doc_get(&item_name).await?;
            doc.and_then(|d| serde_json::from_value::<Item>(d.value).ok())
        }
        Err(e) => return Err(e),
    };
    match stored {
        Some(item) if item.state == ItemState::Unsent => {
            record_pending(hub, &msg.env.id, msg.place.seq).await?;
            queue.add(&item, now, None);
        }
        Some(item) if matches!(item.state, ItemState::Sent | ItemState::Dropped) => {
            advance_through(hub, msg.place.seq).await?;
        }
        _ => {}
    }
    Ok(())
}

/// Scan `EVT` by place from `(after_seq, through_seq]` and read set-aside items from
/// `doc.state.unit.*`.
pub(crate) async fn assemble(
    hub: &dyn Hub,
    after_seq: u64,
    through_seq: u64,
    from: Time,
    rows: &[Row],
) -> hub::Result<Summary> {
    let filters: Vec<String> = SCAN_FILTERS.iter().map(|s| (*s).to_owned()).collect();
    let mut at = Place::new(EVENTS, after_seq);
    let through = Place::new(EVENTS, through_seq);
    let mut scan = Scan::default();

    loop {
        match hub.event_next(&filters, &at, &through).await? {
            EventStep::End => break,
            EventStep::Passed(place) | EventStep::Gap { last: place, .. } => at = place,
            EventStep::Unread(m) => at = m.place,
            EventStep::Event(m) => {
                at = m.place.clone();
                if after_seq == 0 && m.accepted_at().is_some_and(|t| t < from) {
                    continue;
                }
                scan.take(&m, rows);
            }
        }
    }

    let mut questions = Vec::new();
    for id in scan.p2_order {
        let Some((_, title)) = scan.p2_map.remove(&id) else {
            continue;
        };
        if thread_closed(hub, &id).await? {
            continue;
        }
        questions.push(Question { id, title });
    }
    let overrides = scan
        .overrides
        .into_iter()
        .map(|((unit, way), (count, refused))| OverrideCount {
            unit,
            way,
            count,
            refused,
        })
        .collect();
    let aside = read_asides(hub).await?;
    Ok(Summary {
        questions,
        landings: scan.landings,
        overrides,
        aside,
    })
}

#[derive(Default)]
struct Scan {
    p2_order: Vec<String>,
    p2_map: BTreeMap<String, (String, String)>,
    landings: Vec<String>,
    overrides: BTreeMap<(String, String), (u64, u64)>,
}

impl Scan {
    fn take(&mut self, m: &Message, rows: &[Row]) {
        let kind = m.env.kind.as_str();
        if m.env.v != 1 {
            return;
        }
        match kind {
            QUESTION => {
                if !schema::accepts("evt.roles.question.v1", &m.body) {
                    return;
                }
                match m.body["type"].as_str() {
                    Some("ask") if m.body["priority"] == "p2" => {
                        if rows.iter().any(|r| r.matches(kind, &m.body)) {
                            return;
                        }
                        if let Some(asked) = Asked::of(m)
                            && !self.p2_map.contains_key(&asked.ask)
                        {
                            let title = m.body["title"].as_str().unwrap_or_default().to_owned();
                            self.p2_order.push(asked.ask.clone());
                            self.p2_map.insert(asked.ask, (asked.seat, title));
                        }
                    }
                    Some("withdraw") => {
                        if let Some(by) = Asked::of(m)
                            && self
                                .p2_map
                                .get(&by.ask)
                                .is_some_and(|(seat, _)| seat == &by.seat)
                        {
                            self.p2_map.remove(&by.ask);
                        }
                    }
                    _ => {}
                }
            }
            ANSWER => {
                if m.env.sender != "owner" || !schema::accepts("evt.owner.answer.v1", &m.body) {
                    return;
                }
                if let Some(id) = m.body["id"].as_str() {
                    self.p2_map.remove(id);
                }
            }
            LANDED => {
                if !schema::accepts("evt.lander.landed.v1", &m.body) || has_zero_head(m) {
                    return;
                }
                if rows.iter().any(|r| r.matches(kind, &m.body)) {
                    return;
                }
                self.landings.push(landing_line(m));
            }
            kind if kind.starts_with("evt.") && kind.ends_with(".override") => {
                if !schema::accepts("override-record.v1", &m.body) {
                    return;
                }
                if rows.iter().any(|r| r.matches(kind, &m.body)) {
                    return;
                }
                let unit = kind.split('.').nth(1).unwrap_or_default().to_owned();
                let way = m.body["way"].as_str().unwrap_or_default().to_owned();
                let entry = self.overrides.entry((unit, way)).or_insert((0, 0));
                entry.0 += 1;
                if m.body["outcome"] == "refused" {
                    entry.1 += 1;
                }
            }
            _ => {}
        }
    }
}

/// `evt.lander.landed.v1`: an all-zero `env.about.head` is refused like merge commits.
pub(crate) fn has_zero_head(msg: &Message) -> bool {
    let head = msg.env.about.as_ref().and_then(|a| a.head.as_deref());
    head.is_some_and(|h| h.bytes().all(|b| b == b'0'))
}

fn landing_line(msg: &Message) -> String {
    let on = about(msg.env.about.as_ref());
    let raw = msg.body["units"].as_array();
    let units: Vec<&str> = raw
        .map(|arr| arr.iter().filter_map(|u| u["unit"].as_str()).collect())
        .unwrap_or_default();
    let mark = msg.body["mark"].as_str().unwrap_or("rules");
    let mut detail = Vec::new();
    if !units.is_empty() {
        detail.push(units.join(", "));
    }
    if mark != "rules" {
        detail.push(mark.to_owned());
    }
    if detail.is_empty() {
        on
    } else {
        format!("{on} ({})", detail.join("; "))
    }
}

/// Read every currently set-aside message from `doc.state.unit.*`, handling multi-part sets
/// and withdrawn documents per `doc.state.unit.v1`.
pub(crate) async fn read_asides(hub: &dyn Hub) -> hub::Result<Vec<Aside>> {
    let keys = hub.doc_keys(STATE_UNIT_PREFIX).await?;
    let mut out = Vec::new();
    for key in keys {
        let Some(rest) = key.strip_prefix(STATE_UNIT_PREFIX) else {
            continue;
        };
        // Part 1 is `doc.state.unit.<unit>`; later parts are `doc.state.unit.<unit>.<n>`.
        if rest.is_empty() || rest.contains('.') {
            continue;
        }
        out.extend(read_unit_asides(hub, &key).await?);
    }
    Ok(out)
}

async fn read_unit_asides(hub: &dyn Hub, root: &str) -> hub::Result<Vec<Aside>> {
    for _ in 0..MAX_UNIT_RETRIES {
        let Some(doc) = hub.doc_get(root).await? else {
            return Ok(Vec::new());
        };
        if doc.value["withdrawn"] == true {
            return Ok(Vec::new());
        }
        if !schema::accepts("doc.state.unit.v1", &doc.value) || doc.value.get("part").is_some() {
            return Err(HubError::Invalid(format!(
                "{root} is not doc.state.unit.v1"
            )));
        }
        let unit = doc.value["unit"].as_str().unwrap_or_default().to_owned();
        let mut items = Vec::new();
        push_asides(&unit, &doc.value, &mut items);
        let Some(parts) = doc.value["parts"].as_u64() else {
            return Ok(items);
        };
        let set_id = doc.value["set_id"].as_str();
        let folded = &doc.value["folded"];
        let mut complete = set_id.is_some();
        if complete {
            for n in 2..=parts {
                let key = format!("{root}.{n}");
                let Some(part) = hub.doc_get(&key).await? else {
                    complete = false;
                    break;
                };
                let fits = schema::accepts("doc.state.unit.v1", &part.value)
                    && part.value["withdrawn"] != true
                    && part.value["part"].as_u64() == Some(n)
                    && part.value["unit"] == doc.value["unit"]
                    && part.value["folded"] == *folded
                    && part.value["set_id"].as_str() == set_id;
                if !fits {
                    complete = false;
                    break;
                }
                push_asides(&unit, &part.value, &mut items);
            }
        }
        if complete {
            return Ok(items);
        }
    }
    Err(HubError::Invalid(format!(
        "parts of {root} do not fit together"
    )))
}

fn push_asides(unit: &str, doc: &Value, out: &mut Vec<Aside>) {
    let Some(aside) = doc.get("aside").and_then(Value::as_array) else {
        return;
    };
    for entry in aside {
        let env = &entry["message"]["env"];
        let (Some(id), Some(kind)) = (env["id"].as_str(), env["kind"].as_str()) else {
            continue;
        };
        out.push(Aside {
            unit: unit.to_owned(),
            id: id.to_owned(),
            kind: kind.to_owned(),
        });
    }
}

struct Limits {
    chars: usize,
    questions: usize,
    listed: usize,
}

impl Limits {
    fn shrink(&mut self) -> bool {
        if self.chars > LEAST_CHARS {
            self.chars = (self.chars / 2).max(LEAST_CHARS);
        } else if self.questions > 1 {
            self.questions -= 1;
        } else if self.listed > 1 {
            self.listed -= 1;
        } else {
            return false;
        }
        true
    }
}

/// Format a non-empty digest summary into `(title, priority, link)` bounded to fit a channel
/// (`release::MOST_BYTES`), with all untrusted strings redacted.
pub fn render(summary: &Summary, settings: &Settings) -> (String, Priority, String) {
    let priority = if summary.questions.is_empty() {
        Priority::Normal
    } else {
        Priority::High
    };
    let single_question = summary.questions.len() == 1
        && summary.landings.is_empty()
        && summary.overrides.is_empty()
        && summary.aside.is_empty();
    let link = if single_question {
        let about = About {
            ask: Some(summary.questions[0].id.clone()),
            ..About::default()
        };
        settings.link(Some(&about))
    } else if !summary.questions.is_empty() {
        settings
            .console_url
            .as_deref()
            .map(|url| format!("{url}/questions"))
            .unwrap_or_default()
    } else {
        settings.link(None)
    };
    let mut limits = Limits {
        chars: settings.tuning.title_chars as usize,
        questions: QUESTIONS,
        listed: LISTED,
    };
    let text = loop {
        let text = within(&limits, summary, single_question);
        if text.len() + link.len() <= release::MOST_BYTES || !limits.shrink() {
            break text;
        }
    };
    (text, priority, link)
}

fn within(limits: &Limits, summary: &Summary, single_question: bool) -> String {
    if single_question {
        let title = format!("p2 question: {}", summary.questions[0].title);
        return shown(&title, limits.chars);
    }
    let mut parts = Vec::new();
    if !summary.questions.is_empty() {
        let n = summary.questions.len();
        parts.push(if n == 1 {
            "1 p2 question".into()
        } else {
            format!("{n} p2 questions")
        });
    }
    if !summary.landings.is_empty() {
        parts.push(format!("{} landed", summary.landings.len()));
    }
    if !summary.overrides.is_empty() {
        let total: u64 = summary.overrides.iter().map(|o| o.count).sum();
        parts.push(if total == 1 {
            "1 override".into()
        } else {
            format!("{total} overrides")
        });
    }
    if !summary.aside.is_empty() {
        parts.push(format!("{} set aside", summary.aside.len()));
    }
    let head = format!("Digest: {}", parts.join(", "));
    let mut lines = vec![shown(&head, limits.chars)];

    if !summary.questions.is_empty() {
        lines.push("Questions (p2):".into());
        for q in summary.questions.iter().take(limits.questions) {
            lines.push(format!("- {}", shown(&q.title, limits.chars)));
        }
        let rest = summary.questions.len().saturating_sub(limits.questions);
        if rest > 0 {
            lines.push(format!("and {rest} more"));
        }
    }
    if !summary.landings.is_empty() {
        lines.push("Landed:".into());
        for landing in summary.landings.iter().take(limits.listed) {
            lines.push(format!("- {}", shown(landing, limits.chars)));
        }
        let rest = summary.landings.len().saturating_sub(limits.listed);
        if rest > 0 {
            lines.push(format!("and {rest} more"));
        }
    }
    if !summary.overrides.is_empty() {
        lines.push("Overrides:".into());
        for ov in summary.overrides.iter().take(limits.listed) {
            let line = if ov.refused > 0 {
                format!(
                    "{} {}: {} ({} refused)",
                    ov.unit, ov.way, ov.count, ov.refused
                )
            } else {
                format!("{} {}: {}", ov.unit, ov.way, ov.count)
            };
            lines.push(format!("- {}", shown(&line, limits.chars)));
        }
        let rest = summary.overrides.len().saturating_sub(limits.listed);
        if rest > 0 {
            lines.push(format!("and {rest} more"));
        }
    }
    if !summary.aside.is_empty() {
        lines.push("Set aside:".into());
        for a in summary.aside.iter().take(limits.listed) {
            let line = format!("{}: {} {}", a.unit, a.kind, a.id);
            lines.push(format!("- {}", shown(&line, limits.chars)));
        }
        let rest = summary.aside.len().saturating_sub(limits.listed);
        if rest > 0 {
            lines.push(format!("and {rest} more"));
        }
    }
    lines.join("\n")
}

/// Health check for the scheduled digest cursor.
pub(crate) async fn check(hub: &dyn Hub) -> Check {
    match load(hub).await {
        Err(e) => Check::warn(
            "digest",
            e.to_string(),
            "check doc.notifier.digest on the hub",
        ),
        Ok((cursor, None)) => {
            let detail = format!("no digest sent yet (through {})", cursor.through);
            Check::ok("digest", detail)
        }
        Ok((cursor, Some(_))) => match cursor.pending {
            Some(pending) => {
                let detail = format!(
                    "settled through {}; {} pending through {}",
                    cursor.through, pending.item, pending.through
                );
                Check::ok("digest", detail)
            }
            None => {
                let detail = format!("settled through {}", cursor.through);
                Check::ok("digest", detail)
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Settings {
        Settings {
            console_url: Some("https://console.example".into()),
            ..Settings::default()
        }
    }

    #[test]
    fn a_single_p2_question_links_to_its_thread_at_high_priority() {
        let summary = Summary {
            questions: vec![Question {
                id: "q-00000002".into(),
                title: "Pick a token=SECRET".into(),
            }],
            ..Summary::default()
        };
        let (title, priority, link) = render(&summary, &settings());
        assert_eq!(title, "p2 question: Pick a [redacted]");
        assert_eq!(priority, Priority::High);
        assert_eq!(link, "https://console.example/t/q-00000002");
    }

    #[test]
    fn a_full_digest_lists_all_sections_and_stays_within_channel_bounds() {
        let summary = Summary {
            questions: (1..=10)
                .map(|n| Question {
                    id: format!("q-{n:08x}"),
                    title: format!("Question {n}"),
                })
                .collect(),
            landings: vec!["hgl-ai#365 (contracts)".into()],
            overrides: vec![OverrideCount {
                unit: "forge".into(),
                way: "skip".into(),
                count: 2,
                refused: 1,
            }],
            aside: vec![Aside {
                unit: "forge".into(),
                id: "merged-1".into(),
                kind: "evt.lander.landed".into(),
            }],
        };
        let (title, priority, link) = render(&summary, &settings());
        assert_eq!(priority, Priority::High);
        assert_eq!(link, "https://console.example/questions");
        assert!(
            title.starts_with("Digest: 10 p2 questions, 1 landed, 2 overrides, 1 set aside\n"),
            "{title}"
        );
        assert!(title.contains("and 2 more\nLanded:\n- hgl-ai#365 (contracts)\n"));
        assert!(title.contains("Overrides:\n- forge skip: 2 (1 refused)\n"));
        assert!(title.contains("Set aside:\n- forge: evt.lander.landed merged-1"));
        assert!(title.len() + link.len() <= release::MOST_BYTES);
    }

    #[test]
    fn a_digest_without_questions_has_normal_priority_and_console_link() {
        let summary = Summary {
            landings: vec!["demo#12 (notifier)".into()],
            ..Summary::default()
        };
        let (title, priority, link) = render(&summary, &settings());
        assert_eq!(priority, Priority::Normal);
        assert_eq!(link, "https://console.example/");
        assert_eq!(title, "Digest: 1 landed\nLanded:\n- demo#12 (notifier)");
    }

    #[test]
    fn a_huge_digest_shrinks_to_fit_the_channel_limit() {
        let long = "\u{1f600}".repeat(500);
        let summary = Summary {
            questions: (0..20)
                .map(|n| Question {
                    id: format!("q-{n:08x}"),
                    title: long.clone(),
                })
                .collect(),
            landings: vec![long.clone(); 20],
            overrides: (0..20)
                .map(|n| OverrideCount {
                    unit: format!("unit-{n}"),
                    way: long.clone(),
                    count: 1,
                    refused: 0,
                })
                .collect(),
            aside: (0..20)
                .map(|n| Aside {
                    unit: format!("unit-{n}"),
                    id: long.clone(),
                    kind: "evt.lander.landed".into(),
                })
                .collect(),
        };
        let mut s = settings();
        s.tuning.title_chars = 1000;
        let (title, _, link) = render(&summary, &s);
        assert!(title.len() + link.len() <= release::MOST_BYTES);
        assert!(title.contains("and 19 more"));
    }
}
