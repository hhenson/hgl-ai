//! Durable Ready screening. The routing lease covers the queue, each PR's two
//! sendback slots, and delivery. A slot is reserved before posting its comment.
use super::*;
use crate::bot::{BotState, BotView, Review};
use crate::gate;
use crate::precheck::{self, Rules};
use crate::review_record::precheck::{self as ledger, Observation};
use hgl_ai_proto::precheck::{Kind as RuleKind, Status};
use serde_json::Value;
use sha2::{Digest, Sha256};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CheckRequest {
    pub repo: String,
    pub pr: u64,
    pub head: String,
    pub main: String,
    pub rules_version: u64,
    pub ready_comment: u64,
    pub ready_digest: String,
    pub seq: u64,
}

pub enum JudgementResult {
    Pending,
    Finished(JudgementEvaluation),
}

#[derive(Default)]
pub struct JudgementEvaluation {
    /// Rules checked or excluded by the complete comparison for this Ready.
    pub checked_rules: BTreeSet<String>,
    pub findings: BTreeMap<String, String>,
    pub missing_round: bool,
}

/// The CLI supplies judgement evidence. The router owns all enforcement.
pub trait Judgement: Sync {
    fn enforces(&self) -> bool {
        true
    }
    fn check(
        &self,
        gh: &impl Gh,
        bus: &Bus,
        s: &Settings,
        request: CheckRequest,
    ) -> impl std::future::Future<Output = Result<JudgementResult>> + Send;
}

impl Judgement for () {
    fn enforces(&self) -> bool {
        false
    }
    async fn check(
        &self,
        _: &impl Gh,
        _: &Bus,
        _: &Settings,
        _: CheckRequest,
    ) -> Result<JudgementResult> {
        Ok(JudgementResult::Finished(Default::default()))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Finding {
    mechanical: bool,
    detail: String,
}

type Findings = BTreeMap<String, Finding>;

#[derive(Default)]
struct Assessment {
    fired: BTreeSet<String>,
    findings: Findings,
    checked: BTreeSet<String>,
    missing_judgement: bool,
}

#[derive(Serialize, Deserialize)]
struct Back {
    seq: u64,
    main: String,
    ready: String,
    #[serde(default)]
    rules_version: Option<u64>,
    #[serde(flatten)]
    state: FindingState,
    bot_findings: bool,
    posted: bool,
}

#[derive(Default, Serialize, Deserialize)]
struct Book {
    rounds: Vec<Back>,
    waiting_bot: Option<CheckRequest>,
    #[serde(default)]
    routed: Option<Routed>,
    #[serde(default)]
    pending_route: Option<Routed>,
}

#[derive(Serialize, Deserialize)]
struct Routed {
    seq: u64,
    state: FindingState,
}

impl Book {
    fn previous(&self) -> Option<&FindingState> {
        self.rounds
            .last()
            .map(|round| (round.seq, &round.state))
            .into_iter()
            .chain(self.routed.as_ref().map(|round| (round.seq, &round.state)))
            .max_by_key(|(seq, _)| *seq)
            .map(|(_, state)| state)
    }
}

fn key(repo: &str, pr: u64) -> String {
    let hash = Sha256::digest(format!("{repo}#{pr}"));
    format!("coord.precheck.{}", hex::encode(&hash[..20]))
}

fn marker(seq: u64) -> String {
    format!("<!-- hgl-ai precheck ready {seq} -->")
}

pub(super) fn is_precheck_comment(c: &Comment) -> bool {
    c.body
        .lines()
        .last()
        .and_then(|line| {
            line.strip_prefix("<!-- hgl-ai precheck ready ")?
                .strip_suffix(" -->")
        })
        .is_some_and(|seq| seq.parse::<u64>().is_ok())
}

async fn pages(gh: &impl Gh, path: &str) -> Result<Vec<Value>> {
    let raw =
        gh.read_bounded(path, true, 2 * 1024 * 1024)
            .await
            .map_err(crate::redacted_gh_error(
                "could not read bounded pre-check evidence",
            ))?;
    let mut items = Vec::new();
    let mut seen = false;
    for page in serde_json::Deserializer::from_str(&raw).into_iter::<Vec<Value>>() {
        items.extend(page.map_err(|_| invalid("invalid pre-check evidence"))?);
        seen = true;
    }
    if !seen {
        return Err(invalid("missing pre-check evidence"));
    }
    Ok(items)
}

struct Comments {
    entries: Vec<(u64, Comment)>,
}

impl Comments {
    async fn read(gh: &impl Gh, path: &str) -> Result<Self> {
        Self::read_filtered(gh, path, |_| true).await
    }

    async fn read_filtered(
        gh: &impl Gh,
        path: &str,
        keep: impl Fn(&Comment) -> bool + Send,
    ) -> Result<Self> {
        let mut entries = Vec::new();
        for v in pages(gh, &format!("{path}?per_page=100")).await? {
            let comment = Comment::from_rest(&v);
            if !keep(&comment) {
                continue;
            }
            let id = v["id"]
                .as_u64()
                .ok_or_else(|| invalid("missing comment id"))?;
            if comment.author.is_empty() || comment.created_at.is_empty() || !v["body"].is_string()
            {
                return Err(invalid("incomplete pre-check comment"));
            }
            entries.push((id, comment));
        }
        entries.sort_by(|(a, x), (b, y)| (&x.created_at, a).cmp(&(&y.created_at, b)));
        Ok(Self { entries })
    }

    fn posted(&self, authors: &[String], seq: u64) -> bool {
        let marker = marker(seq);
        self.entries.iter().any(|(_, c)| {
            bot::is_note_author(&c.author, authors)
                && c.body.lines().last() == Some(marker.as_str())
        })
    }

    // After POST the matching marker clears Ready. Ignore only our own comment
    // when recovering, so a later Ready or withdrawal still invalidates the action.
    fn ready(&self, authors: &[String], head: &str, seq: u64) -> Option<(u64, &Comment)> {
        let marker = marker(seq);
        let mut ready = None;
        for (id, c) in &self.entries {
            if !bot::is_note_author(&c.author, authors)
                || c.body.lines().last() == Some(marker.as_str())
            {
                continue;
            }
            let Some((kind, sha)) = c
                .body
                .lines()
                .next()
                .and_then(|l| bot::note_header(l.trim()))
            else {
                continue;
            };
            let at_head = sha.is_some_and(|sha| {
                head.get(..sha.len())
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(sha))
            });
            match kind {
                NoteState::Ready if at_head => ready = Some((*id, c)),
                NoteState::Approved if at_head || sha.is_none() => (),
                _ => ready = None,
            }
        }
        ready
    }
    fn snapshot<'a>(&'a self, s: &Settings, head: &str, seq: u64) -> (u64, &'a str) {
        self.ready(&s.note_authors, head, seq)
            .map_or((0, ""), |(id, c)| (id, c.body.as_str()))
    }

    fn withdrawn(&self, s: &Settings, seq: u64, created_at: &str) -> bool {
        let source_at = hgl_ai_proto::parse_stamp(created_at);
        self.entries
            .iter()
            .rev()
            .filter(|(_, c)| {
                bot::is_note_author(&c.author, &s.note_authors)
                    && c.body.lines().last() != Some(marker(seq).as_str())
            })
            .find_map(|(_, c)| Some((c, bot::note_header(c.body.lines().next()?.trim())?.0)))
            .is_some_and(|(c, kind)| {
                matches!(
                    kind,
                    NoteState::Sendback | NoteState::Blocked | NoteState::Landed
                ) && crate::table::parse_time(&c.created_at)
                    .zip(source_at)
                    .is_some_and(|(cleared, created)| cleared >= created)
            })
    }
}

/// Only a standing Ready by a configured GitHub author can trigger a focused
/// merge review. Reuse the same ordering and withdrawal checks as pre-checks.
pub(super) async fn merge_ready_mirrored(
    gh: &impl Gh,
    settings: &Settings,
    repo: &str,
    pr: u64,
    head: &str,
) -> Result<bool> {
    let path = format!("repos/{}/issues/{pr}/comments", settings.full(repo));
    let comments = Comments::read_filtered(gh, &path, |comment| {
        bot::is_note_author(&comment.author, &settings.note_authors)
    })
    .await?;
    Ok(comments.ready(&settings.note_authors, head, 0).is_some())
}

pub fn ready_digest(id: u64, body: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(id.to_be_bytes());
    hash.update(body.as_bytes());
    hex::encode(hash.finalize())
}

fn safe_detail(s: &str) -> String {
    if s.len() > 512
        || precheck::sensitive(s)
        || s.chars().any(char::is_control)
        || precheck::redact(s) != s
    {
        return "[see the finding in the trusted source]".into();
    }
    s.chars()
        .map(|c| {
            if c.is_alphanumeric() || " .,:/-()".contains(c) {
                c
            } else {
                ' '
            }
        })
        .collect()
}

#[derive(Default, Serialize, Deserialize)]
struct FindingState {
    findings: Findings,
    #[serde(default)]
    carried: Findings,
    disputes: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
enum RuleResult {
    Fired,
    Clear,
    Unknown,
    Off,
}

#[derive(Clone, Copy)]
enum Answer<'a> {
    Fixed,
    Disputed(&'a str),
    Unanswered,
}

#[derive(Debug, PartialEq, Eq)]
enum Transition<'a> {
    List,
    Ask,
    Carry,
    Fixed,
    Dispute(&'a str),
    Drop,
}

fn transition<'a>(result: RuleResult, answer: Answer<'a>, listed: bool) -> Transition<'a> {
    match (result, answer, listed) {
        (RuleResult::Off, _, _) => Transition::Drop,
        (_, Answer::Disputed(reason), _) => Transition::Dispute(reason),
        (RuleResult::Fired, _, _) => Transition::List,
        (RuleResult::Clear, Answer::Fixed, _) | (RuleResult::Clear, Answer::Unanswered, false) => {
            Transition::Fixed
        }
        (_, Answer::Unanswered, true) => Transition::Ask,
        (RuleResult::Unknown, _, _) => Transition::Carry,
    }
}

fn answer<'a>(ready: &'a str, id: &str, mechanical: bool) -> Answer<'a> {
    ready
        .lines()
        .find_map(|line| {
            let tail = line.trim().trim_start_matches("- ").strip_prefix(id)?;
            let answer = tail
                .strip_prefix(':')
                .or_else(|| tail.strip_prefix(' '))?
                .trim();
            if answer
                .strip_prefix("fixed in ")
                .is_some_and(|sha| hgl_ai_proto::check_head(sha.trim()).is_ok())
            {
                return Some(Answer::Fixed);
            }
            let reason = answer.strip_prefix("disputed:")?.trim();
            (!mechanical && !reason.is_empty()).then_some(Answer::Disputed(reason))
        })
        .unwrap_or(Answer::Unanswered)
}

impl FindingState {
    fn update(
        previous: Option<&Self>,
        ready: &str,
        assessment: Assessment,
        active: impl Fn(&str, bool) -> bool,
        observation: &mut Observation,
    ) -> Self {
        let mut state = Self {
            findings: assessment.findings,
            ..Self::default()
        };
        let Some(previous) = previous else {
            return state;
        };
        state.disputes.clone_from(&previous.disputes);
        for (listed, prior) in [(true, &previous.findings), (false, &previous.carried)] {
            for (id, finding) in prior {
                let result = if !active(id, finding.mechanical) {
                    RuleResult::Off
                } else if assessment.fired.contains(id) {
                    RuleResult::Fired
                } else if assessment.checked.contains(id) {
                    RuleResult::Clear
                } else {
                    RuleResult::Unknown
                };
                match transition(result, answer(ready, id, finding.mechanical), listed) {
                    Transition::List | Transition::Drop => (),
                    Transition::Ask => {
                        state.findings.insert(
                            id.clone(),
                            Finding {
                                mechanical: finding.mechanical,
                                detail: if finding.mechanical {
                                    "Answer with fixed in <full SHA>."
                                } else {
                                    "Answer with fixed in <full SHA> or disputed: <reason>."
                                }
                                .into(),
                            },
                        );
                    }
                    Transition::Carry => {
                        state.carried.insert(id.clone(), finding.clone());
                    }
                    Transition::Fixed => observation.mark_fixed(id),
                    Transition::Dispute(reason) => {
                        state
                            .disputes
                            .push(format!("{id} disputed: {}", safe_detail(reason)));
                    }
                }
            }
        }
        let disputed = state
            .disputes
            .iter()
            .filter_map(|line| line.split_once(" disputed: ").map(|(id, _)| id.to_owned()))
            .collect::<BTreeSet<_>>();
        for id in &disputed {
            state.findings.remove(id);
            state.carried.remove(id);
        }
        observation.mark_disputed(disputed);
        state
    }

    fn after_review(mut self, previous: Option<&Self>) -> Self {
        // A review note can show outstanding findings without creating a sendback
        // comment that the author must answer.
        let (listed, mut unlisted): (Findings, Findings) = std::mem::take(&mut self.findings)
            .into_iter()
            .partition(|(id, _)| previous.is_some_and(|prior| prior.findings.contains_key(id)));
        self.findings = listed;
        self.carried.append(&mut unlisted);
        self
    }

    fn append_review_details(&self, body: &mut String) {
        if !self.disputes.is_empty() {
            body.push_str("\nDisputed pre-check findings:\n");
            for dispute in &self.disputes {
                body.push_str(&format!("{dispute}\n"));
            }
        }
        if !self.findings.is_empty() {
            body.push_str("\nPre-check sendback limit reached. Outstanding findings:\n");
            for (rule, finding) in &self.findings {
                body.push_str(&format!("- {rule}: {}\n", finding.detail));
            }
        }
    }
}

struct Job<'a, G> {
    gh: &'a G,
    s: &'a Settings,
    bus: &'a Bus,
    lease: &'a LandLock,
    item: &'a StreamNote,
    repo: &'a str,
    pr: u64,
    head: &'a str,
}

impl<G: Gh> Job<'_, G> {
    fn rule_status<'a>(&self, rules: &'a Rules, id: &str, mechanical: bool) -> Option<&'a Status> {
        rules
            .rules
            .iter()
            .find(|r| {
                r.id == id
                    && matches!(r.kind, RuleKind::Mechanical) == mechanical
                    && r.applies_to_repo(self.repo, &self.s.full(self.repo))
            })
            .map(|r| &r.status)
    }

    fn active(&self, rules: &Rules, id: &str, mechanical: bool) -> bool {
        matches!(
            self.rule_status(rules, id, mechanical),
            Some(Status::Active)
        )
    }

    async fn owner(&self) -> Result<Option<(u64, String)>> {
        let pull = gate::fetch_pr(self.gh, self.s, self.repo, self.pr)
            .await
            .map_err(crate::redacted_gh_error("could not recheck pre-check PR"))?;
        if pull.state != "open"
            || pull.merged
            || pull.draft
            || pull.head != self.head
            || pull.base != "main"
            || !pull.head_is_on(&self.s.full(self.repo))
            || hgl_ai_proto::check_branch(&pull.branch).is_err()
        {
            return Ok(None);
        }
        let trees = self.bus.trees().await?;
        let issue = state::pr_task(&trees, self.repo, &pull.branch, self.pr);
        let owner = state::current_implementor(&trees, self.repo, issue);
        Ok(owner
            .filter(|t| {
                t.seat == self.item.note.sender && [self.pr, issue].contains(&self.item.note.issue)
            })
            .map(|_| (issue, pull.branch)))
    }

    async fn main(&self) -> Result<String> {
        let main = gate::main_head(self.gh, self.s, self.repo)
            .await
            .map_err(crate::redacted_gh_error("could not recheck pre-check main"))?;
        hgl_ai_proto::check_head(&main).map_err(|_| invalid("invalid pre-check main"))?;
        Ok(main)
    }

    async fn save(&self, book: &Book, revision: &mut u64) -> Result<()> {
        self.lease.confirm("pre-check sendback record").await?;
        *revision = self
            .bus
            .state_update(
                &key(&self.s.full(self.repo), self.pr),
                &serde_json::to_string(book).expect("pre-check book encodes"),
                *revision,
            )
            .await?;
        Ok(())
    }

    async fn advance(
        &self,
        infos: &[PrInfo],
        evaluator: &impl Judgement,
        digest: &mut Option<String>,
    ) -> Result<bool> {
        let Self {
            gh,
            s,
            bus,
            lease,
            item,
            repo,
            pr,
            head,
        } = *self;
        let seq = item.seq;
        let task = TaskKey {
            repo: repo.into(),
            issue: pr,
        };
        let handoff = |reason| ReadyHandoff::without_history(pr, reason);
        if let Some(sent) = bus.retained_note(None, seq + 1, &routed_id(seq)).await? {
            let n = &sent.note;
            let ours = n.sender == s.coord_seat
                && n.repo.as_deref() == Some(repo)
                && n.head.as_deref() == Some(head)
                && ((n.kind == Kind::Review && n.issue == pr)
                    || (n.kind == Kind::Sendback
                        && n.recipient == item.note.sender
                        && n.sendback_class.is_some()));
            let forwarded = n == &forward(&s.controller, item);
            let observed = ledger::complete(bus, lease, &s.full(repo), pr, seq, &sent).await?;
            let escalation = ReadyHandoff::from_header(n, pr);
            let escalated = escalation
                .as_ref()
                .is_some_and(|h| n == &forward_ready(&s.controller, item, Some(h)));
            if ours || forwarded || observed || escalated {
                if let Some(h) = &escalation {
                    *digest = ready_forward_line(n, Some(h));
                }
                return Ok(true);
            }
            return Err(invalid("pre-check delivery ID belongs to a different note"));
        }
        if !automatic(s, repo) {
            return self
                .finish_handoff(handoff(ReadyReason::NoAutomaticRoute), digest)
                .await;
        }
        if self.owner().await?.is_none() {
            return Ok(true);
        }
        let path = format!("repos/{}/issues/{pr}/comments", s.full(repo));
        let comments = Comments::read(gh, &path).await?;
        let (mut book, mut revision) = match bus.state_get(&key(&s.full(repo), pr)).await? {
            Some(e) => (
                serde_json::from_str::<Book>(&e.value)
                    .map_err(|_| invalid("invalid pre-check sendback record"))?,
                e.revision,
            ),
            None => (Book::default(), 0),
        };
        // A lost POST response is resolved before charging or freeing its slot.
        if let Some(last) = book.rounds.last_mut()
            && !last.posted
        {
            if comments.posted(&s.note_authors, last.seq) {
                last.posted = true;
                self.save(&book, &mut revision).await?;
            } else {
                book.rounds.pop();
                self.save(&book, &mut revision).await?;
            }
        }
        let full = s.full(repo);
        if book
            .pending_route
            .as_ref()
            .is_some_and(|route| route.seq < seq)
        {
            let pending = book.pending_route.take().expect("earlier pending route");
            if ledger::was_delivered(bus, &full, pr, pending.seq).await?
                && book
                    .routed
                    .as_ref()
                    .is_none_or(|route| route.seq < pending.seq)
            {
                book.routed = Some(pending);
            }
        }
        let (id, ready) = comments.snapshot(s, head, seq);
        if id == 0 && comments.withdrawn(s, seq, &item.note.created_at) {
            return Ok(true);
        }
        if let Some((_, c)) = comments.ready(&s.note_authors, head, seq) {
            let signers = bot::ready_signers(std::slice::from_ref(c));
            if !signers.is_empty() && !signers.iter().any(|seat| seat == item.note.sender.as_str())
            {
                return Ok(true);
            }
        }
        if infos.iter().any(|p| {
            p.row.repo == repo
                && p.row.number == pr
                && p.row.head == head
                && !p.row.draft
                && p.base == "main"
                && p.risk_high
        }) {
            let facts = Facts::load(bus, s, infos).await?;
            let empty = PullHistory::default();
            let past = facts.history.pulls.get(&task).unwrap_or(&empty);
            return self
                .finish_handoff(past.handoff(pr, head, ReadyReason::RiskHigh), digest)
                .await;
        }
        let stamp = ready_digest(id, ready);
        let main = self.main().await?;
        let rules = precheck::Rules::optional(bus).await?;
        let version = rules.as_ref().map_or(0, |r| r.revision);
        if let Some(last) = book.rounds.last()
            && last.seq == seq
        {
            if last.main == main
                && last.ready == stamp
                && last.rules_version.is_none_or(|saved| saved == version)
            {
                return self.sendback(&path, &mut book, &mut revision).await;
            }
            // The posted comment used an older snapshot. Its slot stays charged,
            // but the current Ready still needs an explicit recipient.
            if self.owner().await?.is_some() {
                return self
                    .finish_handoff(handoff(ReadyReason::PrecheckSnapshotChanged), digest)
                    .await;
            }
            return Ok(true);
        }
        let request = CheckRequest {
            repo: repo.into(),
            pr,
            head: head.into(),
            main: main.clone(),
            rules_version: version,
            ready_comment: id,
            ready_digest: stamp.clone(),
            seq,
        };
        if book.waiting_bot.as_ref().is_some_and(|waiting| {
            waiting.seq == seq
                && id != 0
                && waiting.ready_comment != 0
                && waiting.ready_comment != id
        }) {
            return Ok(true);
        }
        let may_wait = !bot_expired(&item.note, s.precheck_bot_wait, chrono::Utc::now());
        if may_wait
            && book.waiting_bot.as_ref() == Some(&request)
            && matches!(
                self.bot_state(&comments).await?,
                BotState::Running | BotState::Requested | BotState::None
            )
        {
            return Ok(false);
        }
        let Some(assessment) = self
            .assess(rules.as_ref(), &request, evaluator, book.rounds.len() >= 2)
            .await?
        else {
            return Ok(false);
        };
        let mut observation =
            Observation::new(&request, &item.note.created_at, assessment.fired.clone());
        let mut enabled = BTreeSet::new();
        if let Some(rules) = &rules {
            for rule in rules
                .rules
                .iter()
                .filter(|r| r.applies_to_repo(repo, &full))
            {
                observation.known.insert(rule.id.clone());
                if !matches!(rule.status, Status::Retired)
                    && (matches!(rule.kind, RuleKind::Mechanical) || evaluator.enforces())
                {
                    enabled.insert(rule.id.clone());
                }
            }
        }
        observation.checked = Some(assessment.checked.intersection(&enabled).cloned().collect());
        observation.enabled = Some(enabled);
        let judgement_note = assessment
            .missing_judgement
            .then_some("Judgement round missing.\n");
        let previous = book.previous();
        let state = FindingState::update(
            previous,
            ready,
            assessment,
            |id, mechanical| {
                rules
                    .as_ref()
                    .is_some_and(|r| self.active(r, id, mechanical))
                    && (mechanical || evaluator.enforces())
            },
            &mut observation,
        );
        observation.outstanding = Some(
            state
                .findings
                .keys()
                .chain(state.carried.keys())
                .cloned()
                .collect(),
        );
        let immediate = state.findings.values().any(|f| f.mechanical) && book.rounds.len() < 2;
        let latest = Comments::read(gh, &path).await?;
        let (latest_id, latest_body) = latest.snapshot(s, head, seq);
        if ready_digest(latest_id, latest_body) != stamp
            || latest.withdrawn(s, seq, &item.note.created_at)
        {
            return Ok(false);
        }
        let mut bot_findings = immediate
            && latest.entries.iter().any(|(_, c)| {
                bot::is_bot(&c.author, &s.review_bot)
                    && bot::state_records(&c.body).iter().any(|r| {
                        r.commit_sha.as_deref() == Some(head) && r.has_any_findings == Some(true)
                    })
            });
        let mut bot_note = None;
        if !immediate {
            let bot = self.bot_state(&latest).await?;
            match bot {
                BotState::Clean => (),
                BotState::Findings => bot_findings = true,
                BotState::Limit => bot_note = Some("Bot round missing (quota limit)."),
                _ if bot_expired(&item.note, s.precheck_bot_wait, chrono::Utc::now()) => {
                    bot_note = Some("Bot round missing or pending.")
                }
                _ => {
                    book.waiting_bot = Some(request);
                    self.save(&book, &mut revision).await?;
                    return Ok(false);
                }
            }
        }
        if self.main().await? != main {
            return Ok(false);
        }
        let Some((issue, _)) = self.owner().await? else {
            return Ok(false);
        };
        if self.rules_version().await? != version {
            return Ok(false);
        }
        let facts = Facts::load(bus, s, infos).await?;
        if (!state.findings.is_empty() || bot_findings) && book.rounds.len() < 2 {
            observation.sendback = true;
            observation.sent = state.findings.keys().cloned().collect();
            observation.expect(Kind::Sendback, &s.coord_seat, &item.note.sender, issue);
            ledger::save(bus, lease, &s.full(repo), &observation).await?;
            book.rounds.push(Back {
                seq,
                main,
                ready: stamp,
                rules_version: Some(version),
                state,
                bot_findings,
                posted: false,
            });
            self.save(&book, &mut revision).await?;
            return self.sendback(&path, &mut book, &mut revision).await;
        }
        let action = facts.plan(gh, &item.note).await?;
        if matches!(action, Action::AlreadyRouted) {
            return Ok(true);
        }
        if matches!(action, Action::Forward { .. })
            && infos
                .iter()
                .any(|i| i.row.repo == repo && i.row.number == pr && i.row.head == head)
        {
            let route = match action {
                Action::Forward {
                    ready: Some(route), ..
                } if route.pr == pr => route,
                _ => handoff(ReadyReason::NoAutomaticRoute),
            };
            let mut note = forward_ready(&s.controller, item, Some(&route));
            let original_len = note.body.len();
            note.body.push_str(judgement_note.unwrap_or_default());
            state.append_review_details(&mut note.body);
            if check_note(&note).is_err() {
                note.body.truncate(original_len);
            }
            observation.expect_note(&note);
            ledger::save(bus, lease, &s.full(repo), &observation).await?;
            book.pending_route = Some(Routed {
                seq,
                state: state.after_review(previous),
            });
            self.save(&book, &mut revision).await?;
            if !self.still_current(&path, &request).await? {
                return Ok(false);
            }
            let line = ready_forward_line(&note, Some(&route));
            self.deliver_observed(note).await?;
            *digest = line;
            return Ok(true);
        }
        if let Action::MergeReview {
            pr: planned, to, ..
        } = &action
        {
            if *planned != pr {
                return self
                    .finish_handoff(handoff(ReadyReason::NoAutomaticRoute), digest)
                    .await;
            }
            let mut details = String::new();
            if let Some(status) = bot_note {
                details.push_str(status);
                details.push('\n');
            }
            details.push_str(judgement_note.unwrap_or_default());
            if bot_findings {
                details.push_str("Outstanding bot findings on the PR review threads.\n");
            }
            state.append_review_details(&mut details);
            observation.expect(Kind::Review, &s.coord_seat, to, pr);
            ledger::save(bus, lease, &s.full(repo), &observation).await?;
            book.pending_route = Some(Routed {
                seq,
                state: state.after_review(previous),
            });
            self.save(&book, &mut revision).await?;
            if !self.still_current(&path, &request).await? {
                return Ok(false);
            }
            let pending = Pending::new(item, action);
            let (line, sent) =
                execute_merge_review(gh, s, bus, lease, item, &pending, &details, infos).await?;
            if let Some(sent) = sent {
                ledger::complete(bus, lease, &s.full(repo), pr, seq, &sent).await?;
            }
            *digest = line;
            return Ok(true);
        }
        if !matches!(action, Action::Review { pr: planned, .. } if planned == pr) {
            return self
                .finish_handoff(handoff(ReadyReason::NoAutomaticRoute), digest)
                .await;
        }
        let url = format!("https://github.com/{}/pull/{pr}", s.full(repo));
        let mut note = review_note(&action, &item.note, &url);
        let body = &mut note.body;
        if let Some(status) = bot_note {
            body.push_str(status);
            body.push('\n');
        }
        body.push_str(judgement_note.unwrap_or_default());
        if bot_findings {
            body.push_str("Outstanding bot findings on the PR review threads.\n");
        }
        state.append_review_details(body);
        observation.expect_note(&note);
        ledger::save(bus, lease, &s.full(repo), &observation).await?;
        book.pending_route = Some(Routed {
            seq,
            state: state.after_review(previous),
        });
        self.save(&book, &mut revision).await?;
        if !self.still_current(&path, &request).await? {
            return Ok(false);
        }
        self.deliver_observed(note).await?;
        Ok(true)
    }

    async fn finish_handoff(
        &self,
        handoff: ReadyHandoff,
        digest: &mut Option<String>,
    ) -> Result<bool> {
        let note = forward_ready(&self.s.controller, self.item, Some(&handoff));
        let line = ready_forward_line(&note, Some(&handoff));
        super::record_handoff(self.bus, self.lease, self.s, self.item, &handoff, &note).await?;
        deliver(self.bus, self.lease, self.item.seq, None, note).await?;
        *digest = line;
        Ok(true)
    }

    async fn still_current(&self, path: &str, request: &CheckRequest) -> Result<bool> {
        let comments = Comments::read(self.gh, path).await?;
        let (id, body) = comments.snapshot(self.s, self.head, request.seq);
        Ok(ready_digest(id, body) == request.ready_digest
            && !comments.withdrawn(self.s, request.seq, &self.item.note.created_at)
            && self.main().await? == request.main
            && self.rules_version().await? == request.rules_version
            && self.owner().await?.is_some())
    }

    async fn rules_version(&self) -> Result<u64> {
        Ok(self
            .bus
            .precheck_rules_get()
            .await?
            .map_or(0, |(_, revision)| revision))
    }

    async fn assess(
        &self,
        rules: Option<&Rules>,
        request: &CheckRequest,
        evaluator: &impl Judgement,
        capped: bool,
    ) -> Result<Option<Assessment>> {
        let mut assessment = Assessment::default();
        if let Some(rules) = rules {
            let mechanical = precheck::evaluate_rules(
                self.gh, self.s, self.bus, self.repo, self.pr, self.head, rules,
            )
            .await?;
            if mechanical.main != request.main {
                return Ok(None);
            }
            let full = self.s.full(self.repo);
            assessment.checked.extend(
                rules
                    .rules
                    .iter()
                    .filter(|rule| rules.enabled(&rule.id, self.repo, &full))
                    .map(|rule| rule.id.clone()),
            );
            for f in mechanical.findings {
                assessment.fired.insert(f.rule.into());
                if self.active(rules, f.rule, true) {
                    assessment.findings.insert(
                        f.rule.into(),
                        Finding {
                            mechanical: true,
                            detail: f.why.into(),
                        },
                    );
                }
            }
            if assessment.findings.is_empty() || capped {
                match evaluator
                    .check(self.gh, self.bus, self.s, request.clone())
                    .await?
                {
                    JudgementResult::Pending => return Ok(None),
                    JudgementResult::Finished(judged) if evaluator.enforces() => {
                        assessment.missing_judgement = judged.missing_round;
                        assessment.checked.extend(judged.checked_rules);
                        for (rule, detail) in judged.findings {
                            let Some(status @ (Status::Active | Status::Trial)) =
                                self.rule_status(rules, &rule, false)
                            else {
                                continue;
                            };
                            assessment.fired.insert(rule.clone());
                            if matches!(status, Status::Active) {
                                assessment.findings.insert(
                                    rule,
                                    Finding {
                                        mechanical: false,
                                        detail: safe_detail(&detail),
                                    },
                                );
                            }
                        }
                    }
                    JudgementResult::Finished(_) => (),
                }
            }
        }
        Ok(Some(assessment))
    }

    async fn bot_state(&self, comments: &Comments) -> Result<BotState> {
        let reviews = pages(
            self.gh,
            &format!(
                "repos/{}/pulls/{}/reviews?per_page=100",
                self.s.full(self.repo),
                self.pr
            ),
        )
        .await?;
        let bot = BotView {
            comments: comments
                .entries
                .iter()
                .filter(|(_, c)| bot::is_bot(&c.author, &self.s.review_bot))
                .map(|(_, c)| c.clone())
                .collect(),
            reviews: reviews
                .iter()
                .map(Review::from_rest)
                .filter(|r| bot::is_bot(&r.author, &self.s.review_bot))
                .collect(),
        };
        Ok(bot.state_at(self.head))
    }

    async fn sendback(&self, path: &str, book: &mut Book, revision: &mut u64) -> Result<bool> {
        let last = book.rounds.last().expect("reserved sendback");
        let comments = Comments::read(self.gh, path).await?;
        let (id, body) = comments.snapshot(self.s, self.head, last.seq);
        if ready_digest(id, body) != last.ready
            || comments.withdrawn(self.s, last.seq, &self.item.note.created_at)
            || self.main().await? != last.main
            || (last.rules_version.is_some()
                && last.rules_version != Some(self.rules_version().await?))
        {
            return Ok(false);
        }
        let Some((issue, branch)) = self.owner().await? else {
            return Ok(true);
        };
        let mut body = format!(
            "Pre-check findings at {}. Answer each rule in the next Ready.\n",
            self.head
        );
        for (rule, f) in &last.state.findings {
            let answer = if f.mechanical {
                "fixed in <full 40-character SHA>"
            } else {
                "fixed in <full 40-character SHA> or disputed: <reason>"
            };
            body.push_str(&format!("- {rule}: {} ({answer})\n", f.detail));
        }
        if last.bot_findings {
            body.push_str("Address the bot findings in the PR review threads.\n");
        }
        let body = verdict::with_first_line(
            &body,
            self.s.coord_seat.as_str(),
            Kind::Sendback,
            self.repo,
            self.pr,
            self.head,
        );
        let mut note = routed_note(
            &self.item.note.sender,
            &self.item.note,
            Kind::Sendback,
            issue,
            body,
        );
        if !precheck::sensitive(&branch) && precheck::redact(&branch) == branch {
            note.branch = Some(branch.clone());
        }
        note.sendback_class = Some(hgl_ai_proto::SendbackClass::Precheck);
        check_note(&note)?;
        super::record_note(
            self.bus,
            self.lease,
            self.s,
            self.item,
            self.pr,
            &note,
            "precheck-sendback",
        )
        .await?;
        if !last.posted {
            if !comments.posted(&self.s.note_authors, last.seq) {
                self.lease.confirm("pre-check comment").await?;
                let posted = format!("{}{}", note.body, marker(last.seq));
                exec::write_json(self.gh, "POST", path, &serde_json::json!({"body":posted}))
                    .await
                    .map_err(crate::redacted_gh_error(
                        "could not confirm pre-check comment",
                    ))?;
            }
            book.rounds.last_mut().unwrap().posted = true;
            self.save(book, revision).await?;
        }
        let delivered = book.rounds.last().unwrap();
        let current = Comments::read(self.gh, path).await?;
        let (id, body) = current.snapshot(self.s, self.head, delivered.seq);
        if current.withdrawn(self.s, delivered.seq, &self.item.note.created_at)
            || self.owner().await? != Some((issue, branch))
        {
            return Ok(true);
        }
        if ready_digest(id, body) != delivered.ready
            || self.main().await? != delivered.main
            || (delivered.rules_version.is_some()
                && delivered.rules_version != Some(self.rules_version().await?))
        {
            return Ok(false);
        }
        // This is a new event. The Ready may have been sent before its GitHub mirror.
        note.created_at = hgl_ai_proto::utc_now_stamp();
        self.deliver_observed(note).await?;
        Ok(true)
    }

    async fn deliver_observed(&self, note: Note) -> Result<()> {
        let seq = self.item.seq;
        let id = routed_id(seq);
        let rule = match note.kind {
            Kind::Sendback => "precheck-sendback",
            Kind::Review => "ready-review",
            _ => "ready-escalation",
        };
        if let Some(handoff) = super::ReadyHandoff::from_header(&note, self.pr) {
            super::record_handoff(self.bus, self.lease, self.s, self.item, &handoff, &note).await?;
        } else {
            super::record_note(
                self.bus, self.lease, self.s, self.item, self.pr, &note, rule,
            )
            .await?;
        }
        self.lease.confirm("routing").await?;
        let ack = self.bus.send_with_id(&note, &id).await?;
        let sent = if ack.duplicate {
            // The publish acknowledgement alone does not identify which note won.
            self.bus
                .retained_note(Some(&note.recipient), seq + 1, &id)
                .await?
                .filter(|item| item.note == note && item.seq == ack.seq)
                .ok_or_else(|| invalid("pre-check delivery ID belongs to a different note"))?
        } else {
            StreamNote { seq: ack.seq, note }
        };
        ledger::complete(
            self.bus,
            self.lease,
            &self.s.full(self.repo),
            self.pr,
            seq,
            &sent,
        )
        .await
        .map(|_| ())
    }
}

pub(super) fn bot_expired(
    note: &Note,
    wait: std::time::Duration,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    hgl_ai_proto::parse_stamp(&note.created_at)
        .is_some_and(|at| (now - at).to_std().is_ok_and(|age| age >= wait))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn drain(
    gh: &impl Gh,
    s: &Settings,
    bus: &Bus,
    infos: &[PrInfo],
    lease: &LandLock,
    judgement: &impl Judgement,
    c: &mut Checkpoint,
    revision: &mut u64,
) -> Result<()> {
    let mut error = None;
    let mut failed_prs = BTreeSet::new();
    for (seq, pr) in c.waiting.clone() {
        let (notes, _) = bus
            .read_page(std::slice::from_ref(&s.coord_seat), seq, 1)
            .await?;
        if let Some(item) = notes.first().filter(|item| item.seq == seq)
            && let (Some(repo), Some(head)) = (item.note.repo.as_deref(), item.note.head.as_deref())
        {
            if failed_prs.contains(&(repo.to_owned(), pr)) {
                continue;
            }
            let job = Job {
                gh,
                s,
                bus,
                lease,
                item,
                repo,
                pr,
                head,
            };
            let mut line = None;
            match job.advance(infos, judgement, &mut line).await {
                Ok(true) => (),
                Ok(false) => continue,
                Err(e) if stop_round(&e) => return Err(e),
                Err(e) => {
                    failed_prs.insert((repo.to_owned(), pr));
                    error = Some(e);
                    continue;
                }
            }
            if line.is_some() {
                c.checked_digest = Some(seq);
                c.add_line(line);
            }
        }
        c.waiting.remove(&seq);
        c.save(bus, lease, revision).await?;
        if c.digest.len() == ROUND_NOTES {
            c.flush(bus, s, lease, revision, false).await?;
        }
    }
    c.flush(bus, s, lease, revision, false).await?;
    error.map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn checklist_and_short_sha_do_not_mask_a_full_fix_answer() {
        let body = format!(
            "- PC-1 Stale head — tested\n- PC-1 fixed in abc12345\n- PC-1 fixed in {}",
            "a".repeat(40)
        );
        assert!(matches!(answer(&body, "PC-1", true), Answer::Fixed));
        assert!(matches!(
            answer("PC-1 disputed: explanation", "PC-1", true),
            Answer::Unanswered
        ));
    }

    #[test]
    fn open_listed_finding_state_table() {
        use Answer::{Fixed, Unanswered};
        use RuleResult::{Clear, Fired, Off, Unknown};
        use Transition::{Ask, Carry, Dispute, Drop, List};
        let disputed = Answer::Disputed("evidence");
        for (result, with_fix, with_dispute, no_answer) in [
            (Fired, List, Dispute("evidence"), List),
            (Clear, Transition::Fixed, Dispute("evidence"), Ask),
            (Unknown, Carry, Dispute("evidence"), Ask), // mechanical skip
            (Unknown, Carry, Dispute("evidence"), Ask), // fail open
            (Off, Drop, Drop, Drop),
        ] {
            assert_eq!(transition(result, Fixed, true), with_fix);
            assert_eq!(transition(result, disputed, true), with_dispute);
            assert_eq!(transition(result, Unanswered, true), no_answer);
        }
    }

    #[test]
    fn carried_finding_needs_no_answer_until_a_check_fires_again() {
        assert_eq!(
            transition(RuleResult::Unknown, Answer::Unanswered, false),
            Transition::Carry
        );
        assert_eq!(
            transition(RuleResult::Clear, Answer::Unanswered, false),
            Transition::Fixed
        );
        assert_eq!(
            transition(RuleResult::Fired, Answer::Unanswered, false),
            Transition::List
        );
    }

    #[test]
    fn dispute_and_model_details_are_bounded_single_line_and_redacted() {
        for text in [
            format!("password={}", "x".repeat(20)),
            format!("S{}{}", "U", "A".repeat(56)),
            format!("/{}/{}/data", "home", "alice"),
            "x".repeat(513),
            "first\nsecond".into(),
        ] {
            assert!(!safe_detail(&text).contains(&text));
        }
        assert_eq!(safe_detail("@fleet <tag>"), " fleet  tag ");
    }
}
