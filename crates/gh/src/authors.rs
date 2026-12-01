//! Append-only per-pull-request authorship ledgers for ROLE-11.

use std::collections::{BTreeMap, BTreeSet};

use hgl_ai_bus::{Bus, BusError};
use hgl_ai_proto::{Family, Note, TreeRecord};

use crate::table::PrInfo;
use crate::{Result, invalid};

const PREFIX: &str = "authors.";
const RECORD_ATTEMPTS: usize = 200;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Ledger {
    pub tasks: BTreeSet<u64>,
    pub families: BTreeSet<Family>,
    family_details: BTreeMap<Family, (String, String)>,
}

impl Ledger {
    fn parse(text: &str) -> Option<Self> {
        if text.is_empty() {
            return None;
        }
        let mut ledger = Self::default();
        for line in text.lines() {
            let fields = line.split_whitespace().collect::<Vec<_>>();
            match fields.as_slice() {
                ["task", issue] => {
                    let issue = issue.parse().ok()?;
                    if issue == 0 {
                        return None;
                    }
                    ledger.tasks.insert(issue);
                }
                ["family", family] | ["family", family, _, _] => {
                    let family = family.parse().ok()?;
                    if fields.len() == 4 && !ledger.families.contains(&family) {
                        ledger
                            .family_details
                            .insert(family, (fields[2].to_string(), fields[3].to_string()));
                    }
                    ledger.families.insert(family);
                }
                _ => return None,
            }
        }
        Some(ledger)
    }

    fn render(&self) -> String {
        let mut lines = self
            .tasks
            .iter()
            .map(|issue| format!("task {issue}"))
            .chain(self.families.iter().map(|family| {
                self.family_details.get(family).map_or_else(
                    || format!("family {family}"),
                    |(seat, model)| format!("family {family} {seat} {model}"),
                )
            }))
            .collect::<Vec<_>>();
        lines.sort();
        lines.join("\n") + if lines.is_empty() { "" } else { "\n" }
    }
}

pub(crate) fn key(repo: &str, pr: u64) -> String {
    format!("{PREFIX}{repo}.{pr}")
}

pub(crate) async fn read(bus: &Bus, repo: &str, pr: u64) -> Result<Ledger> {
    let key = key(repo, pr);
    match bus.state_get(&key).await? {
        Some(entry) => Ledger::parse(&entry.value)
            .ok_or_else(|| invalid(format!("{key}: malformed author ledger"))),
        None => Ok(Ledger::default()),
    }
}

/// Union facts into a ledger, retrying compare-and-set conflicts. No other operation writes it.
pub(crate) async fn record(
    bus: &Bus,
    repo: &str,
    pr: u64,
    tasks: impl IntoIterator<Item = u64>,
    families: impl IntoIterator<Item = Family>,
) -> Result<()> {
    let tasks = tasks.into_iter().collect::<BTreeSet<_>>();
    let families = families.into_iter().collect::<BTreeSet<_>>();
    let key = key(repo, pr);
    for _ in 0..RECORD_ATTEMPTS {
        let (mut ledger, revision) = match bus.state_get(&key).await? {
            Some(entry) => (
                Ledger::parse(&entry.value)
                    .ok_or_else(|| invalid(format!("{key}: malformed author ledger")))?,
                entry.revision,
            ),
            None => (Ledger::default(), 0),
        };
        let before = ledger.clone();
        ledger.tasks.extend(tasks.iter().copied());
        ledger.families.extend(families.iter().copied());
        if ledger == before {
            return Ok(());
        }
        match bus.state_update(&key, &ledger.render(), revision).await {
            Ok(_) => return Ok(()),
            Err(BusError::Conflict { .. }) => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Err(invalid(format!(
        "{key}: author ledger kept changing while recording its union"
    )))
}

/// Record every fact visible for each open pull request in one coordinator round.
pub(crate) async fn record_round(bus: &Bus, infos: &[PrInfo], trees: &[TreeRecord]) -> Result<()> {
    for info in infos {
        let repo = info.row.repo.as_str();
        let pr = info.row.number;
        let ledger = read(bus, repo, pr).await?;
        let mut tasks = ledger.tasks;
        let mut families = ledger.families;
        families.extend(info.ready_families.iter().copied());
        tasks.extend(
            trees
                .iter()
                .filter(|tree| {
                    !tree.review
                        && tree.task.repo == repo
                        && tree.branch.as_deref() == Some(info.branch.as_str())
                })
                .map(|tree| tree.task.issue),
        );
        families.extend(
            trees
                .iter()
                .filter(|tree| {
                    !tree.review && tree.task.repo == repo && tasks.contains(&tree.task.issue)
                })
                .flat_map(|tree| tree.families.iter().copied()),
        );
        record(bus, repo, pr, tasks, families).await?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReadyRecord {
    Unstamped,
    Recorded,
    Unmatched,
    Ambiguous,
}

/// Record a stamped Ready before routing advances its source cursor.
pub(crate) async fn record_ready(bus: &Bus, infos: &[PrInfo], note: &Note) -> Result<ReadyRecord> {
    let Some(stamp) = &note.ready_authors else {
        return Ok(ReadyRecord::Unstamped);
    };
    let (Some(repo), Some(head)) = (note.repo.as_deref(), note.head.as_deref()) else {
        return Ok(ReadyRecord::Unmatched);
    };
    let trees = bus.trees().await?;
    let at_head = infos
        .iter()
        .filter(|info| info.row.repo == repo && info.row.head == head)
        .collect::<Vec<_>>();
    let by_pr = at_head
        .iter()
        .copied()
        .filter(|info| info.row.number == note.issue)
        .collect::<Vec<_>>();
    let by_task = at_head
        .iter()
        .copied()
        .filter(|info| {
            info.row.number == stamp.task.issue
                || trees.iter().any(|tree| {
                    !tree.review
                        && tree.task == stamp.task
                        && tree.branch.as_deref() == Some(info.branch.as_str())
                })
        })
        .collect::<Vec<_>>();
    let matches = if by_pr.is_empty() { by_task } else { by_pr };
    let [info] = matches.as_slice() else {
        return Ok(if matches.is_empty() {
            ReadyRecord::Unmatched
        } else {
            ReadyRecord::Ambiguous
        });
    };
    let mut families = stamp.families.iter().copied().collect::<BTreeSet<_>>();
    families.extend(
        trees
            .iter()
            .filter(|tree| !tree.review && tree.task == stamp.task)
            .flat_map(|tree| tree.families.iter().copied()),
    );
    record(bus, repo, info.row.number, [stamp.task.issue], families).await?;
    Ok(ReadyRecord::Recorded)
}

/// The gate's read-only author set: durable ledger facts plus every live tree they name.
pub(crate) async fn authors(
    bus: &Bus,
    repo: &str,
    pr: u64,
    branch: &str,
    closes: Option<u64>,
) -> Result<Vec<Family>> {
    let ledger = read(bus, repo, pr).await?;
    let trees = bus.trees().await?;
    let mut tasks = ledger.tasks;
    tasks.extend(closes);
    tasks.extend(
        trees
            .iter()
            .filter(|tree| {
                !tree.review && tree.task.repo == repo && tree.branch.as_deref() == Some(branch)
            })
            .map(|tree| tree.task.issue),
    );
    let mut families = ledger.families;
    families.extend(
        trees
            .iter()
            .filter(|tree| {
                !tree.review && tree.task.repo == repo && tasks.contains(&tree.task.issue)
            })
            .flat_map(|tree| tree.families.iter().copied()),
    );
    Ok(families.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ledger_is_sorted_and_strict() {
        let ledger =
            Ledger::parse("task 10\nfamily gpt\nfamily claude w10 model-x\ntask 2\n").unwrap();
        assert_eq!(ledger.tasks, [2, 10].into_iter().collect());
        assert_eq!(
            ledger.families,
            [Family::Claude, Family::Gpt].into_iter().collect()
        );
        assert_eq!(
            ledger.render(),
            "family claude w10 model-x\nfamily gpt\ntask 10\ntask 2\n"
        );
        assert!(!ledger.render().contains("head"));
        assert!("unknown".parse::<Family>().is_ok());
        assert!(Ledger::parse("family unknown\n").is_some());
        for bad in [
            "",
            "garbage\n",
            "task nope\n",
            "task 0\n",
            "family Unknown\n",
            "family gpt seat\n",
        ] {
            assert!(Ledger::parse(bad).is_none(), "{bad:?}");
        }
    }
}
