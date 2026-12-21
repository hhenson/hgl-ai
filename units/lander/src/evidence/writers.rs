//! Walk actual writer links, including a failed turn's separately committed round end.
use super::{Target, bridge, family};
use hgl_ai_kit::{
    Message,
    hub::{self, Seat},
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Writers {
    pub families: BTreeSet<String>,
    pub seats: BTreeSet<String>,
}

fn belongs(m: &Message, t: &Target<'_>) -> bool {
    let b = &m.body;
    b["task"]["repo"] == t.repo
        && b["task"]["issue"] == t.issue
        && m.env
            .about
            .as_ref()
            .is_some_and(|a| a.repo.as_deref() == Some(t.repo) && a.issue == Some(t.issue))
}

fn writer(m: &Message, t: &Target<'_>) -> Option<Seat> {
    let b = &m.body;
    let seat: Seat = serde_json::from_value(b["seat"].clone()).ok()?;
    if !belongs(m, t)
        || !crate::schema::accepts("evt.bridge.turn.v2", b)
        || b["binding"].as_u64()? == 0
    {
        return None;
    }
    let role = b["role"].as_str()?;
    match &seat {
        Seat::Worker {
            role: r,
            repo,
            issue,
        } if repo == t.repo
            && *issue == t.issue
            && matches!(
                (r.as_str(), role),
                ("impl", "implementor") | ("pin", "pin-updater")
            ) =>
        {
            Some(seat)
        }
        Seat::Topic { name, repo, issue }
            if repo == t.repo
                && *issue == t.issue
                && matches!(
                    role,
                    "controller" | "architect" | "designer" | "triage" | "screen"
                ) =>
        {
            Some(Seat::Control { name: name.clone() })
        }
        _ => None,
    }
}

impl Writers {
    /// The error is the first unproved head, as reported in item 2.
    /// A late replay may fill an earlier gap. Follow heads, never arrival times.
    pub fn chain(
        t: &Target<'_>,
        events: &[Message],
        on_main: impl Fn(&str) -> bool,
    ) -> Result<Self, String> {
        Self::from_originals(t, &super::originals(events)?, on_main)
    }

    pub(super) fn from_originals(
        t: &Target<'_>,
        events: &[&Message],
        on_main: impl Fn(&str) -> bool,
    ) -> Result<Self, String> {
        let mut writers = Self::default();
        let mut links = BTreeMap::new();
        let mut owed = BTreeMap::new();
        let mut first: Option<&Message> = None;
        let mut ends = Vec::new();
        for m in events
            .iter()
            .copied()
            .filter(|m| bridge(m, "evt.bridge.turn") && belongs(m, t))
        {
            let b = &m.body;
            match b["phase"].as_str() {
                Some("started") if b["can_write"] == true && b["seat"]["kind"] == "worker" => {
                    if first.is_none_or(|e| e.place.seq > m.place.seq) {
                        first = Some(m)
                    }
                }
                Some("round-end-done") => {
                    if let Some(id) = b["from_turn"].as_str()
                        && let Some(prev) = owed.insert(id, m)
                        && prev != m
                    {
                        return Err(t.head.to_owned());
                    }
                }
                Some("ended" | "failed") if b["can_write"] == true => ends.push(m),
                _ => (),
            }
        }
        for m in ends {
            let b = &m.body;
            let Some(start) = b["start_head"].as_str().filter(|s| hub::is_head(s)) else {
                continue;
            };
            let end = match b["forge_has"].as_bool() {
                Some(true) => b["end_head"].as_str(),
                Some(false) => {
                    let Some(done) = owed.get(m.env.id.as_str()) else {
                        continue;
                    };
                    let d = &done.body;
                    if !crate::schema::accepts("evt.bridge.turn.v2", d)
                        || d["forge_has"] != true
                        || ["id", "seat", "task", "binding", "family"]
                            .iter()
                            .any(|k| b[k] != d[k])
                        || b.get("end_head").is_some_and(|h| h != &d["end_head"])
                    {
                        continue;
                    }
                    d["end_head"].as_str()
                }
                None => None,
            };
            let Some(end) = end.filter(|s| hub::is_head(s)) else {
                continue;
            };
            if start == end {
                continue;
            }
            if let Some(previous) = links.insert(end, (start, m))
                && previous != (start, m)
            {
                return Err(end.into());
            }
        }
        let mut at = t.head;
        let mut seen = BTreeSet::new();
        while !on_main(at) {
            if !seen.insert(at) {
                return Err(at.into());
            }
            if let Some(m) = first
                && m.body["carried"] == at
                && m.body["start_head"] == at
                && m.body["binding"] == 1
            {
                let seat = writer(m, t).ok_or(at)?;
                let wrote = m.body["wrote"]
                    .as_array()
                    .filter(|a| !a.is_empty())
                    .ok_or(at)?;
                for f in wrote {
                    writers
                        .families
                        .insert(f.as_str().filter(|s| family(s)).ok_or(at)?.into());
                }
                writers.seats.insert(seat.key().map_err(|_| at)?);
                break;
            }
            let (start, m) = links.get(at).ok_or(at)?;
            let seat = writer(m, t).ok_or(at)?;
            writers.seats.insert(seat.key().map_err(|_| at)?);
            if m.body["role"] == "pin-updater" {
                if !m.body.get("family").is_some_and(|v| v.is_null()) {
                    return Err(at.into());
                }
            } else {
                writers.families.insert(
                    m.body["family"]
                        .as_str()
                        .filter(|s| family(s))
                        .ok_or(at)?
                        .into(),
                );
            }
            at = start;
        }
        if writers.seats.is_empty() {
            return Err(t.head.into());
        }
        Ok(writers)
    }
}
