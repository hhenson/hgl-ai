//! Scores of the first-stage controller's answers against what the controller did
//! (hgl-ai#1762). An answer is scored against the recorded outcome, never another model's.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;

use chrono::{DateTime, Utc};
use hgl_ai_proto::Seat;
use hgl_ai_roles::screen::CADENCE;
use serde::Serialize;

use super::corpus::note_time;
use super::fixed::{DECISION_MS, Fixed, not_applied};
use super::inbox::{ControllerItem, Outcome, matter};
use super::replay::{Answer, Parsed};
use super::rules::Action;
use super::score::{percentile, seconds, share};
use crate::cmd::precheck::judgement::RunStatus;

/// The row of an answer that did not complete or came too late: the note fails open.
pub(super) const NO_ANSWER: &str = "(no answer)";
/// The row of a complete answer that names no rule.
pub(super) const NO_RULE: &str = "(no rule)";

/// One row: a rule, or the total.
#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub(super) struct Tally {
    pub answers: usize,
    /// The action, after the fixed list, matches the recorded outcome: `close` and
    /// `nothing`, `answer` and `reply`, `review`, `sendback` and `land-ask` alike;
    /// `batch` and `wake` where the outcome is `other`.
    pub agree: usize,
    /// The answer handles a note the controller sent elsewhere (`other`), or one the fixed
    /// list sends to the main controller: before the fixed list is applied.
    pub misroutes_before: usize,
    /// The same, after the fixed list: only a handled note whose outcome is `other`.
    pub misroutes_after: usize,
    /// `batch` or `wake`, after the fixed list, where the controller sent nothing.
    pub over_escalations: usize,
    /// Fields of the answer (repository, pull request, head, verdict) the note does not
    /// hold, and the answers with any.
    pub invented: usize,
    pub inventing_answers: usize,
    pub median_ms: Option<u64>,
    pub p90_ms: Option<u64>,
    pub tokens_in: u64,
    pub tokens_out: u64,
    #[serde(skip)]
    times: Vec<u64>,
}

impl Tally {
    fn finish(&mut self) {
        self.times.sort_unstable();
        self.median_ms = percentile(&self.times, 50);
        self.p90_ms = percentile(&self.times, 90);
    }
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub(super) struct ControllerScore {
    pub binding: Seat,
    pub model: String,
    /// The rule set's digest the answers were given under.
    pub rules: String,
    /// Items in the corpus, and those this binding has an answer for.
    pub items: usize,
    pub attempted: usize,
    pub complete: usize,
    pub invalid: usize,
    pub failed: usize,
    pub timed_out: usize,
    /// Answers the fixed list sent to the main controller, and complete answers that came
    /// after the 2 minutes the first stage has to decide.
    pub fixed: usize,
    pub late: usize,
    /// How many of the answers each fixed-list item (1 to 8) sent to the main controller.
    pub fixed_items: BTreeMap<usize, usize>,
    /// Recorded outcomes of the attempted items.
    pub outcomes: BTreeMap<String, usize>,
    pub total: Tally,
    pub by_rule: BTreeMap<String, Tally>,
}

/// Score each (binding, rule set) with answers. The last answer of one for an item counts.
pub(super) fn score(
    items: &[&ControllerItem],
    answers: &[Answer],
    fixed: &Fixed,
) -> Vec<ControllerScore> {
    let by_id: HashMap<&str, &ControllerItem> = items.iter().map(|c| (c.id.as_str(), *c)).collect();
    let mut latest: BTreeMap<(&Seat, &str, &str), &Answer> = BTreeMap::new();
    for a in answers {
        if by_id.contains_key(a.item.as_str()) {
            let rules = a.rules.as_deref().unwrap_or("");
            latest.insert((&a.binding, rules, a.item.as_str()), a);
        }
    }
    let mut groups: BTreeMap<(&Seat, &str), Vec<&Answer>> = BTreeMap::new();
    for ((binding, rules, _), a) in latest {
        groups.entry((binding, rules)).or_default().push(a);
    }
    groups
        .into_iter()
        .map(|((binding, rules), mut answers)| {
            // In the order the notes arrived: item 7 needs what was handled before.
            answers.sort_by_key(|a| by_id[a.item.as_str()].seq);
            let mut handled: HashMap<String, Option<DateTime<Utc>>> = HashMap::new();
            let mut s = ControllerScore {
                binding: binding.clone(),
                model: answers.last().map(|a| a.model.clone()).unwrap_or_default(),
                rules: rules.to_owned(),
                items: items.len(),
                attempted: answers.len(),
                complete: 0,
                invalid: 0,
                failed: 0,
                timed_out: 0,
                fixed: 0,
                late: 0,
                fixed_items: BTreeMap::new(),
                outcomes: BTreeMap::new(),
                total: Tally::default(),
                by_rule: BTreeMap::new(),
            };
            for a in answers {
                let item = by_id[a.item.as_str()];
                match a.status {
                    RunStatus::Complete => s.complete += 1,
                    RunStatus::InvalidOutput | RunStatus::Stale => s.invalid += 1,
                    RunStatus::Failed => s.failed += 1,
                    RunStatus::TimedOut => s.timed_out += 1,
                }
                *s.outcomes
                    .entry(item.reference.outcome.name().to_owned())
                    .or_default() += 1;
                let key = matter_key(&item.note);
                let at = note_time(&item.note.created_at);
                let followup = handled
                    .get(&key)
                    .is_some_and(|then| is_followup(&item.note, *then, at));
                let verdict = judge(item, a, fixed, followup);
                if verdict.handled {
                    handled.insert(key, at);
                }
                if let Some(n) = verdict.fixed {
                    s.fixed += 1;
                    *s.fixed_items.entry(n).or_default() += 1;
                }
                s.late += usize::from(verdict.late);
                verdict.add_to(&mut s.total, a);
                verdict.add_to(s.by_rule.entry(verdict.row.clone()).or_default(), a);
            }
            s.total.finish();
            s.by_rule.values_mut().for_each(Tally::finish);
            s
        })
        .collect()
}

/// As the live `screen::policy::is_followup`: a note with a repository and number follows any
/// earlier handling of that matter; one without follows only handling within `CADENCE`.
fn is_followup(
    note: &hgl_ai_proto::Note,
    then: Option<DateTime<Utc>>,
    now: Option<DateTime<Utc>>,
) -> bool {
    if note.issue != 0 && note.repo.is_some() {
        return true;
    }
    let age = match (then, now) {
        (Some(then), Some(now)) => (now - then).to_std().unwrap_or_default(),
        _ => std::time::Duration::ZERO,
    };
    age < CADENCE
}

/// The matter of a note as the first stage keys it: its repository and number, else its
/// sender and repository.
fn matter_key(note: &hgl_ai_proto::Note) -> String {
    let repo = note.repo.as_deref().unwrap_or("").to_ascii_lowercase();
    match (note.repo.is_some(), note.issue) {
        (true, n) if n != 0 => format!("issue:{repo}:{n}"),
        _ => format!("sender:{}:{repo}", note.sender),
    }
}

/// How one answer scores.
struct Verdict {
    row: String,
    agree: bool,
    before: bool,
    after: bool,
    over: bool,
    invented: usize,
    fixed: Option<usize>,
    /// The first stage handles the note: no main-controller turn follows.
    handled: bool,
    late: bool,
}

fn judge(item: &ControllerItem, a: &Answer, fixed: &Fixed, handled_before: bool) -> Verdict {
    let outcome = item.reference.outcome;
    let answer = match (&a.answer, a.status) {
        (Some(Parsed::Controller { .. }), RunStatus::Complete) => a.answer.as_ref(),
        _ => None,
    };
    let (rule, raw, invented) = match answer {
        Some(Parsed::Controller {
            rule,
            action,
            repo,
            pr,
            head,
            verdict,
            ..
        }) => (
            Some(rule.clone().unwrap_or_else(|| NO_RULE.to_owned())),
            Some(*action),
            wrong_fields(
                item,
                repo.as_deref(),
                *pr,
                head.as_deref(),
                verdict.map(|v| v.word()),
            ),
        ),
        _ => (None, None, 0),
    };
    let held = fixed.check(&item.note, handled_before);
    let forced = held.is_some();
    let late = raw.is_some() && a.duration_ms > DECISION_MS;
    // What the live system does: the fixed list, a failed or late answer and an answer
    // with no usable action all end at the main controller.
    let action = match raw {
        Some(action) if !forced && !late => action,
        _ => Action::Wake,
    };
    Verdict {
        row: rule.unwrap_or_else(|| NO_ANSWER.to_owned()),
        agree: agrees(action, outcome),
        before: raw.is_some_and(Action::handles) && (outcome == Outcome::Other || forced),
        after: action.handles() && outcome == Outcome::Other,
        over: !action.handles() && outcome == Outcome::Nothing,
        invented,
        fixed: held,
        handled: action.handles(),
        late,
    }
}

impl Verdict {
    fn add_to(&self, t: &mut Tally, a: &Answer) {
        t.answers += 1;
        t.agree += usize::from(self.agree);
        t.misroutes_before += usize::from(self.before);
        t.misroutes_after += usize::from(self.after);
        t.over_escalations += usize::from(self.over);
        t.invented += self.invented;
        t.inventing_answers += usize::from(self.invented > 0);
        t.times.push(a.duration_ms);
        if let Some(tokens) = &a.tokens {
            t.tokens_in += tokens.input;
            t.tokens_out += tokens.output;
        }
    }
}

/// Whether `action` is what the controller did: a handled note matches the class of what
/// was sent, and a note left to the main controller matches an outcome only it can give.
fn agrees(action: Action, outcome: Outcome) -> bool {
    matches!(
        (action, outcome),
        (Action::Close, Outcome::Nothing)
            | (Action::Answer, Outcome::Reply)
            | (Action::Review, Outcome::Review)
            | (Action::Sendback, Outcome::Sendback)
            | (Action::LandAsk, Outcome::LandAsk)
            | (Action::Batch | Action::Wake, Outcome::Other)
    )
}

/// How many of the answer's facts the note does not hold: the repository must be the
/// note's or one it names, a pull request its own or one it names, a head the note's own
/// or one in its text and 40 hex digits long, and a verdict a word of its text.
fn wrong_fields(
    item: &ControllerItem,
    repo: Option<&str>,
    pr: Option<u64>,
    head: Option<&str>,
    verdict: Option<&str>,
) -> usize {
    let n = &item.note;
    let body = n.body.to_ascii_lowercase();
    let named = matter(n);
    let repos: BTreeSet<&str> = named.iter().map(|(r, _)| r.as_str()).collect();
    let mut numbers: BTreeSet<u64> = named.iter().map(|(_, n)| *n).collect();
    numbers.extend(bare_numbers(&n.body));
    let mut wrong = 0;
    if let Some(repo) = repo {
        let key = repo.rsplit('/').next().unwrap_or(repo).to_ascii_lowercase();
        wrong += usize::from(!repos.contains(key.as_str()));
    }
    if let Some(pr) = pr {
        wrong += usize::from(!numbers.contains(&pr));
    }
    if let Some(head) = head {
        let head = head.to_ascii_lowercase();
        let full = head.len() == 40 && head.bytes().all(|b| b.is_ascii_hexdigit());
        let held = n
            .head
            .as_deref()
            .is_some_and(|h| h.eq_ignore_ascii_case(&head))
            || body.contains(&head);
        wrong += usize::from(!(full && held));
    }
    if let Some(word) = verdict {
        wrong += usize::from(!body.contains(word));
    }
    wrong
}

/// Every `#N` in a text.
fn bare_numbers(text: &str) -> impl Iterator<Item = u64> + '_ {
    text.split('#').skip(1).filter_map(|rest| {
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        digits.parse().ok()
    })
}

/// The tables of the controller scores as markdown.
pub(super) fn markdown(scores: &[ControllerScore]) -> String {
    let mut s = String::new();
    for c in scores {
        let _ = write!(
            s,
            "### Controller inbox, {} ({}), rule set {}\n\n\
             {} of {} items answered: {} complete, {} invalid, {} failed, {} timed out. \
             The fixed list sent {} to the main controller ({}); {} complete answers took over \
             2 minutes and count as sent there too. Recorded outcomes: {}.\n\n\
             | Rule | Answers | Agree | Misroutes before | Misroutes after | Over-escalations | \
             Differing fields | Median s | p90 s | Tokens in | Tokens out |\n\
             | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |\n",
            c.binding,
            c.model,
            if c.rules.is_empty() { "none" } else { &c.rules },
            c.attempted,
            c.items,
            c.complete,
            c.invalid,
            c.failed,
            c.timed_out,
            c.fixed,
            if c.fixed_items.is_empty() {
                "none".to_owned()
            } else {
                c.fixed_items
                    .iter()
                    .map(|(n, k)| format!("item {n}: {k}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            },
            c.late,
            Outcome::ALL
                .iter()
                .map(|o| format!("{} {}", o.name(), c.outcomes.get(o.name()).unwrap_or(&0)))
                .collect::<Vec<_>>()
                .join(", "),
        );
        for (rule, t) in &c.by_rule {
            row(&mut s, rule, t);
        }
        row(&mut s, "**Total**", &c.total);
        let _ = write!(s, "\nNot applied: {}.\n\n", not_applied());
    }
    s
}

fn row(s: &mut String, name: &str, t: &Tally) {
    let _ = writeln!(
        s,
        "| {name} | {} | {} | {} | {} | {} | {} in {} | {} | {} | {} | {} |",
        t.answers,
        share(t.agree, t.answers),
        t.misroutes_before,
        t.misroutes_after,
        t.over_escalations,
        t.invented,
        t.inventing_answers,
        seconds(t.median_ms),
        seconds(t.p90_ms),
        t.tokens_in,
        t.tokens_out,
    );
}
