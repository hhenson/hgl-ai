//! Append-only per-pull-request authorship ledgers for ROLE-11.

use std::collections::BTreeSet;

use hgl_ai_bus::{Bus, BusError};
use hgl_ai_proto::{Family, Note, Seat, TreeRecord};

use crate::table::PrInfo;
use crate::{Result, Settings, invalid};

const PREFIX: &str = "authors.";
const RECORD_ATTEMPTS: usize = 200;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Ledger {
    pub tasks: BTreeSet<u64>,
    pub families: BTreeSet<Family>,
    family_details: BTreeSet<(Family, String, String)>,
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
                    if fields.len() == 4 {
                        ledger.family_details.insert((
                            family,
                            fields[2].to_string(),
                            fields[3].to_string(),
                        ));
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
            .chain(
                self.families
                    .iter()
                    .filter(|f| {
                        !self
                            .family_details
                            .iter()
                            .any(|(family, _, _)| family == *f)
                    })
                    .map(|family| format!("family {family}")),
            )
            .chain(
                self.family_details
                    .iter()
                    .map(|(family, seat, model)| format!("family {family} {seat} {model}")),
            )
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
    record_with_seat(bus, repo, pr, tasks, families, None).await
}

async fn record_with_seat(
    bus: &Bus,
    repo: &str,
    pr: u64,
    tasks: impl IntoIterator<Item = u64>,
    families: impl IntoIterator<Item = Family>,
    seat: Option<&Seat>,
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
        // Preserve every GPT implementor through handoffs. Neither a Ready stamp nor
        // a tree attributes a model to each family, so leave the model unspecified.
        if let Some(seat) = seat
            && families.contains(&Family::Gpt)
        {
            ledger
                .family_details
                .insert((Family::Gpt, seat.to_string(), "-".into()));
        }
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
pub(crate) async fn record_round(
    bus: &Bus,
    s: &Settings,
    infos: &[PrInfo],
    trees: &[TreeRecord],
) -> Result<()> {
    for tree in trees.iter().filter(|tree| !tree.review) {
        record_with_seat(
            bus,
            &tree.task.repo,
            tree.task.issue,
            [tree.task.issue],
            tree.families.iter().copied(),
            s.gates
                .get(&tree.task.repo)
                .is_some_and(|g| g.gpt_review_waiver)
                .then_some(&tree.seat),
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
pub(crate) async fn record_ready(bus: &Bus, s: &Settings, note: &Note) -> Result<()> {
    let Some(stamp) = &note.ready_authors else {
        return Ok(());
    };
    let Some(repo) = note.repo.as_deref() else {
        return Ok(());
    };
    let seat = s
        .gates
        .get(repo)
        .is_some_and(|g| g.gpt_review_waiver)
        .then_some(&note.sender);
    record_with_seat(
        bus,
        repo,
        note.issue,
        [stamp.task.issue],
        stamp.families.iter().copied(),
        seat,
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
    record_with_seat(
        bus,
        repo,
        stamp.task.issue,
        [stamp.task.issue],
        families,
        seat,
    )
    .await
}

pub(crate) const TASK_UNKNOWN: &str =
    "ROLE-11: task unknown; send a Ready addressed to the pull request number from the task's tree";

/// Author identity is separate from the architect families excluded by the gate.
#[derive(Debug, Default)]
pub(crate) struct Authors {
    pub families: Vec<Family>,
    /// Empty unless GPT is the sole implementation family.
    pub gpt_seats: BTreeSet<String>,
}

impl Ledger {
    fn seats(&self) -> impl Iterator<Item = String> + '_ {
        self.family_details.iter().filter_map(|(_, seat, _)| {
            Seat::new(seat)
                .ok()
                .filter(|s| !s.is_reserved())
                .map(|s| s.to_string())
        })
    }
}

/// Carry uses the original family rule and requires a bound PR ledger.
pub(crate) async fn authors(
    bus: &Bus,
    repo: &str,
    pr: u64,
    branch: &str,
    closes: Option<u64>,
) -> Result<Vec<Family>> {
    Ok(gate_authors(bus, repo, pr, branch, closes, false)
        .await?
        .families)
}

pub(crate) async fn gate_authors(
    bus: &Bus,
    repo: &str,
    pr: u64,
    branch: &str,
    closes: Option<u64>,
    waiver: bool,
) -> Result<Authors> {
    let ledger = read(bus, repo, pr).await?;
    if ledger.tasks.is_empty() {
        return Err(invalid(TASK_UNKNOWN));
    }
    let trees = if waiver {
        bus.trees_strict().await?
    } else {
        bus.trees().await?
    };
    from_ledger(bus, repo, branch, closes, ledger, &trees).await
}

/// Land check can also bind a plain Ready through the registered branch.
/// Without a task binding only the branch tasks attest to authorship.
pub(crate) async fn authors_or_branch_tasks(
    bus: &Bus,
    repo: &str,
    pr: u64,
    branch: &str,
) -> Result<Authors> {
    let mut ledger = read(bus, repo, pr).await?;
    let trees = bus
        .trees_strict()
        .await
        .map_err(|e| invalid(format!("tree records not read whole: {e}")))?;
    if ledger.tasks.is_empty() {
        ledger = Ledger::default();
    }
    from_ledger(bus, repo, branch, None, ledger, &trees).await
}

async fn from_ledger(
    bus: &Bus,
    repo: &str,
    branch: &str,
    closes: Option<u64>,
    ledger: Ledger,
    trees: &[TreeRecord],
) -> Result<Authors> {
    let mine = |tree: &&TreeRecord| !tree.review && tree.task.repo == repo;
    let mut seats: BTreeSet<_> = ledger.seats().collect();
    let mut tasks = ledger.tasks;
    tasks.extend(closes);
    tasks.extend(
        trees
            .iter()
            .filter(mine)
            .filter(|tree| !branch.is_empty() && tree.branch.as_deref() == Some(branch))
            .map(|tree| tree.task.issue),
    );
    if tasks.is_empty() {
        return Err(invalid(TASK_UNKNOWN));
    }
    let mut families = ledger.families;
    let mut complete = true;
    for task in &tasks {
        let task_ledger = read(bus, repo, *task).await?;
        // A family-only legacy entry for one task cannot borrow the known
        // seat from another task on this PR.
        if task_ledger.families.contains(&Family::Gpt)
            && task_ledger.seats().next().is_none()
            && !trees
                .iter()
                .filter(mine)
                .any(|t| t.task.issue == *task && t.families.contains(&Family::Gpt))
        {
            complete = false;
        }
        seats.extend(task_ledger.seats());
        families.extend(task_ledger.families);
    }
    for tree in trees
        .iter()
        .filter(mine)
        .filter(|tree| tasks.contains(&tree.task.issue))
    {
        families.extend(tree.families.iter().copied());
        seats.insert(tree.seat.to_string());
    }
    if !complete || families.len() != 1 || !families.contains(&Family::Gpt) {
        seats.clear();
    }
    Ok(Authors {
        families: families.into_iter().collect(),
        gpt_seats: seats,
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
