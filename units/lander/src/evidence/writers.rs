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

    pub(crate) fn from_originals(
        t: &Target<'_>,
        events: &[&Message],
        on_main: impl Fn(&str) -> bool,
    ) -> Result<Self, String> {
        let mut writers = Self::default();
        let mut links = BTreeMap::new();
        let mut tips = BTreeSet::new();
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
            let reported = b["end_head"].as_str().filter(|s| hub::is_head(s));
            let end = match b["forge_has"].as_bool() {
                Some(true) => reported,
                Some(false) => {
                    let done = owed
                        .remove(m.env.id.as_str())
                        .ok_or(reported.unwrap_or(t.head))?;
                    let d = &done.body;
                    if !crate::schema::accepts("evt.bridge.turn.v2", d)
                        || d["forge_has"] != true
                        || ["id", "host", "seat", "task", "binding", "family"]
                            .iter()
                            .any(|k| b[k] != d[k])
                        || b.get("end_head").is_some_and(|h| h != &d["end_head"])
                    {
                        return Err(reported.unwrap_or(t.head).into());
                    }
                    d["end_head"].as_str()
                }
                None => None,
            };
            let end = end.filter(|s| hub::is_head(s)).ok_or(t.head)?;
            let start = b["start_head"]
                .as_str()
                .filter(|s| hub::is_head(s))
                .ok_or(end)?;
            // Independence covers every completed write-capable turn, even
            // when it leaves no new commit to traverse (#2658).
            let seat = writer(m, t).ok_or(end)?;
            writers.seats.insert(seat.key().map_err(|_| end)?);
            if b["role"] == "pin-updater" {
                if !b.get("family").is_some_and(|v| v.is_null()) {
                    return Err(end.into());
                }
            } else {
                writers.families.insert(
                    b["family"]
                        .as_str()
                        .filter(|s| family(s))
                        .ok_or(end)?
                        .into(),
                );
            }
            tips.insert(end);
            if start != end && links.insert(end, start).is_some() {
                return Err(end.into());
            }
        }
        if let Some(done) = owed.values().next() {
            return Err(done.body["end_head"]
                .as_str()
                .filter(|s| hub::is_head(s))
                .unwrap_or(t.head)
                .into());
        }
        if on_main(t.head) {
            return Err(t.head.into());
        }
        let mut at = t.head;
        let mut seen = BTreeSet::new();
        while links.contains_key(at) || !on_main(at) {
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
            at = links.get(at).ok_or(at)?;
        }
        // A stationary turn must still sit on the chain, including its root.
        if let Some(gap) = tips
            .into_iter()
            .find(|tip| *tip != at && !seen.contains(tip))
        {
            return Err(gap.into());
        }
        Ok(writers)
    }
}
