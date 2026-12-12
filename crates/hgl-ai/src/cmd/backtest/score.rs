//! Scores: each binding's answers against the corpus's reference, per role.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::sync::LazyLock;

use hgl_ai_proto::{Seat, TaskClass};
use regex::Regex;
use serde::Serialize;

use super::corpus::{Item, TriageItem, rank};
use super::fixed::Fixed;
use super::inbox::ControllerItem;
use super::replay::{Answer, Parsed};
use super::score_inbox::{self, ControllerScore};
use crate::cmd::precheck::judgement::RunStatus;

const CLASSES: [TaskClass; 3] = [TaskClass::Simple, TaskClass::Standard, TaskClass::Complex];

#[derive(Debug, Default, PartialEq, Serialize)]
pub(super) struct Scorecard {
    pub triage: Vec<TriageScore>,
    pub controller: Vec<ControllerScore>,
}

#[derive(Debug, PartialEq, Serialize)]
pub(super) struct TriageScore {
    pub binding: Seat,
    pub model: String,
    /// Items in the corpus, and those this binding has an answer for.
    pub items: usize,
    pub attempted: usize,
    pub complete: usize,
    pub invalid: usize,
    pub failed: usize,
    pub timed_out: usize,
    /// The answer's class equals triage's first class, or the final (ROLE-15) class.
    pub agree: usize,
    pub agree_final: usize,
    /// Rows: triage's class (simple, standard, complex); columns: the answer's, then none.
    pub confusion: [[usize; 4]; 3],
    pub median_ms: Option<u64>,
    pub p90_ms: Option<u64>,
    /// Facts in the answer that its input does not hold, and the answers with any.
    pub invented: usize,
    pub inventing_answers: usize,
}

/// Score every binding with answers. The last answer of a binding for an item counts.
pub(super) fn score(items: &[Item], answers: &[Answer], fixed: &Fixed) -> Scorecard {
    let triage: HashMap<&str, &TriageItem> = items
        .iter()
        .filter_map(|i| match i {
            Item::Triage(t) => Some((t.id.as_str(), t)),
            Item::Controller(_) => None,
        })
        .collect();
    let controller: Vec<&ControllerItem> = items
        .iter()
        .filter_map(|i| match i {
            Item::Controller(c) => Some(c),
            Item::Triage(_) => None,
        })
        .collect();
    let mut latest: BTreeMap<(&Seat, &str), &Answer> = BTreeMap::new();
    for a in answers {
        if triage.contains_key(a.item.as_str()) {
            latest.insert((&a.binding, a.item.as_str()), a);
        }
    }
    let mut by_binding: BTreeMap<&Seat, Vec<&Answer>> = BTreeMap::new();
    for ((binding, _), a) in latest {
        by_binding.entry(binding).or_default().push(a);
    }
    let triage_scores = by_binding
        .into_iter()
        .map(|(binding, answers)| {
            let mut s = TriageScore {
                binding: binding.clone(),
                model: answers.last().map(|a| a.model.clone()).unwrap_or_default(),
                items: triage.len(),
                attempted: answers.len(),
                complete: 0,
                invalid: 0,
                failed: 0,
                timed_out: 0,
                agree: 0,
                agree_final: 0,
                confusion: [[0; 4]; 3],
                median_ms: None,
                p90_ms: None,
                invented: 0,
                inventing_answers: 0,
            };
            let mut times = Vec::new();
            for a in answers {
                let item = triage[a.item.as_str()];
                times.push(a.duration_ms);
                match a.status {
                    RunStatus::Complete => s.complete += 1,
                    RunStatus::InvalidOutput | RunStatus::Stale => s.invalid += 1,
                    RunStatus::Failed => s.failed += 1,
                    RunStatus::TimedOut => s.timed_out += 1,
                }
                let class = match &a.answer {
                    Some(Parsed::Triage { class, .. }) if a.status == RunStatus::Complete => {
                        Some(*class)
                    }
                    _ => None,
                };
                let row = rank(item.reference.class) as usize;
                let col = class.map_or(3, |c| rank(c) as usize);
                s.confusion[row][col] += 1;
                s.agree += usize::from(class == Some(item.reference.class));
                s.agree_final += usize::from(class == Some(item.reference.final_class));
                if a.status == RunStatus::Complete || a.status == RunStatus::InvalidOutput {
                    let found = invented(&a.text, &input_text(item));
                    s.invented += found;
                    s.inventing_answers += usize::from(found > 0);
                }
            }
            times.sort_unstable();
            s.median_ms = percentile(&times, 50);
            s.p90_ms = percentile(&times, 90);
            s
        })
        .collect();
    Scorecard {
        triage: triage_scores,
        controller: score_inbox::score(&controller, answers, fixed),
    }
}

fn input_text(t: &TriageItem) -> String {
    format!(
        "{}#{} {} {} {}",
        t.input.repo,
        t.input.issue,
        t.input.title,
        t.input.body,
        t.input.author.as_deref().unwrap_or("")
    )
}

/// The nearest-rank percentile of sorted `values`.
pub(super) fn percentile(values: &[u64], p: usize) -> Option<u64> {
    if values.is_empty() {
        return None;
    }
    let rank = (p * values.len()).div_ceil(100).max(1);
    Some(values[rank - 1])
}

static SHA: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b[0-9a-f]{7,40}\b").expect("regex"));
static ISSUE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"#([0-9]+)\b").expect("regex"));
static FILE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b[A-Za-z0-9_.-]+(?:/[A-Za-z0-9_.-]+)+\.[A-Za-z0-9]{1,8}\b").expect("regex")
});

/// How many distinct facts `answer` names that `input` does not: commit SHAs (hex of 7 to
/// 40 digits with a letter and a digit), issue numbers (`#N`) and file paths (with a
/// directory and an extension). Seats are scored with the controller role, whose corpus
/// knows the fleet's seats.
pub(super) fn invented(answer: &str, input: &str) -> usize {
    let mut facts = std::collections::BTreeSet::new();
    for m in SHA.find_iter(answer) {
        let s = m.as_str();
        let hexy =
            s.bytes().any(|b| b.is_ascii_digit()) && s.bytes().any(|b| b.is_ascii_alphabetic());
        if hexy && !input.contains(s) {
            facts.insert(s.to_owned());
        }
    }
    let numbers: std::collections::BTreeSet<&str> = ISSUE
        .captures_iter(input)
        .filter_map(|c| c.get(1))
        .map(|m| m.as_str())
        .collect();
    for c in ISSUE.captures_iter(answer) {
        let n = c.get(1).expect("group").as_str();
        if !numbers.contains(n) && !input.contains(&format!("issues/{n}")) {
            facts.insert(format!("#{n}"));
        }
    }
    for m in FILE.find_iter(answer) {
        if !input.contains(m.as_str()) {
            facts.insert(m.as_str().to_owned());
        }
    }
    facts.len()
}

/// The scorecard as markdown, for docs/calibration.md.
pub(super) fn markdown(card: &Scorecard) -> String {
    let mut s = triage_markdown(card);
    s.push_str(&score_inbox::markdown(&card.controller));
    s
}

fn triage_markdown(card: &Scorecard) -> String {
    let mut s = String::new();
    if card.triage.is_empty() {
        return s;
    }
    s.push_str("### Triage\n\n");
    s.push_str(
        "| Binding | Model | Answered | Agree | Agree, final class | Invalid | Failed | \
         Timed out | Median s | p90 s | Invented facts |\n\
         | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |\n",
    );
    for t in &card.triage {
        let _ = writeln!(
            s,
            "| {} | {} | {} of {} | {} | {} | {} | {} | {} | {} | {} | {} in {} answers |",
            t.binding,
            t.model,
            t.attempted,
            t.items,
            share(t.agree, t.attempted),
            share(t.agree_final, t.attempted),
            t.invalid,
            t.failed,
            t.timed_out,
            seconds(t.median_ms),
            seconds(t.p90_ms),
            t.invented,
            t.inventing_answers,
        );
    }
    for t in &card.triage {
        let _ = write!(
            s,
            "\nClasses, {} (rows: triage; columns: the answer)\n\n\
             | | simple | standard | complex | none |\n| --- | --- | --- | --- | --- |\n",
            t.binding
        );
        for (class, row) in CLASSES.iter().zip(&t.confusion) {
            let _ = writeln!(
                s,
                "| {class} | {} | {} | {} | {} |",
                row[0], row[1], row[2], row[3]
            );
        }
    }
    s
}

pub(super) fn share(n: usize, of: usize) -> String {
    if of == 0 {
        return "—".into();
    }
    format!("{n} ({}%)", (n * 100 + of / 2) / of)
}

pub(super) fn seconds(ms: Option<u64>) -> String {
    ms.map_or("—".into(), |ms| format!("{:.0}", ms as f64 / 1000.0))
}
