//! Open operator Land asks, folded from the retained notes and reconciled with the forge.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;
use std::time::Duration;

use chrono::{DateTime, Utc};
use hgl_ai_bus::StreamNote;
use hgl_ai_proto::build::check_repo;
use hgl_ai_proto::{Kind, Note, Seat, check_head, parse_stamp, repo_key, utc_stamp};
use regex::Regex;
use serde::{Deserialize, Serialize};

use super::forge::Forge;
use super::{Bus, Error, Guard, Result, Settings, forge, precheck, state};
use crate::forge::hold_active;

const PAGE: usize = 256;
pub const OVERDUE_AFTER: Duration = Duration::from_secs(30 * 60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LandAsk {
    pub repo: String,
    pub pr: u64,
    pub head: String,
    pub seq: u64,
    pub asked_at: String,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PendingLandAsk {
    pub repo: String,
    pub pr: u64,
    pub head: String,
    pub seq: u64,
    pub asked_at: String,
    pub age_seconds: u64,
    pub overdue: bool,
    pub body: String,
}

impl PendingLandAsk {
    pub fn line(&self) -> String {
        format!(
            "{}#{} at {} age {} (ask seq {}): {}",
            self.repo,
            self.pr,
            self.head,
            format_age(self.age_seconds),
            self.seq,
            super::status_line(&self.body)
        )
    }
}

fn key(repo: &str, pr: u64) -> (String, u64) {
    (repo_key(repo), pr)
}

fn first_line<'a>(note: &'a Note, prefix: &str) -> Option<&'a str> {
    note.body
        .lines()
        .next()?
        .trim_end()
        .strip_prefix(prefix)
        .map(str::trim_start)
}

fn pull_ref(text: &str) -> Option<(String, u64, &str)> {
    let (reference, rest) = text.split_once(char::is_whitespace)?;
    let (repo, pr) = reference.rsplit_once('#')?;
    let pr = pr
        .trim_end_matches([',', ';', '.'])
        .parse()
        .ok()
        .filter(|pr| *pr > 0)?;
    let repo = repo_key(repo);
    check_repo(&repo).ok()?;
    Some((repo, pr, rest))
}

pub(crate) fn ask(note: &Note, controller: &Seat, operator: &Seat) -> Option<LandAsk> {
    if note.kind != Kind::Note
        || note.sender != *controller
        || note.recipient != *operator
        || note.issue == 0
    {
        return None;
    }
    let (repo, pr, head) = hgl_ai_proto::parse_land_ask_line(&note.body)?;
    if note.repo.as_deref().map(repo_key).as_deref() != Some(repo.as_str())
        || note.issue != pr
        || note
            .head
            .as_deref()
            .is_some_and(|envelope| !envelope.eq_ignore_ascii_case(&head))
    {
        return None;
    }
    Some(LandAsk {
        repo,
        pr,
        head,
        seq: 0,
        asked_at: note.created_at.clone(),
        body: note.body.clone(),
    })
}

struct Withdrawal<'a> {
    repo: String,
    pr: u64,
    head: Option<&'a str>,
    seq: Option<u64>,
}

fn withdrawal<'a>(note: &'a Note, controller: &Seat, operator: &Seat) -> Option<Withdrawal<'a>> {
    if note.kind != Kind::Note
        || note.sender != *controller
        || note.recipient != *operator
        || note.issue == 0
    {
        return None;
    }
    let (repo, pr, rest) = pull_ref(first_line(note, "Land update:")?)?;
    if note.repo.as_deref().map(repo_key).as_deref() != Some(repo.as_str()) || note.issue != pr {
        return None;
    }
    // Match the whole control line. Older updates can name a superseded build
    // before the declaration. Its SHA does not scope the withdrawal.
    static WITHDRAWAL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)^\s*(?:(?:head|at)\s+(\S+)\s+)?",
            r"(?:(?:build\s+[0-9a-f]{40}\s+was\s+superseded;\s+)?",
            r"land\s+ask(?:\s+([0-9]+))?\s+(?:is\s+)?)?withdrawn\.?$",
        ))
        .unwrap()
    });
    let control = WITHDRAWAL.captures(rest)?;
    let explicit = control.get(1).map(|token| {
        let token = token.as_str();
        let sha = token.strip_suffix(['.', ',', ';']).unwrap_or(token);
        sha.strip_prefix('(')
            .and_then(|s| s.strip_suffix(')'))
            .or_else(|| sha.strip_prefix('[').and_then(|s| s.strip_suffix(']')))
            .unwrap_or(sha)
    });
    let seq = match control.get(2) {
        Some(n) => Some(n.as_str().parse().ok()?),
        None => None,
    };
    let envelope = note.head.as_deref();
    if let (Some(body), Some(stamp)) = (explicit, envelope)
        && body != stamp
    {
        return None;
    }
    let head = explicit.or(envelope);
    if let Some(sha) = head {
        check_head(sha).ok()?;
    }
    Some(Withdrawal {
        repo,
        pr,
        head,
        seq,
    })
}

fn landed<'a>(note: &'a Note, controller: &Seat) -> Option<(String, u64, &'a str)> {
    if note.kind != Kind::Landed || note.sender != *controller {
        return None;
    }
    Some((
        repo_key(note.repo.as_deref()?),
        note.pr.or(Some(note.issue)).filter(|pr| *pr > 0)?,
        note.head.as_deref()?,
    ))
}

/// Fold controller-authenticated asks, withdrawals and landings in stream order.
pub fn fold(
    notes: impl IntoIterator<Item = StreamNote>,
    controller: &Seat,
    operator: &Seat,
) -> Vec<LandAsk> {
    let mut fold = Fold::default();
    apply(&mut fold, notes, controller, operator, 0);
    sorted(fold.open)
}

/// Check freshness and the current notes stream, inbox and PR before acting
/// on this observation.
#[derive(Serialize, Deserialize)]
pub struct OperatorInbox {
    pub stream: String,
    pub checked_at: DateTime<Utc>,
    pub ack_floor: u64,
    pub last_ack_at: Option<DateTime<Utc>>,
    pub open: Vec<OpenAsk>,
    /// Asks an exact PR read found closed or at another head. A later scan
    /// that omits their PR does not revive them.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub resolved: BTreeSet<u64>,
    /// Notes folded through this sequence. Zero on legacy snapshots.
    #[serde(default)]
    pub(crate) through: u64,
    /// Live in the note fold, but omitted by the PR scan or exact read.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) unlisted: Origins,
    /// First unlisted ask that did not fit. Replay the suffix from notes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) replay_from: Option<u64>,
}

#[derive(Serialize, Deserialize)]
pub struct OpenAsk {
    pub seq: u64,
    pub repo: String,
    pub pr: u64,
    pub head: String,
    pub asked_at: DateTime<Utc>,
    pub acknowledged: bool,
    pub alerted: bool,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Origin {
    repo: String,
    pr: u64,
    head: String,
    asked_at: String,
}

type Origins = BTreeMap<u64, Origin>;

impl OperatorInbox {
    fn covered(&self) -> u64 {
        self.replay_from
            .map_or(self.through, |seq| seq.saturating_sub(1))
    }

    pub(crate) async fn load(bus: &Bus) -> Result<(Option<Self>, u64)> {
        let key = hgl_ai_proto::KEY_COORD_OPERATOR;
        let (entry, revision) = bus.state_last_bytes(key).await?;
        let Some(bytes) = entry else {
            return Ok((None, revision));
        };
        let previous = match serde_json::from_slice(&bytes) {
            Ok(snapshot) => Some(snapshot),
            Err(error) => {
                tracing::warn!("ignoring an invalid {key} snapshot: {error}");
                bus.state_before(key, revision)
                    .await?
                    .iter()
                    .rev()
                    .find_map(|value| serde_json::from_slice(value).ok())
            }
        };
        Ok((previous, revision))
    }
}

#[derive(Clone, Default)]
struct Fold {
    open: BTreeMap<(String, u64), LandAsk>,
    // The body of each ask must still have a retained source note.
    latest: BTreeMap<(String, u64), u64>,
    deleted: BTreeSet<u64>,
}

impl Fold {
    fn resume(saved: &OperatorInbox) -> Self {
        let mut fold = Self::default();
        for a in &saved.open {
            fold.seed(a.seq, &a.repo, a.pr, &a.head, utc_stamp(a.asked_at));
        }
        for (&seq, a) in &saved.unlisted {
            fold.seed(seq, &a.repo, a.pr, &a.head, a.asked_at.clone());
        }
        fold
    }

    fn seed(&mut self, seq: u64, repo: &str, pr: u64, head: &str, asked_at: String) {
        self.open.insert(
            key(repo, pr),
            LandAsk {
                repo: repo.to_owned(),
                pr,
                head: head.to_owned(),
                seq,
                asked_at,
                body: String::new(),
            },
        );
    }

    fn expire(&mut self, first: u64) {
        self.latest
            .retain(|k, last| *last >= first && self.open.contains_key(k));
        self.open.retain(|k, _| self.latest.contains_key(k));
    }
}

fn apply(
    fold: &mut Fold,
    notes: impl IntoIterator<Item = StreamNote>,
    controller: &Seat,
    operator: &Seat,
    covered: u64,
) {
    let open = &mut fold.open;
    for StreamNote { seq, note, .. } in notes {
        // The checkpoint already applied controls in this prefix, including
        // scoped withdrawals of expired originals. Recover bodies only.
        if seq <= covered {
            if let Some(new) = ask(&note, controller, operator) {
                let k = key(&new.repo, new.pr);
                if let Some(current) = open.get_mut(&k)
                    && seq >= current.seq
                    && current.head == new.head
                {
                    current.body = new.body;
                    fold.latest.insert(k, seq);
                }
            }
            continue;
        }
        if let Some((repo, pr, head)) = landed(&note, controller) {
            if open
                .get(&(repo.clone(), pr))
                .is_some_and(|ask| seq >= ask.seq && ask.head.eq_ignore_ascii_case(head))
            {
                open.remove(&(repo, pr));
            }
            continue;
        }
        if let Some(update) = withdrawal(&note, controller, operator) {
            let key = (update.repo, update.pr);
            if open.get(&key).is_some_and(|ask| {
                seq >= ask.seq
                    && update.seq.is_none_or(|seq| ask.seq == seq)
                    && update
                        .head
                        .is_none_or(|head| ask.head.eq_ignore_ascii_case(head))
            }) {
                open.remove(&key);
            }
            continue;
        }
        let Some(mut new) = ask(&note, controller, operator) else {
            continue;
        };
        new.seq = seq;
        let k = key(&new.repo, new.pr);
        // A listed ask can be newer than the suffix we must replay.
        if open.get(&k).is_some_and(|current| current.seq > seq) {
            continue;
        }
        // A missing note between copies might have withdrawn the first one.
        let prior = fold.latest.insert(k.clone(), seq);
        match open.get_mut(&k) {
            Some(current)
                if current.head == new.head
                    && fold
                        .deleted
                        .range(prior.unwrap_or(current.seq)..seq)
                        .next()
                        .is_none() =>
            {
                current.body = new.body;
            }
            _ => {
                open.insert(k, new);
            }
        }
    }
}

fn sorted(open: BTreeMap<(String, u64), LandAsk>) -> Vec<LandAsk> {
    let mut asks: Vec<_> = open.into_values().collect();
    asks.sort_by(|a, b| {
        (&a.asked_at, &a.repo, a.pr, a.seq).cmp(&(&b.asked_at, &b.repo, b.pr, b.seq))
    });
    asks
}

/// Read the retained operator and broadcast notes without spending an inbox delivery.
pub async fn history(bus: &Bus, settings: &Settings) -> Result<Vec<LandAsk>> {
    let (snapshot, _) = OperatorInbox::load(bus).await?;
    Ok(History::default()
        .refresh(bus, settings, snapshot.as_ref())
        .await?
        .asks)
}

/// Repeated scans only read new pages. Apply controls before expiring an
/// original so a retained duplicate keeps its sequence and replay boundary.
#[derive(Default)]
pub(crate) struct History {
    pub(crate) committed: Option<u64>,
    stream: String,
    through: u64,
    fold: Fold,
}

pub(crate) struct Refreshed {
    pub stream: String,
    pub asks: Vec<LandAsk>,
}

impl History {
    /// Save only identities still live at the checkpoint. Closed groups
    /// consume no space, and most identities are already in the inbox.
    pub(crate) fn checkpoint(&self, inbox: &mut OperatorInbox) {
        inbox.through = self.through;
        inbox.replay_from = None;
        let listed: BTreeSet<_> = inbox.open.iter().map(|a| a.seq).collect();
        inbox.unlisted = self
            .fold
            .open
            .values()
            .filter(|a| !listed.contains(&a.seq))
            .map(|a| {
                (
                    a.seq,
                    Origin {
                        repo: a.repo.clone(),
                        pr: a.pr,
                        head: a.head.clone(),
                        asked_at: a.asked_at.clone(),
                    },
                )
            })
            .collect();
        // Give the visible inbox priority. Remove newest origins first so
        // the shortest possible suffix has to be rebuilt on restart.
        if !inbox.unlisted.is_empty() {
            let mut bytes = serde_json::to_vec(inbox).unwrap().len();
            // Reserve room for replay_from and the KV write headers.
            while bytes > hgl_ai_bus::MAX_VALUE_BYTES - 1024
                && let Some((seq, origin)) = inbox.unlisted.pop_last()
            {
                bytes -= serde_json::to_vec(&origin).unwrap().len() + seq.to_string().len() + 3;
                inbox.replay_from = Some(seq);
            }
        }
    }

    pub(crate) async fn refresh(
        &mut self,
        bus: &Bus,
        settings: &Settings,
        previous: Option<&OperatorInbox>,
    ) -> Result<Refreshed> {
        let (stream, mut first, last, deleted) = bus.notes_window_with_deletions().await?;
        // A lost unread note could be a withdrawal or a change of head.
        // Neither a warm cache nor a checkpoint can bridge that gap.
        if self.stream != stream
            || first > self.through.saturating_add(1)
            || self.fold.deleted != deleted
        {
            *self = Self {
                stream: stream.clone(),
                ..Self::default()
            };
        }
        if last > self.through {
            let saved = previous.filter(|p| {
                self.through == 0
                    && first > 1
                    && p.stream == stream
                    && first <= p.through.saturating_add(1)
                    && p.through <= last
            });
            let mut fold = saved.map_or_else(|| self.fold.clone(), Fold::resume);
            fold.deleted = deleted;
            let covered = saved.map_or(0, OperatorInbox::covered);
            let from = first.max(self.through + 1);
            read_into(bus, settings, &mut fold, from, last, covered).await?;
            // Do not commit a partial page if retention raced the read.
            let (current, retained, _, gaps) = bus.notes_window_with_deletions().await?;
            if current != stream || retained > from || gaps != fold.deleted {
                return Err(Error::Invalid(
                    "Land note history changed during replay".into(),
                ));
            }
            first = retained;
            self.fold = fold;
            self.through = last;
        }
        self.committed = None;
        self.fold.expire(first);
        Ok(Refreshed {
            stream,
            asks: sorted(self.fold.open.clone()),
        })
    }
}

async fn read_into(
    bus: &Bus,
    settings: &Settings,
    fold: &mut Fold,
    mut from: u64,
    through: u64,
    covered: u64,
) -> Result<()> {
    let operator = Seat::new("operator").expect("valid operator seat");
    let subjects = vec![operator.subject(), Seat::broadcast().subject()];
    loop {
        let (page, last) = bus
            .read_subjects_page(subjects.clone(), from, PAGE, None)
            .await?;
        apply(
            fold,
            page.into_iter().take_while(|n| n.seq <= through),
            &settings.controller,
            &operator,
            covered,
        );
        match last {
            Some(last) if last >= from && last < through => from = last + 1,
            _ => break,
        }
    }
    Ok(())
}

fn current(ask: &LandAsk, pr: &forge::PullSource) -> bool {
    pr.state == "open" && pr.head.eq_ignore_ascii_case(&ask.head)
}

pub(crate) fn missing(error: &Error) -> bool {
    matches!(error, Error::BoundedReadNotFound)
        || matches!(error, Error::Response { msg, .. } if msg.contains("HTTP 404"))
        || super::exec::is_not_found(error)
}

fn read_error(ask: &LandAsk, error: Error) -> Error {
    let context = format!("reading {}#{} for the open Land asks", ask.repo, ask.pr);
    match crate::redacted_gh_error("reading a pull request for the open Land asks")(error) {
        Error::Invalid(_) => Error::Invalid(context),
        Error::Auth(_) => Error::Auth(context),
        Error::RateLimited(_) => Error::RateLimited(context),
        other => other,
    }
}

/// Drop asks whose pull request is no longer open at the exact requested head.
pub async fn reconcile<F: Forge>(
    bus: &Bus,
    asks: Vec<LandAsk>,
    mut forge_for: impl FnMut(&str) -> std::result::Result<F, Box<Error>>,
) -> Result<Vec<LandAsk>> {
    let mut open = Vec::new();
    for ask in asks {
        if confirm(bus, &ask, &mut forge_for).await? {
            open.push(ask);
        }
    }
    Ok(open)
}

pub(crate) async fn confirm<F: Forge>(
    bus: &Bus,
    ask: &LandAsk,
    forge_for: &mut impl FnMut(&str) -> std::result::Result<F, Box<Error>>,
) -> Result<bool> {
    let forge = forge_for(&ask.repo).map_err(|e| *e)?;
    let forge = forge::Guarded::new(&forge, Guard::new(Some(bus), None));
    match forge.pull_source(&ask.repo, ask.pr).await {
        Ok(pr) => Ok(current(ask, &pr)),
        Err(e) if missing(&e) => Ok(false),
        Err(e) => Err(read_error(ask, e)),
    }
}

/// Reconcile one history snapshot at `now`; an active forge hold refuses the PR reads.
pub async fn reconcile_pending<F: Forge>(
    bus: &Bus,
    asks: Vec<LandAsk>,
    now: DateTime<Utc>,
    forge_for: impl FnMut(&str) -> std::result::Result<F, Box<Error>>,
) -> Result<Vec<PendingLandAsk>> {
    if asks.is_empty() {
        return Ok(Vec::new());
    }
    if let Some(hold) = bus.state_get(state::KEY_HOLD).await?
        && hold_active(&hold.value, now)
    {
        return Err(Error::Held {
            until: hold.value,
            before: "reading the open Land asks' pull requests".into(),
        });
    }
    Ok(at(reconcile(bus, asks, forge_for).await?, now))
}

pub fn at(asks: Vec<LandAsk>, now: DateTime<Utc>) -> Vec<PendingLandAsk> {
    asks.into_iter()
        .map(|ask| {
            let asked_at = parse_stamp(&ask.asked_at).unwrap_or(DateTime::UNIX_EPOCH);
            let age_seconds = (now - asked_at).num_seconds().max(0) as u64;
            PendingLandAsk {
                repo: ask.repo,
                pr: ask.pr,
                head: ask.head,
                seq: ask.seq,
                asked_at: utc_stamp(asked_at),
                age_seconds,
                overdue: age_seconds > OVERDUE_AFTER.as_secs(),
                body: precheck::redact(&ask.body),
            }
        })
        .collect()
}

pub fn status_warning(asks: &[PendingLandAsk]) -> Option<String> {
    let overdue: Vec<String> = asks
        .iter()
        .filter(|ask| ask.overdue)
        .map(|ask| {
            format!(
                "{}#{} at {} ({}, ask seq {})",
                ask.repo,
                ask.pr,
                super::short(&ask.head),
                format_age(ask.age_seconds),
                ask.seq
            )
        })
        .collect();
    (!overdue.is_empty()).then(|| {
        format!(
            "\n\n**Land asks waiting over 30 min:** {}",
            overdue.join(", ")
        )
    })
}

fn format_age(seconds: u64) -> String {
    let days = seconds / 86_400;
    let hours = seconds % 86_400 / 3_600;
    let minutes = seconds % 3_600 / 60;
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else {
        format!("{minutes}m")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forge::PullSource;

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const C: &str = "cccccccccccccccccccccccccccccccccccccccc";

    fn controller() -> Seat {
        Seat::new("controller").unwrap()
    }

    fn operator() -> Seat {
        Seat::new("operator").unwrap()
    }

    fn note(seq: u64, kind: Kind, body: &str) -> StreamNote {
        let mut note = Note::new(controller(), operator(), kind, body);
        note.created_at = format!("20261206T0000{seq:02}Z");
        note.repo = Some("Alpha".into());
        note.issue = 7;
        StreamNote::new(seq, note)
    }

    fn ask_note(seq: u64, head: &str) -> StreamNote {
        note(
            seq,
            Kind::Note,
            &format!("Land: alpha#7 head {head}, clean receipt from r1\n"),
        )
    }

    #[test]
    fn duplicate_asks_keep_their_age_and_new_heads_replace_old_ones() {
        let mut duplicate = ask_note(2, A);
        duplicate.note.body =
            "Land: alpha#7 head aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa, replacement receipt\n"
                .into();
        let asks = fold(
            vec![ask_note(1, A), duplicate, ask_note(3, B), ask_note(4, B)],
            &controller(),
            &operator(),
        );
        assert_eq!(asks.len(), 1);
        assert_eq!(asks[0].head, B);
        assert_eq!(asks[0].seq, 3);
        assert_eq!(asks[0].asked_at, "20261206T000003Z");

        let asks = fold(
            vec![ask_note(1, A), ask_note(2, A)],
            &controller(),
            &operator(),
        );
        assert_eq!(asks.len(), 1);
        assert_eq!(asks[0].seq, 1);
        assert_eq!(asks[0].asked_at, "20261206T000001Z");
    }

    #[test]
    fn incremental_expiry_keeps_an_original_only_through_its_last_duplicate() {
        let mut fold = Fold::default();
        apply(&mut fold, [ask_note(10, A)], &controller(), &operator(), 0);
        apply(&mut fold, [ask_note(15, A)], &controller(), &operator(), 0);
        fold.expire(12);
        let ask = &fold.open[&key("alpha", 7)];
        assert_eq!(ask.seq, 10);
        assert_eq!(ask.asked_at, "20261206T000010Z");
        let mut expired = fold.clone();
        expired.expire(16);
        assert!(expired.open.is_empty() && expired.latest.is_empty());

        let withdraw = note(16, Kind::Note, "Land update: alpha#7 Land ask 10 withdrawn");
        apply(&mut fold, [withdraw], &controller(), &operator(), 0);
        assert!(fold.open.is_empty());
        fold.expire(16);
        assert!(fold.latest.is_empty());
    }

    #[test]
    fn closed_duplicate_groups_do_not_fill_the_operator_snapshot() {
        // Ten thousand origin records would exceed the state value limit.
        let group = [
            ask_note(1, A),
            ask_note(2, A),
            note(3, Kind::Note, "Land update: alpha#7 withdrawn"),
        ];
        let notes = (0..10_000).flat_map(|i| {
            group.clone().map(move |mut n| {
                n.seq += 3 * i;
                n
            })
        });
        let mut live = ask_note(4, B);
        live.seq = 30_001;
        let mut history = History {
            stream: "stream".into(),
            through: live.seq,
            ..History::default()
        };
        apply(
            &mut history.fold,
            notes.chain([live]),
            &controller(),
            &operator(),
            0,
        );
        history.fold.expire(1);
        let mut inbox = OperatorInbox {
            stream: history.stream.clone(),
            checked_at: DateTime::UNIX_EPOCH,
            ack_floor: 0,
            last_ack_at: None,
            open: Vec::new(),
            resolved: BTreeSet::new(),
            through: 0,
            unlisted: Origins::new(),
            replay_from: None,
        };
        history.checkpoint(&mut inbox);
        assert_eq!(inbox.unlisted.len(), 1);
        assert_eq!(inbox.unlisted[&30_001].head, B);
        assert!(serde_json::to_vec(&inbox).unwrap().len() < hgl_ai_bus::MAX_VALUE_BYTES);
    }

    #[test]
    fn moved_asks_leave_space_for_paging_and_replay_from_retained_notes() {
        let mut history = History {
            stream: "stream".into(),
            through: 12_002,
            ..History::default()
        };
        let moved = (1..=12_000).map(|i| {
            let mut n = note(1, Kind::Note, &format!("Land: alpha#{} head {A}", i + 10));
            n.note.issue = i + 10;
            n.seq = i;
            n
        });
        let mut current = ask_note(2, B);
        current.seq = history.through;
        let notes = moved.chain([current]);
        apply(
            &mut history.fold,
            notes.clone(),
            &controller(),
            &operator(),
            0,
        );
        let mut inbox: OperatorInbox = serde_json::from_value(serde_json::json!({
            "stream":"stream", "checked_at":DateTime::UNIX_EPOCH, "ack_floor":0,
            "open":[{"seq": history.through, "repo":"alpha", "pr":7, "head":B,
                "asked_at":"2026-12-06T00:00:02Z", "acknowledged":false, "alerted":false}]
        }))
        .unwrap();
        history.checkpoint(&mut inbox);
        let saved = serde_json::to_vec(&inbox).unwrap();
        assert!(saved.len() < hgl_ai_bus::MAX_VALUE_BYTES);
        let saved: OperatorInbox = serde_json::from_slice(&saved).unwrap();
        assert!(saved.replay_from.is_some());
        assert_eq!(saved.open[0].seq, history.through);
        let mut resumed = Fold::resume(&saved);
        apply(
            &mut resumed,
            notes,
            &controller(),
            &operator(),
            saved.covered(),
        );
        resumed.expire(1);
        assert_eq!(resumed.open, history.fold.open);
    }

    #[test]
    fn withdrawals_and_merges_clear_only_the_matching_head() {
        let mut old_withdrawal = note(
            2,
            Kind::Note,
            &format!("Land update: alpha#7 head {A}. Land ask 1 is withdrawn.\n"),
        );
        old_withdrawal.note.created_at = "20261206T000102Z".into();
        let asks = fold(
            vec![ask_note(1, B), old_withdrawal],
            &controller(),
            &operator(),
        );
        assert_eq!(asks.len(), 1, "an old head cannot withdraw its replacement");

        let mut withdrawal = note(
            3,
            Kind::Note,
            &format!("Land update: alpha#7 head {B}. Land ask 1 is withdrawn.\n"),
        );
        withdrawal.note.created_at = "20261206T000103Z".into();
        assert!(
            fold(
                vec![ask_note(1, B), withdrawal.clone()],
                &controller(),
                &operator(),
            )
            .is_empty()
        );
        assert_eq!(
            fold(vec![withdrawal, ask_note(4, B)], &controller(), &operator()).len(),
            1,
            "a later ask reopens a withdrawn request"
        );

        let mut merged = note(5, Kind::Landed, "Landed: alpha#7\n");
        merged.note.recipient = Seat::broadcast();
        merged.note.head = Some(B.into());
        merged.note.pr = Some(7);
        merged.note.base = Some(C.into());
        assert!(
            fold(
                vec![ask_note(1, B), merged.clone()],
                &controller(),
                &operator()
            )
            .is_empty()
        );
        merged.note.head = Some(A.into());
        assert_eq!(
            fold(vec![ask_note(1, B), merged], &controller(), &operator()).len(),
            1
        );

        let unrelated_sha = note(
            6,
            Kind::Note,
            &format!("Land update: alpha#7. Build {C} was superseded; Land ask is withdrawn.\n"),
        );
        assert!(
            fold(
                vec![ask_note(1, B), unrelated_sha],
                &controller(),
                &operator()
            )
            .is_empty(),
            "an unrelated SHA is not the withdrawal's head"
        );
    }

    #[test]
    fn a_delayed_withdrawal_cannot_clear_a_reissued_ask_at_the_same_head() {
        let withdraw = |seq, ask| {
            note(
                seq,
                Kind::Note,
                &format!("Land update: alpha#7 head ({A}). Land ask {ask} is withdrawn."),
            )
        };
        let mut notes = vec![
            ask_note(17, A),
            withdraw(18, 17),
            ask_note(19, A),
            withdraw(20, 17),
        ];
        let pending = fold(notes.clone(), &controller(), &operator());
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].seq, 19);
        notes.push(withdraw(21, 19));
        assert!(fold(notes, &controller(), &operator()).is_empty());
    }

    #[test]
    fn only_unambiguous_control_lines_withdraw_an_ask() {
        for (text, envelope) in [
            ("Land ask has not been withdrawn.".into(), None),
            ("Still waiting.\n> Land ask is withdrawn.".into(), None),
            ("Land ask is withdrawn?".into(), None),
            ("head invalid. Land ask is withdrawn.".into(), None),
            ("at invalid withdrawn".into(), Some(A)),
            ("head withdrawn".into(), None),
            (format!("head ({A}]. Land ask is withdrawn."), None),
            (format!("Build {C} was superseded; withdrawn."), None),
            ("Land ask 18446744073709551616 is withdrawn.".into(), None),
            ("withdrawn".into(), Some("invalid")),
            ("withdrawn".into(), Some(B)),
            (format!("head {B}. Land ask is withdrawn."), Some(A)),
            (format!("withdrawn at {B}"), None),
        ] {
            let mut update = note(2, Kind::Note, &format!("Land update: alpha#7 {text}"));
            update.note.head = envelope.map(str::to_owned);
            let asks = fold(vec![ask_note(1, A), update], &controller(), &operator());
            assert_eq!(asks.len(), 1, "{text}");
            assert_eq!(asks[0].seq, 1);
        }
        for text in [
            "withdrawn".into(),
            format!("head ({A}). Land ask is withdrawn."),
            format!("at [{A}], withdrawn"),
            format!("at {A}. Land ask is withdrawn."),
        ] {
            let update = note(2, Kind::Note, &format!("Land update: alpha#7 {text}"));
            assert!(fold(vec![ask_note(1, A), update], &controller(), &operator()).is_empty());
        }
    }

    #[test]
    fn forgejo_missing_prs_clear_and_errors_name_the_safe_pull_ref() {
        let not_found = Error::Response {
            what: "pull request".into(),
            msg: "HTTP 404 not found".into(),
        };
        assert!(missing(&not_found));
        assert!(missing(&Error::Command {
            args: "api repos/operator/alpha/pulls/13".into(),
            msg: "gh: Not Found (HTTP 404)".into(),
        }));
        assert!(!missing(&Error::Command {
            args: "api repos/operator/alpha/pulls/13".into(),
            msg: "gh: Server Error (HTTP 502)".into(),
        }));
        let ask = fold(vec![ask_note(1, A)], &controller(), &operator()).remove(0);
        let error = read_error(
            &ask,
            Error::Response {
                what: "pull request".into(),
                msg: "HTTP 502 with sensitive response text".into(),
            },
        );
        assert_eq!(error.to_string(), "reading alpha#7 for the open Land asks");
    }

    #[test]
    fn foreign_or_malformed_notes_cannot_change_the_queue() {
        let mut foreign = ask_note(2, B);
        foreign.note.sender = Seat::new("w1").unwrap();
        let mut mismatch = ask_note(3, B);
        mismatch.note.issue = 8;
        let mut foreign_withdrawal = note(4, Kind::Note, "Land update: alpha#7 withdrawn\n");
        foreign_withdrawal.note.sender = Seat::new("w1").unwrap();
        let asks = fold(
            vec![ask_note(1, A), foreign, mismatch, foreign_withdrawal],
            &controller(),
            &operator(),
        );
        assert_eq!(asks.len(), 1);
        assert_eq!(asks[0].head, A);
    }

    #[test]
    fn current_pr_must_be_open_at_the_asked_head() {
        let ask = ask_note(1, A);
        let ask = fold(vec![ask], &controller(), &operator()).remove(0);
        let mut pr = PullSource {
            number: 7,
            state: "open".into(),
            branch: "topic".into(),
            head: A.into(),
            head_repo: None,
        };
        assert!(current(&ask, &pr));
        pr.head = B.into();
        assert!(!current(&ask, &pr));
        pr.head = A.into();
        pr.state = "closed".into();
        assert!(!current(&ask, &pr));
    }

    #[test]
    fn status_flags_only_asks_strictly_older_than_thirty_minutes() {
        let now = parse_stamp("20261206T010000Z").unwrap();
        let mut asks = Vec::new();
        for (seq, asked_at) in [(1, "20261206T003000Z"), (2, "20261206T002959Z")] {
            let mut ask = ask_note(seq, A);
            ask.note.created_at = asked_at.into();
            asks.extend(fold(vec![ask], &controller(), &operator()));
        }
        let pending = at(asks, now);
        assert!(!pending[0].overdue);
        assert!(pending[1].overdue);
        let warning = status_warning(&pending).unwrap();
        assert!(warning.contains("alpha#7"));
        assert!(warning.contains("ask seq 2"));
        assert!(!warning.contains("ask seq 1"));
        assert!(pending[1].line().contains("age 30m"));
    }

    #[test]
    fn output_redacts_note_bodies() {
        let mut ask = ask_note(1, A);
        ask.note
            .body
            .push_str("token ghp_abcdefghijklmnopqrstuvwxyz1234567890\n");
        let pending = at(
            fold(vec![ask], &controller(), &operator()),
            parse_stamp("20261206T010000Z").unwrap(),
        );
        assert!(!pending[0].body.contains("ghp_"));
        assert!(!pending[0].line().contains("ghp_"));
    }
}
