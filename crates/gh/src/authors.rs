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

/// Record every live tree in its task ledger, then each open pull request's direct facts.
pub(crate) async fn record_round(bus: &Bus, infos: &[PrInfo], trees: &[TreeRecord]) -> Result<()> {
    for tree in trees.iter().filter(|tree| !tree.review) {
        record(
            bus,
            &tree.task.repo,
            tree.task.issue,
            [tree.task.issue],
            tree.families.iter().copied(),
        )
        .await?;
    }
    for info in infos {
        let repo = info.row.repo.as_str();
        let pr = info.row.number;
        let mut tasks = BTreeSet::new();
        let mut families = info.ready_families.iter().copied().collect::<BTreeSet<_>>();
        for tree in trees.iter().filter(|tree| {
            !tree.review
                && tree.task.repo == repo
                && (tree.task.issue == pr || tree.branch.as_deref() == Some(info.branch.as_str()))
        }) {
            tasks.insert(tree.task.issue);
            families.extend(tree.families.iter().copied());
        }
        record(bus, repo, pr, tasks, families).await?;
    }
    Ok(())
}

/// Record a stamp where it says, with no pull request or head lookup.
pub(crate) async fn record_ready(bus: &Bus, note: &Note) -> Result<()> {
    let Some(stamp) = &note.ready_authors else {
        return Ok(());
    };
    let Some(repo) = note.repo.as_deref() else {
        return Ok(());
    };
    record(
        bus,
        repo,
        note.issue,
        [stamp.task.issue],
        stamp.families.iter().copied(),
    )
    .await?;
    let mut families = stamp.families.iter().copied().collect::<BTreeSet<_>>();
    families.extend(
        bus.trees()
            .await?
            .iter()
            .filter(|tree| !tree.review && tree.task == stamp.task)
            .flat_map(|tree| tree.families.iter().copied()),
    );
    record(bus, repo, stamp.task.issue, [stamp.task.issue], families).await
}

pub(crate) const TASK_UNKNOWN: &str =
    "ROLE-11: task unknown; send a Ready addressed to the pull request number from the task's tree";

/// The gate's read-only author set: a bound PR ledger plus task ledgers and live trees.
pub(crate) async fn authors(
    bus: &Bus,
    repo: &str,
    pr: u64,
    branch: &str,
    closes: Option<u64>,
) -> Result<Vec<Family>> {
    Ok(bound(bus, repo, pr, branch, closes).await?.families)
}

pub(crate) struct Authorship {
    pub families: Vec<Family>,
    pub tasks: BTreeSet<u64>,
}

async fn author_trees(bus: &Bus) -> Result<Vec<TreeRecord>> {
    bus.trees_strict()
        .await
        .map_err(|e| invalid(format!("tree records not read whole: {e}")))
}

pub(crate) async fn bound(
    bus: &Bus,
    repo: &str,
    pr: u64,
    branch: &str,
    closes: Option<u64>,
) -> Result<Authorship> {
    let ledger = read(bus, repo, pr).await?;
    if ledger.tasks.is_empty() {
        return Err(invalid(TASK_UNKNOWN));
    }
    let trees = author_trees(bus).await?;
    from_ledger(bus, repo, branch, closes, ledger, &trees).await
}

/// The families of `ledger`, its tasks (with `closes` and the trees on `branch`) and those
/// tasks' ledgers and trees.
async fn from_ledger(
    bus: &Bus,
    repo: &str,
    branch: &str,
    closes: Option<u64>,
    ledger: Ledger,
    trees: &[TreeRecord],
) -> Result<Authorship> {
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
    for task in &tasks {
        families.extend(read(bus, repo, *task).await?.families);
    }
    families.extend(
        trees
            .iter()
            .filter(|tree| {
                !tree.review && tree.task.repo == repo && tasks.contains(&tree.task.issue)
            })
            .flat_map(|tree| tree.families.iter().copied()),
    );
    Ok(Authorship {
        families: families.into_iter().collect(),
        tasks,
    })
}

/// [`authors`]; for a pull request whose own ledger names no task (its Ready a plain note on
/// the forge, hgl-ai#1761), the tasks of the implementor trees the bridges registered on its
/// branch, with those tasks' ledgers and trees. No tree: [`TASK_UNKNOWN`]. The trees are read
/// strictly on both paths: one unreadable record fails the read (an [`invalid`] error), so a
/// partial author set never passes for a whole one.
pub(crate) async fn authors_or_branch_tasks(
    bus: &Bus,
    repo: &str,
    pr: u64,
    branch: &str,
) -> Result<Authorship> {
    let ledger = read(bus, repo, pr).await?;
    let trees = author_trees(bus).await?;
    if !ledger.tasks.is_empty() {
        return from_ledger(bus, repo, branch, None, ledger, &trees).await;
    }
    let mine = |tree: &&TreeRecord| !tree.review && tree.task.repo == repo;
    let tasks: BTreeSet<u64> = trees
        .iter()
        .filter(mine)
        .filter(|tree| !branch.is_empty() && tree.branch.as_deref() == Some(branch))
        .map(|tree| tree.task.issue)
        .collect();
    if tasks.is_empty() {
        return Err(invalid(TASK_UNKNOWN));
    }
    let mut families = BTreeSet::new();
    for task in &tasks {
        families.extend(read(bus, repo, *task).await?.families);
    }
    families.extend(
        trees
            .iter()
            .filter(mine)
            .filter(|tree| tasks.contains(&tree.task.issue))
            .flat_map(|tree| tree.families.iter().copied()),
    );
    Ok(Authorship {
        families: families.into_iter().collect(),
        tasks,
    })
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
