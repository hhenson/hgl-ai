//! The controller's inbox as a corpus (hgl-ai#1762): each note sent to the controller, and
//! what the controller next sent about the same matter.
//!
//! The recorded outcome is read from the note history alone. A decision line in the
//! controller's log is not a note, so it is not seen here: it reads as `nothing`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use chrono::{DateTime, TimeDelta, Utc};
use hgl_ai_gh::precheck::redact;
use hgl_ai_proto::{Kind, Note, Seat};
use regex::Regex;
use serde::{Deserialize, Serialize};

use super::archive::ArchivedNote;
use super::corpus::{Item, cut, note_time};

/// A note's text kept in an item, at most.
pub(super) const MAX_NOTE: usize = 32 * 1024;
/// How much of a body is read for the issues and pull requests it names.
const MAX_REFS: usize = 4096;

/// The controller's reply must come within this long of the note.
fn window() -> TimeDelta {
    TimeDelta::minutes(30)
}

/// What the controller next sent about a note's matter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Outcome {
    /// A review request.
    Review,
    /// Findings to the author.
    Sendback,
    /// A note to an operator opening `Land:`.
    LandAsk,
    /// Any other note to the sender.
    Reply,
    /// An assign, a question to the owner, or a note to a third seat.
    Other,
    /// No note on the matter in the window.
    Nothing,
}

impl Outcome {
    pub(super) const ALL: [Outcome; 6] = [
        Outcome::Review,
        Outcome::Sendback,
        Outcome::LandAsk,
        Outcome::Reply,
        Outcome::Other,
        Outcome::Nothing,
    ];

    pub(super) fn name(self) -> &'static str {
        match self {
            Outcome::Review => "review",
            Outcome::Sendback => "sendback",
            Outcome::LandAsk => "land-ask",
            Outcome::Reply => "reply",
            Outcome::Other => "other",
            Outcome::Nothing => "nothing",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ControllerItem {
    /// `controller:SEQ`.
    pub id: String,
    /// The note's stream sequence.
    pub seq: u64,
    pub at: String,
    pub note: Note,
    pub reference: ControllerReference,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ControllerReference {
    pub outcome: Outcome,
    /// The stream sequence of the controller's note that gave the outcome.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<u64>,
}

/// The seats the outcomes are read against.
#[derive(Debug, Clone)]
pub(super) struct Seats {
    pub controller: Seat,
    pub operators: Vec<Seat>,
}

#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub(super) struct InboxCounts {
    /// Notes to the controller on or after `since`.
    pub notes: usize,
    pub items: usize,
    /// Left out: the history ends less than the window after the note.
    pub open: usize,
    /// Left out: no readable time.
    pub untimed: usize,
    pub outcomes: BTreeMap<String, usize>,
}

struct Sent<'a> {
    seq: u64,
    at: Option<DateTime<Utc>>,
    matter: BTreeSet<(String, u64)>,
    note: &'a Note,
}

static REF: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b([A-Za-z0-9_][A-Za-z0-9_.-]{0,99})#([0-9]+)\b").expect("regex")
});

fn repo_key(repo: &str) -> String {
    repo.rsplit('/').next().unwrap_or(repo).to_ascii_lowercase()
}

/// The (repository, number) pairs a note is about: its own fields, then each `repo#N` its
/// text names. A bare `#N` is not taken: a Ready names the task as `(task #N)` beside its
/// pull request.
pub(super) fn matter(note: &Note) -> BTreeSet<(String, u64)> {
    let mut out = BTreeSet::new();
    if let Some(repo) = &note.repo {
        for n in [Some(note.issue).filter(|n| *n > 0), note.pr]
            .into_iter()
            .flatten()
        {
            out.insert((repo_key(repo), n));
        }
    }
    for c in REF.captures_iter(&cut(&note.body, MAX_REFS)) {
        if let Ok(n) = c[2].parse() {
            out.insert((repo_key(&c[1]), n));
        }
    }
    out
}

/// What a note received is about: its own repository and number, or, with none, what its
/// text names. Another matter named in passing (a receipt citing a related pull request)
/// does not make it that matter's note.
fn subject(note: &Note) -> BTreeSet<(String, u64)> {
    let own: BTreeSet<_> = matter(note)
        .into_iter()
        .filter(|(repo, n)| {
            note.repo.as_deref().map(repo_key).as_deref() == Some(repo)
                && (*n == note.issue || Some(*n) == note.pr)
        })
        .collect();
    if own.is_empty() { matter(note) } else { own }
}

static BARE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^|[^A-Za-z0-9_.-])#([0-9]+)\b").expect("regex"));

/// Every matter a note the controller sent can be an answer to: `matter`, and the bare
/// `#N` of its first line (`Sendback for PR #761`), taken in the note's own repository.
fn reach(note: &Note) -> BTreeSet<(String, u64)> {
    let mut out = matter(note);
    if let Some(repo) = &note.repo {
        let first = cut(note.body.lines().next().unwrap_or(""), 300);
        for c in BARE.captures_iter(&first) {
            if let Ok(n) = c[1].parse() {
                out.insert((repo_key(repo), n));
            }
        }
    }
    out
}

/// The first line of a body after an optional `[runtime]` tag, in lower case: the forge's
/// notes carry their kind there (`Review request:`, `Sendback:`, `Land:`).
fn lead(body: &str) -> String {
    let mut text = body.trim_start();
    if text.starts_with('[')
        && let Some((_, rest)) = text.split_once(']')
    {
        text = rest.trim_start();
    }
    text.lines().next().unwrap_or("").to_ascii_lowercase()
}

/// The class of one note the controller sent, for the sender of the note it answers. A
/// typed `review` or `sendback` counts, and so does a plain note whose first line opens
/// as one (`Review request`, `Review:`, `Re-review`, `Focused re-review`, `Sendback`).
fn classify(sent: &Note, sender: &Seat, operators: &[Seat]) -> Outcome {
    let lead = lead(&sent.body);
    let opens = |words: &[&str]| words.iter().any(|w| lead.starts_with(w));
    if sent.kind == Kind::Review
        || opens(&[
            "review request",
            "signoff request",
            "review:",
            "re-review",
            "focused re-review",
        ])
    {
        Outcome::Review
    } else if sent.kind == Kind::Sendback || opens(&["sendback"]) {
        Outcome::Sendback
    } else if operators.contains(&sent.recipient) && opens(&["land:", "land "]) {
        Outcome::LandAsk
    } else if sent.kind == Kind::Assign {
        Outcome::Other
    } else if &sent.recipient == sender {
        Outcome::Reply
    } else {
        Outcome::Other
    }
}

/// The notes to the controller, by matter and, for a note with no matter, by sender: the
/// bound of each note's outcome. A decision belongs to the last note it can answer, so a
/// later note on the matter (a findings receipt after a clean one) takes the decisions after
/// it, and the earlier note keeps only those before.
#[derive(Default)]
struct Arrivals {
    by_matter: BTreeMap<(String, u64), Vec<u64>>,
    by_sender: BTreeMap<Seat, Vec<u64>>,
}

impl Arrivals {
    fn new(notes: &[ArchivedNote], controller: &Seat) -> Self {
        let mut out = Self::default();
        for ArchivedNote { seq, note } in notes {
            if &note.recipient != controller || &note.sender == controller {
                continue;
            }
            let want = subject(note);
            if want.is_empty() {
                out.by_sender
                    .entry(note.sender.clone())
                    .or_default()
                    .push(*seq);
            }
            for pair in want {
                out.by_matter.entry(pair).or_default().push(*seq);
            }
        }
        out
    }

    /// The sequence of the next note to the controller after `seq` on one matter
    /// (`u64::MAX` if none).
    fn next_on(&self, seq: u64, matter: &(String, u64)) -> u64 {
        Self::after(self.by_matter.get(matter), seq)
    }

    /// The same for a note with no matter: the next note from its sender.
    fn next_from(&self, seq: u64, sender: &Seat) -> u64 {
        Self::after(self.by_sender.get(sender), seq)
    }

    fn after(list: Option<&Vec<u64>>, seq: u64) -> u64 {
        list.and_then(|l| l.get(l.partition_point(|s| *s <= seq)))
            .copied()
            .unwrap_or(u64::MAX)
    }
}

/// How far a note's outcome reaches. Each matter the note holds has its own bound, so a newer
/// note on one matter does not cut off a decision on another.
enum Bound {
    Sender(u64),
    Matters(BTreeMap<(String, u64), u64>),
}

impl Bound {
    fn new(arrivals: &Arrivals, seq: u64, want: &BTreeSet<(String, u64)>, sender: &Seat) -> Self {
        if want.is_empty() {
            Self::Sender(arrivals.next_from(seq, sender))
        } else {
            Self::Matters(
                want.iter()
                    .map(|p| (p.clone(), arrivals.next_on(seq, p)))
                    .collect(),
            )
        }
    }

    /// Whether a note sent as `seq` about `matter` is before the next arrival on a matter both
    /// share.
    fn holds(&self, seq: u64, matter: &BTreeSet<(String, u64)>) -> bool {
        match self {
            Self::Sender(next) => seq <= *next,
            Self::Matters(next) => next
                .iter()
                .any(|(p, next)| matter.contains(p) && seq <= *next),
        }
    }
}

/// One item for each note to the controller on or after `since`. Its outcome is the first
/// decision (`review`, `sendback`, `land-ask`) the controller sent within 30 minutes about
/// the same matter, else the first note on it; none is `nothing`. Only notes sent before the
/// next note to the controller on that matter count: a later one takes the decisions after
/// it. The controller handles several matters in one turn, so notes on other matters are
/// passed over. A note with no matter is answered by a note to its sender. Build requests and
/// the `landed` and `closed` notices of a landing are the tooling's, not decisions, and are
/// passed over. A note newer than the history's end less the window is left out.
pub(super) fn items(
    notes: &[ArchivedNote],
    seats: &Seats,
    since: Option<DateTime<Utc>>,
) -> (Vec<Item>, InboxCounts) {
    let sent: Vec<Sent> = notes
        .iter()
        .filter(|n| {
            n.note.sender == seats.controller
                && !matches!(n.note.kind, Kind::Build | Kind::Landed | Kind::Closed)
        })
        .map(|n| Sent {
            seq: n.seq,
            at: note_time(&n.note.created_at),
            matter: reach(&n.note),
            note: &n.note,
        })
        .collect();
    let arrivals = Arrivals::new(notes, &seats.controller);
    let horizon = notes
        .iter()
        .filter_map(|n| note_time(&n.note.created_at))
        .max();
    let mut counts = InboxCounts::default();
    let mut out = Vec::new();
    for ArchivedNote { seq, note } in notes {
        if note.recipient != seats.controller || note.sender == seats.controller {
            continue;
        }
        let at = note_time(&note.created_at);
        if let Some(since) = since
            && at.is_none_or(|t| t < since)
        {
            continue;
        }
        counts.notes += 1;
        let Some(at) = at else {
            counts.untimed += 1;
            continue;
        };
        if horizon.is_none_or(|h| h - at < window()) {
            counts.open += 1;
            continue;
        }
        let want = subject(note);
        let bound = Bound::new(&arrivals, *seq, &want, &note.sender);
        let mut reference = ControllerReference {
            outcome: Outcome::Nothing,
            by: None,
        };
        for s in &sent[sent.partition_point(|s| s.seq <= *seq)..] {
            let Some(sent_at) = s.at else { continue };
            if sent_at - at > window() {
                break;
            }
            let same = if want.is_empty() {
                s.note.recipient == note.sender
            } else {
                !want.is_disjoint(&s.matter)
            };
            if !same || !bound.holds(s.seq, &s.matter) {
                continue;
            }
            let outcome = classify(s.note, &note.sender, &seats.operators);
            let found = ControllerReference {
                outcome,
                by: Some(s.seq),
            };
            // A decision beats a plain note before it; else the first note stands.
            if matches!(
                outcome,
                Outcome::Review | Outcome::Sendback | Outcome::LandAsk
            ) {
                reference = found;
                break;
            }
            if reference.by.is_none() {
                reference = found;
            }
        }
        *counts
            .outcomes
            .entry(reference.outcome.name().to_owned())
            .or_default() += 1;
        let mut kept = note.clone();
        kept.body = redact(&cut(&note.body, MAX_NOTE));
        out.push(Item::Controller(ControllerItem {
            id: format!("controller:{seq}"),
            seq: *seq,
            at: note.created_at.clone(),
            note: kept,
            reference,
        }));
    }
    counts.items = out.len();
    (out, counts)
}
