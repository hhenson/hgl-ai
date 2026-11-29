//! The per-Ready ledger and immutable per-landing contributions to the counters.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use hgl_ai_bus::{Bus, BusError, StreamNote};
use hgl_ai_proto::precheck::{RuleCounters, valid_rule_id};
use hgl_ai_proto::{DisputeOutcome, Kind, Note, ReviewReceipt, Seat, SendbackClass};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::list;
use crate::exec::Gh;
use crate::lock::LandLock;
use crate::routing::{CheckRequest, routed_id};
use crate::{Result, Settings, bot, invalid};

mod report;
pub use report::report;

fn pull_id(full: &str, pr: u64) -> String {
    let hash = Sha256::digest(format!("{}#{pr}", full.to_ascii_lowercase()));
    hex::encode(&hash[..12])
}

fn judgement_prefix(full: &str, pr: u64) -> String {
    format!("precheck.model.{}.", pull_id(full, pr))
}

#[derive(Serialize, Deserialize)]
struct ModelIndex {
    request: CheckRequest,
    key: String,
    shadow: bool,
}

/// Index a run before starting it. An interrupted run leaves an entry the
/// report can skip until the existing model cache contains its result.
pub async fn index_judgement(
    bus: &Bus,
    full: &str,
    request: &CheckRequest,
    key: &str,
    shadow: bool,
) -> Result<()> {
    let suffix = key
        .strip_prefix("precheck.judgement.")
        .filter(|id| hgl_ai_proto::check_head(id).is_ok())
        .ok_or_else(|| invalid("invalid pre-check model record ID"))?;
    let hash = Sha256::digest(format!("{}.{suffix}", request.seq));
    let index_key = format!(
        "{}{}",
        judgement_prefix(full, request.pr),
        hex::encode(&hash[..12]),
    );
    if bus.state_get(&index_key).await?.is_none() {
        let index = ModelIndex {
            request: request.clone(),
            key: key.into(),
            shadow,
        };
        let value = serde_json::to_string(&index).expect("model index encodes");
        match bus.state_create(&index_key, &value).await {
            Ok(_) | Err(BusError::Conflict { .. }) => (),
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

fn ready_prefix(full: &str, pr: u64) -> String {
    format!("precheck.ready.{}.", pull_id(full, pr))
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Observation {
    request: CheckRequest,
    at: String,
    fired: BTreeSet<String>,
    pub(crate) known: BTreeSet<String>,
    pub(crate) sent: BTreeSet<String>,
    fixed: BTreeSet<String>,
    disputed: BTreeSet<String>,
    pub(crate) sendback: bool,
    #[serde(default)]
    expected: Option<Route>,
    delivered: Option<Delivery>,
}

#[derive(Serialize, Deserialize)]
struct Route {
    kind: Kind,
    sender: Seat,
    recipient: Seat,
    issue: u64,
}

#[derive(Serialize, Deserialize)]
struct Delivery {
    seq: u64,
    reviewer: Option<Seat>,
}

impl Observation {
    pub(crate) fn new(request: &CheckRequest, at: &str, fired: BTreeSet<String>) -> Self {
        Self {
            request: request.clone(),
            at: at.into(),
            fired,
            known: BTreeSet::new(),
            sent: BTreeSet::new(),
            fixed: BTreeSet::new(),
            disputed: BTreeSet::new(),
            sendback: false,
            expected: None,
            delivered: None,
        }
    }

    pub(crate) fn mark_disputed(&mut self, disputed: BTreeSet<String>) {
        self.fired.retain(|rule| !disputed.contains(rule));
        self.disputed = disputed;
    }

    pub(crate) fn mark_fixed(&mut self, rule: &str) {
        if !self.fired.contains(rule) {
            self.fixed.insert(rule.into());
        }
    }

    pub(crate) fn expect(&mut self, kind: Kind, sender: &Seat, recipient: &Seat, issue: u64) {
        self.expected = Some(Route {
            kind,
            sender: sender.clone(),
            recipient: recipient.clone(),
            issue,
        });
    }

    pub(crate) fn expect_note(&mut self, note: &Note) {
        self.expect(note.kind, &note.sender, &note.recipient, note.issue);
    }

    fn delivery(&self, sent: &StreamNote) -> Option<Delivery> {
        let expected = self.expected.as_ref()?;
        let note = &sent.note;
        (sent.seq > self.request.seq
            && note.repo.as_deref() == Some(self.request.repo.as_str())
            && note.head.as_deref() == Some(self.request.head.as_str())
            && note.kind == expected.kind
            && note.sender == expected.sender
            && note.recipient == expected.recipient
            && note.issue == expected.issue
            && if self.sendback {
                note.kind == Kind::Sendback && note.sendback_class == Some(SendbackClass::Precheck)
            } else {
                matches!(note.kind, Kind::Review | Kind::Ready) && note.sendback_class.is_none()
            })
        .then(|| Delivery {
            seq: sent.seq,
            reviewer: (note.kind == Kind::Review).then(|| note.recipient.clone()),
        })
    }
}

fn decode<T: serde::de::DeserializeOwned>(text: &str) -> Result<T> {
    serde_json::from_str(text).map_err(|_| invalid("invalid stored pre-check ledger data"))
}

pub(crate) async fn save(
    bus: &Bus,
    lock: &LandLock,
    full: &str,
    round: &Observation,
) -> Result<()> {
    let key = format!(
        "{}{}",
        ready_prefix(full, round.request.pr),
        round.request.seq
    );
    let (entry, revision) = bus.state_last(&key).await?;
    if let Some(entry) = entry
        && decode::<Observation>(&entry.value)?.delivered.is_some()
    {
        return Err(invalid("the pre-check observation was already delivered"));
    }
    lock.confirm("pre-check observation").await?;
    bus.state_replace(
        &key,
        &serde_json::to_string(round).expect("observation encodes"),
        revision,
    )
    .await?;
    Ok(())
}

pub(crate) async fn complete(
    bus: &Bus,
    lock: &LandLock,
    full: &str,
    pr: u64,
    seq: u64,
    sent: &StreamNote,
) -> Result<()> {
    let key = format!("{}{seq}", ready_prefix(full, pr));
    let Some(entry) = bus.state_get(&key).await? else {
        return Ok(());
    };
    let mut round: Observation = decode(&entry.value)?;
    if round.delivered.is_none()
        && let Some(delivered) = round.delivery(sent)
    {
        round.delivered = Some(delivered);
        lock.confirm("pre-check delivery record").await?;
        bus.state_update(
            &key,
            &serde_json::to_string(&round).expect("observation encodes"),
            entry.revision,
        )
        .await?;
    }
    Ok(())
}

async fn observations(
    bus: &Bus,
    full: &str,
    pr: u64,
    at: DateTime<Utc>,
) -> Result<Vec<Observation>> {
    let mut rounds = Vec::new();
    for key in bus.state_keys(&ready_prefix(full, pr)).await? {
        let Some(entry) = bus.state_get(&key).await? else {
            continue;
        };
        let mut round: Observation = decode(&entry.value)?;
        if hgl_ai_proto::parse_stamp(&round.at).is_none_or(|time| time > at) {
            continue;
        }
        if round.delivered.is_none()
            && let Some(sent) = bus
                .retained_note(None, round.request.seq + 1, &routed_id(round.request.seq))
                .await?
        {
            round.delivered = round.delivery(&sent);
        }
        if round.delivered.is_some() {
            rounds.push(round);
        }
    }
    rounds.sort_unstable_by_key(|round| round.request.seq);
    Ok(rounds)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Fixed,
    Upheld,
    FalsePositive,
}

#[derive(Debug)]
struct Fire {
    round: u64,
    rule: String,
    outcome: Option<Outcome>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct Shadow {
    runs: u64,
    completed: u64,
    tokens: u64,
    predictions: u64,
    bot_findings: u64,
    bot_catches: u64,
    reviewer_findings: u64,
    reviewer_catches: u64,
    unconfirmed: u64,
    false_positives: u64,
}

impl Shadow {
    fn add(&mut self, other: &Self) {
        self.runs += other.runs;
        self.completed += other.completed;
        self.tokens = self.tokens.saturating_add(other.tokens);
        self.predictions += other.predictions;
        self.bot_findings += other.bot_findings;
        self.bot_catches += other.bot_catches;
        self.reviewer_findings += other.reviewer_findings;
        self.reviewer_catches += other.reviewer_catches;
        self.unconfirmed += other.unconfirmed;
        self.false_positives += other.false_positives;
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Ledger {
    at: String,
    repo: String,
    pr: u64,
    pub(super) rounds: usize,
    #[serde(skip)]
    fires: Vec<Fire>,
    rules: BTreeMap<String, RuleOutcomes>,
    known: BTreeSet<String>,
    misses: BTreeMap<String, u64>,
    pub(crate) tokens: u64,
    shadow: BTreeMap<String, Shadow>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct RuleOutcomes {
    fires: u64,
    fixed: u64,
    upheld: u64,
    false_positives: u64,
}

impl Ledger {
    fn tally(&mut self) {
        for fire in self.fires.drain(..) {
            let count = self.rules.entry(fire.rule).or_default();
            count.fires += 1;
            match fire.outcome {
                Some(Outcome::Fixed) => count.fixed += 1,
                Some(Outcome::Upheld) => count.upheld += 1,
                Some(Outcome::FalsePositive) => count.false_positives += 1,
                None => (),
            }
        }
    }

    fn counts(&self, counts: &mut BTreeMap<String, RuleCounters>) {
        for (id, outcomes) in &self.rules {
            if valid_rule_id(id) {
                let count = counts.entry(id.clone()).or_default();
                count.fires += outcomes.fires;
                count.catches += outcomes.fixed + outcomes.upheld;
                count.false_positives += outcomes.false_positives;
            }
        }
        for (id, misses) in &self.misses {
            if valid_rule_id(id) {
                counts.entry(id.clone()).or_default().misses += misses;
            }
        }
    }
}

#[derive(Deserialize)]
struct ModelRun {
    head: String,
    main: String,
    ready_comment: u64,
    rules_version: u64,
    seat: Seat,
    model: String,
    status: String,
    findings: Vec<Prediction>,
    tokens: Option<Tokens>,
}

#[derive(Deserialize)]
struct Tokens {
    input: u64,
    output: u64,
}

#[derive(Deserialize)]
struct Prediction {
    rule: String,
    file: String,
    line: u64,
}

type Locations = BTreeSet<(String, u64)>;

async fn bot_locations(
    gh: &impl Gh,
    s: &Settings,
    full: &str,
    pr: u64,
    at: DateTime<Utc>,
) -> Result<BTreeMap<String, Locations>> {
    let mut found: BTreeMap<String, Locations> = BTreeMap::new();
    let path = format!("repos/{full}/pulls/{pr}/comments?per_page=100");
    for comment in list(gh, &path, "bot inline findings").await? {
        let text = |field| comment.get(field).and_then(Value::as_str);
        let number = |field| comment.get(field).and_then(Value::as_u64);
        if bot::is_bot(
            comment
                .pointer("/user/login")
                .and_then(Value::as_str)
                .unwrap_or(""),
            &s.review_bot,
        ) && text("created_at")
            .and_then(crate::table::parse_time)
            .is_some_and(|time| time <= at)
            && number("in_reply_to_id").is_none()
            && let (Some(head), Some(file), Some(line)) = (
                text("original_commit_id"),
                text("path"),
                number("original_line"),
            )
            && hgl_ai_proto::check_head(head).is_ok()
        {
            found
                .entry(head.into())
                .or_default()
                .insert((file.into(), line));
        }
    }
    Ok(found)
}

struct Receipts<'a> {
    entries: &'a [(u64, ReviewReceipt)],
}

impl Receipts<'_> {
    fn at<'a>(&'a self, round: &'a Observation) -> impl Iterator<Item = &'a ReviewReceipt> {
        self.entries.iter().filter_map(|(seq, receipt)| {
            (!round.sendback
                && round.delivered.as_ref().is_some_and(|delivery| {
                    *seq > delivery.seq
                        && delivery
                            .reviewer
                            .as_ref()
                            .is_none_or(|seat| seat == &receipt.reviewer)
                })
                && receipt.head == round.request.head
                && receipt.main == round.request.main)
                .then_some(receipt)
        })
    }

    fn rules(&self, round: &Observation) -> BTreeSet<String> {
        self.at(round)
            .flat_map(|receipt| &receipt.findings)
            .filter_map(|f| f.rule.as_ref())
            .filter(|id| round.known.contains(*id))
            .cloned()
            .collect()
    }
}

fn record_round(
    ledger: &mut Ledger,
    round: &Observation,
    receipts: &Receipts<'_>,
    open: &mut BTreeMap<String, usize>,
) {
    ledger.rounds += 1;
    ledger.known.extend(round.known.iter().cloned());
    for rule in &round.fixed {
        if let Some(index) = open.remove(rule) {
            ledger.fires[index].outcome = Some(Outcome::Fixed);
        }
    }
    let reviewer_findings = receipts.rules(round);
    for rule in round
        .fired
        .difference(&round.disputed)
        .filter(|id| valid_rule_id(id))
    {
        let index = ledger.fires.len();
        let sent = round.sent.contains(rule);
        ledger.fires.push(Fire {
            round: round.request.seq,
            rule: rule.clone(),
            outcome: (!sent && reviewer_findings.contains(rule)).then_some(Outcome::Upheld),
        });
        if sent {
            open.insert(rule.clone(), index);
        }
    }
    for rule in &round.disputed {
        let decision = receipts
            .at(round)
            .filter_map(|r| r.disputes.get(rule))
            .last();
        if let Some(outcome) = decision
            && let Some(index) = open.remove(rule)
        {
            ledger.fires[index].outcome = Some(match outcome {
                DisputeOutcome::Upheld => Outcome::Upheld,
                DisputeOutcome::FalsePositive => Outcome::FalsePositive,
            });
        }
    }
}

fn record_misses(ledger: &mut Ledger, rounds: &[Observation], receipts: &Receipts<'_>) {
    // Score stored model runs first so a fire recovered from an older Ready
    // record receives the same treatment as one observed during routing.
    let fired: BTreeSet<_> = ledger
        .fires
        .iter()
        .map(|fire| (fire.round, fire.rule.as_str()))
        .collect();
    let mut missed = BTreeSet::new();
    for round in rounds {
        let request = &round.request;
        for rule in receipts.rules(round) {
            if !round.disputed.contains(&rule) && !fired.contains(&(request.seq, rule.as_str())) {
                missed.insert((&request.head, &request.main, rule));
            }
        }
    }
    for (_, _, rule) in missed {
        *ledger.misses.entry(rule).or_default() += 1;
    }
}

fn score(
    ledger: &mut Ledger,
    round: &Observation,
    run: ModelRun,
    shadow: bool,
    locations: &BTreeMap<String, Locations>,
    receipts: &Receipts<'_>,
) {
    let tokens = run.tokens.map_or(0, |t| t.input.saturating_add(t.output));
    ledger.tokens = ledger.tokens.saturating_add(tokens);
    let model = if run.model.len() <= 100
        && run
            .model
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        && !crate::precheck::sensitive(&run.model)
        && crate::precheck::redact(&run.model) == run.model
    {
        format!("{} ({})", run.seat, run.model)
    } else {
        run.seat.to_string()
    };
    let mut reference = receipts.rules(round);
    let disputes: BTreeMap<_, _> = receipts
        .at(round)
        .flat_map(|r| r.disputes.iter())
        .filter(|(id, _)| round.disputed.contains(*id))
        .collect();
    reference.extend(
        disputes
            .iter()
            .filter(|(_, outcome)| ***outcome == DisputeOutcome::Upheld)
            .map(|(id, _)| (*id).clone()),
    );
    let false_positives: BTreeSet<_> = disputes
        .into_iter()
        .filter_map(|(id, outcome)| {
            (*outcome == DisputeOutcome::FalsePositive).then_some(id.as_str())
        })
        .collect();
    reference.retain(|id| !false_positives.contains(id.as_str()));
    let bot = locations.get(&run.head);
    let complete = run.status == "complete";
    let findings = if complete {
        run.findings.as_slice()
    } else {
        &[]
    };
    let predictions: BTreeSet<_> = findings
        .iter()
        .filter(|f| valid_rule_id(&f.rule))
        .map(|f| f.rule.as_str())
        .collect();
    let bot_hits: Locations = findings
        .iter()
        .filter_map(|f| {
            let location = (f.file.clone(), f.line);
            bot.is_some_and(|bot| bot.contains(&location))
                .then_some(location)
        })
        .collect();
    let mut confirmed = BTreeSet::new();
    for f in findings {
        if valid_rule_id(&f.rule)
            && !false_positives.contains(f.rule.as_str())
            && (reference.contains(&f.rule) || bot_hits.contains(&(f.file.clone(), f.line)))
        {
            confirmed.insert(f.rule.as_str());
        }
    }
    if shadow {
        ledger.shadow.entry(model).or_default().add(&Shadow {
            runs: 1,
            completed: u64::from(complete),
            tokens,
            predictions: predictions.len() as u64,
            bot_findings: bot.map_or(0, |found| found.len() as u64),
            bot_catches: bot_hits.len() as u64,
            reviewer_findings: reference.len() as u64,
            reviewer_catches: reference
                .iter()
                .filter(|id| predictions.contains(id.as_str()))
                .count() as u64,
            unconfirmed: predictions
                .difference(&confirmed)
                .filter(|rule| !false_positives.contains(*rule))
                .count() as u64,
            false_positives: predictions.intersection(&false_positives).count() as u64,
        });
        return;
    }
    for rule in predictions
        .into_iter()
        .filter(|rule| round.known.contains(*rule) && !round.disputed.contains(*rule))
    {
        let outcome = confirmed.contains(rule).then_some(Outcome::Upheld);
        if let Some(fire) = ledger
            .fires
            .iter_mut()
            .find(|f| f.round == round.request.seq && f.rule == rule)
        {
            if fire.outcome.is_none() && !round.sent.contains(rule) {
                fire.outcome = outcome;
            }
        } else {
            ledger.fires.push(Fire {
                round: round.request.seq,
                rule: rule.into(),
                outcome,
            });
        }
    }
}

pub(super) async fn landed(
    gh: &impl Gh,
    s: &Settings,
    bus: &Bus,
    lock: &LandLock,
    record: &super::LandingReview<'_>,
) -> Result<Option<Ledger>> {
    let super::LandingReview {
        repo,
        pr,
        merge,
        at,
        receipts,
    } = *record;
    let full = s.full(repo);
    let id = pull_id(&format!("{full}@{}", merge.merge()), pr);
    let key = format!("precheck.ledger.{id}");
    if let Some(entry) = bus.state_get(&key).await? {
        return decode(&entry.value).map(Some);
    }
    let rounds = observations(bus, &full, pr, at).await?;
    if rounds.is_empty() {
        return Ok(None);
    }
    let mut ledger = Ledger {
        at: hgl_ai_proto::utc_stamp(at),
        repo: repo.into(),
        pr,
        ..Ledger::default()
    };
    let receipts = Receipts { entries: receipts };
    let mut open = BTreeMap::new();
    for round in &rounds {
        record_round(&mut ledger, round, &receipts, &mut open);
    }
    let mut models = Vec::new();
    let mut seen = BTreeSet::new();
    for key in bus.state_keys(&judgement_prefix(&full, pr)).await? {
        let Some(entry) = bus.state_get(&key).await? else {
            continue;
        };
        let index: ModelIndex = decode(&entry.value)?;
        let Some(round) = rounds.iter().find(|r| r.request == index.request) else {
            continue;
        };
        if seen.insert(index.key.clone())
            && let Some(entry) = bus.state_get(&index.key).await?
            && entry.created <= at.timestamp()
        {
            let run: ModelRun = decode(&entry.value)?;
            let r = &round.request;
            if run.head == r.head
                && run.main == r.main
                && run.ready_comment == r.ready_comment
                && run.rules_version == r.rules_version
            {
                models.push((round, run, index.shadow));
            }
        }
    }
    let locations = if models
        .iter()
        .any(|(_, run, shadow)| *shadow || (run.status == "complete" && !run.findings.is_empty()))
    {
        bot_locations(gh, s, &full, pr, at).await?
    } else {
        BTreeMap::new()
    };
    for (round, run, shadow) in models {
        score(&mut ledger, round, run, shadow, &locations, &receipts);
    }
    record_misses(&mut ledger, &rounds, &receipts);
    ledger.tally();
    lock.confirm("pre-check landing record").await?;
    match bus
        .state_create(
            &key,
            &serde_json::to_string(&ledger).expect("ledger encodes"),
        )
        .await
    {
        Ok(_) => Ok(Some(ledger)),
        Err(BusError::Conflict { .. }) => {
            let entry = bus
                .state_get(&key)
                .await?
                .ok_or_else(|| invalid("pre-check ledger changed during write"))?;
            decode(&entry.value).map(Some)
        }
        Err(err) => Err(err.into()),
    }
}
