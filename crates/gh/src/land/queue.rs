//! Open operator Land asks, folded from the retained notes and reconciled with the forge.

use std::collections::BTreeMap;
use std::sync::LazyLock;
use std::time::Duration;

use chrono::{DateTime, Utc};
use hgl_ai_bus::StreamNote;
use hgl_ai_proto::build::check_repo;
use hgl_ai_proto::{Kind, Note, Seat, check_head, parse_stamp, repo_key, utc_stamp};
use regex::Regex;
use serde::Serialize;

use super::forge::Forge;
use super::{Bus, Error, Guard, Result, Settings, forge, precheck, state};
use crate::forge::hold_active;

const PAGE: usize = 256;
pub const OVERDUE_AFTER: Duration = Duration::from_secs(30 * 60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LandAsk {
    pub(crate) owner: Option<Box<super::owner::Authority>>,
    /// Notes stream incarnation. Empty only for an unpublished or offline ask.
    pub stream: String,
    pub repo: String,
    pub pr: u64,
    pub head: String,
    pub seq: u64,
    pub asked_at: String,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PendingLandAsk {
    pub stream: String,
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
            "{}#{} at {} age {} (ask seq {}, stream {}): {}",
            self.repo,
            self.pr,
            self.head,
            format_age(self.age_seconds),
            self.seq,
            self.stream,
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
        owner: None,
        stream: String::new(),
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
    let mut open = BTreeMap::new();
    apply(&mut open, notes, controller, operator, "");
    sorted(open)
}

fn apply(
    open: &mut BTreeMap<(String, u64), LandAsk>,
    notes: impl IntoIterator<Item = StreamNote>,
    controller: &Seat,
    operator: &Seat,
    stream: &str,
) {
    for StreamNote { seq, note, .. } in notes {
        if let Some((repo, pr, head)) = landed(&note, controller) {
            if open
                .get(&(repo.clone(), pr))
                .is_some_and(|ask| ask.head.eq_ignore_ascii_case(head))
            {
                open.remove(&(repo, pr));
            }
            continue;
        }
        if let Some(update) = withdrawal(&note, controller, operator) {
            let key = (update.repo, update.pr);
            if open.get(&key).is_some_and(|ask| {
                update.seq.is_none_or(|seq| ask.seq == seq)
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
        new.stream = stream.into();
        new.seq = seq;
        match open.get_mut(&key(&new.repo, new.pr)) {
            Some(current) if current.head == new.head => {
                current.body = new.body;
            }
            _ => {
                open.insert(key(&new.repo, new.pr), new);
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
    let (stream, _) = bus.notes_tail().await?;
    let mut open = BTreeMap::new();
    read_into(bus, settings, &stream, &mut open, 1, u64::MAX).await?;
    Ok(sorted(open))
}

/// Repeated coordinator scans only read new pages. Replay if retention has
/// removed an original ask (a retained duplicate may now be the first ask).
#[derive(Default)]
pub(crate) struct History {
    stream: String,
    through: u64,
    open: BTreeMap<(String, u64), LandAsk>,
    #[cfg(all(test, feature = "integration-tests"))]
    pub(crate) before_read: Option<futures::future::BoxFuture<'static, ()>>,
}

/// One refreshed view of the open asks.
pub(crate) struct Refreshed {
    pub stream: String,
    pub first: u64,
    pub asks: Vec<LandAsk>,
    /// False if the broker reported unread notes after the last page.
    pub caught_up: bool,
}

#[cfg(all(test, feature = "integration-tests"))]
tokio::task_local! {
    pub(crate) static BEFORE_ASK_READ: std::cell::Cell<Option<futures::future::BoxFuture<'static, ()>>>;
}

impl History {
    /// Only the sole lander and its handover check include owner requests.
    /// Use the same Notes incarnation and upper bound as the ordinary fold.
    pub(super) async fn service_view(&mut self, bus: &Bus, s: &Settings) -> Result<Refreshed> {
        let mut view = self.refresh(bus, s).await?;
        let owner = super::owner::requests(bus, s, &view.stream, self.through).await?;
        view.asks.extend(owner);
        Ok(view)
    }

    pub(super) fn position(self) -> (String, u64) {
        (self.stream, self.through)
    }

    /// Recheck an already folded trigger without replaying the entire inbox
    /// under the landing lease. Include the original ask in the replay.
    pub(super) fn from_ask(stream: String, seq: u64) -> Self {
        Self {
            stream,
            through: seq.saturating_sub(1),
            #[cfg(all(test, feature = "integration-tests"))]
            before_read: BEFORE_ASK_READ
                .try_with(std::cell::Cell::take)
                .ok()
                .flatten(),
            ..Self::default()
        }
    }

    pub(crate) async fn refresh(&mut self, bus: &Bus, settings: &Settings) -> Result<Refreshed> {
        let (stream, first, last) = bus.notes_window().await?;
        if self.stream != stream || self.open.values().any(|ask| ask.seq < first) {
            self.open.clear();
            self.through = 0;
            self.stream = stream.clone();
        }
        let mut caught_up = true;
        if last > self.through {
            #[cfg(all(test, feature = "integration-tests"))]
            if let Some(hook) = self.before_read.take() {
                hook.await;
            }
            // Commit only a complete read. A failed read must not apply a partial withdrawal.
            let mut open = self.open.clone();
            let (through, tail) =
                read_into(bus, settings, &stream, &mut open, self.through + 1, last).await?;
            self.open = open;
            self.through = through;
            caught_up = through >= tail;
        }
        Ok(Refreshed {
            stream,
            first,
            asks: sorted(self.open.clone()),
            caught_up,
        })
    }
}

async fn read_into(
    bus: &Bus,
    settings: &Settings,
    stream: &str,
    open: &mut BTreeMap<(String, u64), LandAsk>,
    mut from: u64,
    through: u64,
) -> Result<(u64, u64)> {
    let operator = Seat::new("operator").expect("valid operator seat");
    let subjects = vec![operator.subject(), Seat::broadcast().subject()];
    let read_through = loop {
        let (page, last) = bus
            .read_subjects_page(subjects.clone(), from, PAGE, None)
            .await?;
        // The sampled tail bounds pagination. Keep controls that arrived
        // beyond it in the same page and advance past them exactly once.
        apply(open, page, &settings.controller, &operator, stream);
        match last {
            Some(last) if last >= from && last < through => from = last + 1,
            _ => break through.max(last.unwrap_or_default()),
        }
    };
    // Each page opens the stream by name. Never pair the projection with
    // sequences from another incarnation, even across an empty final page.
    let (current, tail) = bus.notes_tail().await?;
    if current != stream {
        return Err(Error::Invalid(
            "notes stream changed while reading Land asks".into(),
        ));
    }
    Ok((read_through, tail))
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
                stream: ask.stream,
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
                "{}#{} at {} ({}, ask seq {}, stream {})",
                ask.repo,
                ask.pr,
                super::short(&ask.head),
                format_age(ask.age_seconds),
                ask.seq,
                ask.stream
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
            http_status: Some(404),
        }));
        assert!(!missing(&Error::Command {
            args: "api repos/operator/alpha/pulls/13".into(),
            msg: "gh: Server Error (HTTP 502)".into(),
            http_status: Some(502),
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
