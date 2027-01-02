//! Walk actual writer links, including a failed turn's separately committed round end.
use super::{Target, family, stated, turn};
use crate::git::full_head;
use hgl_ai_kit::{Message, hub::Seat};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Writers {
    pub families: BTreeSet<String>,
    pub seats: BTreeSet<String>,
}

// Association precedes validation. A missing or conflicting task cannot
// hide a writer identified by the bridge's other stamps.
fn candidate(m: &Message, t: &Target<'_>) -> bool {
    let b = &m.body;
    ["task", "seat"]
        .iter()
        .any(|k| b[k]["repo"] == t.repo && b[k]["issue"] == t.issue)
        || m.env
            .about
            .as_ref()
            .is_some_and(|a| a.repo.as_deref() == Some(t.repo) && a.issue == Some(t.issue))
        || matches!(m.env.from_seat(), Some(Seat::Worker { repo, issue, .. } | Seat::Topic {repo,issue,..}) if repo == t.repo && issue == t.issue)
}

fn stamps_match(m: &Message, turn: &serde_json::Value) -> bool {
    [
        ("role", &m.env.role),
        ("account", &m.env.account),
        ("model", &m.env.model),
    ]
    .into_iter()
    .all(|(key, stamp)| stamp.as_ref().is_none_or(|s| turn[key] == *s))
}

fn valid_turn(m: &Message, t: &Target<'_>) -> bool {
    let b = &m.body;
    // A pin runs on the host alone. Check every phase, including the
    // separate round end, which names the seat without repeating the role.
    if b["seat"]["role"] == "pin"
        && (!b.get("family").is_some_and(|v| v.is_null())
            || b.get("model").is_some()
            || b.get("account").is_some()
            || m.env.model.is_some()
            || m.env.account.is_some())
    {
        return false;
    }
    // A recovered round end omits these fields. Compare its envelope
    // with the originating turn when the two records are joined.
    (b["phase"] == "round-end-done" || stamps_match(m, b))
        && b["task"]["repo"] == t.repo
        && b["task"]["issue"] == t.issue
        && ["start_head", "end_head", "carried"]
            .iter()
            .all(|k| b.get(k).is_none_or(|v| v.as_str().is_some_and(full_head)))
        && m.env.about.as_ref().is_none_or(|a| {
            a.repo.as_deref().is_none_or(|repo| repo == t.repo)
                && a.issue.is_none_or(|issue| issue == t.issue)
        })
        && m.env.seat_parts.as_ref().is_none_or(|s| {
            serde_json::from_value::<Seat>(b["seat"].clone())
                .ok()
                .as_ref()
                == Some(&s.seat)
        })
        && b["binding"].as_u64().is_some_and(|n| n > 0)
        && stated(m)
}

fn writer(m: &Message, t: &Target<'_>) -> Option<Seat> {
    let b = &m.body;
    let seat: Seat = serde_json::from_value(b["seat"].clone()).ok()?;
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

pub(crate) struct Chain<'a> {
    writers: Writers,
    // Only a validated carried stamp can replace the Git root proof.
    root: Option<&'a str>,
    // Where turns off the line ended as they started. Each must be on main.
    idle: BTreeSet<&'a str>,
    // From the end of each turn of the author that moved the head to its start.
    author: BTreeMap<&'a str, &'a str>,
}

impl<'a> Chain<'a> {
    /// The heads besides the target's that `prove` asks `on_main` about.
    pub fn bases(&self) -> impl Iterator<Item = &'a str> {
        self.root.into_iter().chain(self.idle.iter().copied())
    }

    /// The steps of the task's author alone, from each head to the one before it.
    pub fn author(&self) -> &BTreeMap<&'a str, &'a str> {
        &self.author
    }

    pub fn prove(self, t: &Target<'_>, on_main: impl Fn(&str) -> bool) -> Result<Writers, String> {
        if on_main(t.head) {
            return Err(t.head.into());
        }
        if let Some(base) = self.bases().find(|base| !on_main(base)) {
            return Err(base.into());
        }
        Ok(self.writers)
    }
}

// A stationary turn adds no SHA edge. Check the separately named end
// events as well, including predecessors supplied on the start only.
fn predecessors<'a>(
    tips: &BTreeMap<&'a str, &'a str>,
    merges: &BTreeMap<&'a str, &'a str>,
    prior: &BTreeMap<&'a str, (&'a str, &'a str)>,
) -> Result<(), String> {
    let mut checked = BTreeSet::new();
    for &id in prior.keys() {
        let mut path = BTreeSet::new();
        let mut cursor = id;
        while let Some(&(from, start)) = prior.get(cursor) {
            if checked.contains(cursor) {
                break;
            }
            let mut head = start;
            while tips.get(from).copied() != Some(head)
                && let Some(&parent) = merges.get(head)
            {
                head = parent;
            }
            if !path.insert(cursor) || tips.get(from).copied() != Some(head) {
                return Err(start.into());
            }
            cursor = from;
        }
        checked.extend(path);
    }
    Ok(())
}

#[derive(Default)]
struct Turns<'a> {
    starts: BTreeMap<&'a str, &'a Message>,
    ends: Vec<&'a Message>,
    owed: BTreeMap<&'a str, &'a Message>,
}

impl<'a> Turns<'a> {
    fn read(t: &Target<'_>, events: &[&'a Message]) -> Result<Self, String> {
        let mut turns = Self::default();
        for m in events
            .iter()
            .copied()
            .filter(|m| turn(m) && candidate(m, t))
        {
            let b = &m.body;
            if b["phase"] != "round-end-done" && b["can_write"] == false {
                continue;
            }
            let field = if b["phase"] == "started" {
                "start_head"
            } else {
                "end_head"
            };
            let at = b[field].as_str().filter(|s| full_head(s)).unwrap_or(t.head);
            if !valid_turn(m, t) {
                return Err(at.into());
            }
            match b["phase"].as_str() {
                Some("started") => {
                    let id = b["id"].as_str().ok_or(at)?;
                    if turns.starts.entry(id).or_insert(m).body != m.body {
                        return Err(at.into());
                    }
                }
                Some("round-end-done") => {
                    if let Some(id) = b["from_turn"].as_str()
                        && let Some(prev) = turns.owed.insert(id, m)
                        && prev != m
                    {
                        return Err(t.head.to_owned());
                    }
                }
                Some("ended" | "failed") => turns.ends.push(m),
                _ => return Err(at.into()),
            }
        }
        Ok(turns)
    }
}

fn consistent(start: &serde_json::Value, end: &serde_json::Value) -> bool {
    let same = [
        "host",
        "task",
        "seat",
        "role",
        "binding",
        "model",
        "family",
        "account",
        "runtime",
        "start_head",
        "started_at",
    ];
    same.iter().all(|k| start[k] == end[k])
        && ["from_turn", "carried", "wrote"]
            .iter()
            .all(|k| start.get(k).is_none() || end.get(k).is_none() || start[k] == end[k])
}

/// Include the root so stationary turns there also have a proof.
fn walk<'a>(
    mut at: &'a str,
    links: &BTreeMap<&'a str, &'a str>,
) -> Result<(&'a str, BTreeSet<&'a str>), String> {
    let mut seen = BTreeSet::new();
    while seen.insert(at) {
        let Some(&parent) = links.get(at) else {
            return Ok((at, seen));
        };
        at = parent;
    }
    Err(at.into())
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
        Self::trace(t, events, &BTreeMap::new())?.prove(t, on_main)
    }

    pub(crate) fn trace<'a>(
        t: &Target<'a>,
        events: &[&'a Message],
        merges: &BTreeMap<&'a str, &'a str>,
    ) -> Result<Chain<'a>, String> {
        let mut writers = Self::default();
        let mut links = merges.clone();
        let mut tips = BTreeMap::new();
        let mut prior = BTreeMap::new();
        let Turns {
            starts,
            ends,
            mut owed,
        } = Turns::read(t, events)?;
        let mut completed = BTreeSet::new();
        let first = starts
            .values()
            .filter(|m| m.body["seat"]["kind"] == "worker")
            .min_by_key(|m| m.place.seq)
            .map(|m| &m.body["id"]);
        let mut carried = None;
        let mut author = BTreeMap::new();
        for m in ends {
            let b = &m.body;
            let reported = b["end_head"].as_str();
            let end = match b["forge_has"].as_bool() {
                Some(true) => reported,
                Some(false) => {
                    let done = owed
                        .remove(m.env.id.as_str())
                        .ok_or(reported.unwrap_or(t.head))?;
                    let d = &done.body;
                    if !stamps_match(done, b)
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
            let end = end.ok_or(t.head)?;
            let start = b["start_head"].as_str().ok_or(end)?;
            let id = b["id"].as_str().ok_or(end)?;
            let began = starts.get(id).map(|s| &s.body);
            if !completed.insert(id) || began.is_some_and(|s| !consistent(s, b)) {
                return Err(end.into());
            }
            if let Some(from) = b["from_turn"]
                .as_str()
                .or_else(|| began.and_then(|s| s["from_turn"].as_str()))
            {
                prior.insert(m.env.id.as_str(), (from, start));
            }
            let origin = began
                .filter(|s| s.get("carried").is_some() || s.get("wrote").is_some())
                .unwrap_or(b);
            if origin.get("carried").is_some() || origin.get("wrote").is_some() {
                if origin["carried"] != start
                    || b["binding"] != 1
                    || b["seat"]["kind"] != "worker"
                    || first != Some(&b["id"])
                    || carried.replace(start).is_some()
                {
                    return Err(start.into());
                }
                let wrote = origin["wrote"]
                    .as_array()
                    .filter(|v| !v.is_empty())
                    .ok_or(start)?;
                for f in wrote {
                    writers
                        .families
                        .insert(f.as_str().filter(|s| family(s)).ok_or(start)?.into());
                }
            }
            // Independence covers every completed write-capable turn, even
            // when it leaves no new commit to traverse (#2658).
            let seat = writer(m, t).ok_or(end)?;
            if start != end && matches!(&seat, Seat::Worker { role, .. } if role == "impl") {
                author.insert(end, start);
            }
            writers.seats.insert(seat.key().map_err(|_| end)?);
            if b["role"] != "pin-updater" {
                writers.families.insert(
                    b["family"]
                        .as_str()
                        .filter(|s| family(s))
                        .ok_or(end)?
                        .into(),
                );
            }
            tips.insert(m.env.id.as_str(), end);
            if start != end && links.insert(end, start).is_some() {
                return Err(end.into());
            }
        }
        if let Some(done) = owed.values().next() {
            return Err(done.body["end_head"].as_str().unwrap_or(t.head).into());
        }
        if let Some((_, m)) = starts.iter().find(|(id, _)| !completed.contains(*id)) {
            return Err(m.body["start_head"].as_str().unwrap_or(t.head).into());
        }
        predecessors(&tips, merges, &prior)?;
        let mut written = t.head;
        while let Some(&parent) = merges.get(written) {
            written = parent;
        }
        if !tips.values().any(|&h| h == written) {
            return Err(t.head.into());
        }
        let (at, seen) = walk(t.head, &links)?;
        // A turn that wrote nothing off the line leaves its head for `prove`.
        let (wrote, mut idle): (BTreeSet<_>, BTreeSet<_>) = tips
            .values()
            .copied()
            .filter(|tip| !seen.contains(tip))
            .partition(|tip| links.contains_key(tip) && !merges.contains_key(tip));
        // Only a changed writer tip can name the line set aside.
        let mut detached_root = None;
        if let Some(&gap) = wrote.first() {
            let parents: BTreeSet<_> = links.values().copied().collect();
            let mut outer = wrote.iter().copied().filter(|h| !parents.contains(h));
            let tip = outer.next().ok_or(gap)?;
            if !events.iter().any(|m| {
                m.body["detached_writer_head"] == tip
                    && m.body["rule"] == "override"
                    && m.body["override"].is_object()
                    && crate::contract_read::decided(m, *t, "superseded")
            }) {
                return Err(gap.into());
            }
            let (root, line) = walk(tip, &links)?;
            detached_root = Some(root);
            // A second line cannot be waived.
            if let Some(&other) = wrote.iter().find(|h| !line.contains(*h)) {
                return Err(other.into());
            }
            idle.retain(|h| !line.contains(h));
        }
        if carried
            .is_some_and(|root| root != at && Some(root) != detached_root && !idle.contains(root))
        {
            return Err(at.into());
        }
        Ok(Chain {
            writers,
            root: (carried != Some(at)).then_some(at),
            idle,
            author,
        })
    }
}
