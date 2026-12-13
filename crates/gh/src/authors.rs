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
    // Missing Ready history precludes a waiver without asserting a family.
    incomplete_ready: bool,
    // An observation without a seat is an independent fact. A later tree
    // or stamp can never identify the author of that earlier observation.
    unattributed: BTreeSet<Family>,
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
                ["incomplete-ready"] => ledger.incomplete_ready = true,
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
                    } else {
                        ledger.unattributed.insert(family);
                    }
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
            .chain(self.incomplete_ready.then(|| "incomplete-ready".to_owned()))
            .chain(
                self.unattributed
                    .iter()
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

    fn families(&self) -> impl Iterator<Item = Family> + '_ {
        self.unattributed
            .iter()
            .copied()
            .chain(self.family_details.iter().map(|d| d.0))
    }

    fn add(&mut self, family: Family, seat: Option<&Seat>) {
        if family == Family::Gpt
            && let Some(s) = seat.filter(|s| !s.is_reserved())
        {
            self.family_details
                .insert((family, s.to_string(), "-".into()));
        } else {
            self.unattributed.insert(family);
        }
    }

    fn add_tree(&mut self, tree: &TreeRecord, track: bool) {
        self.tasks.insert(tree.task.issue);
        for &family in &tree.families {
            self.add(family, track.then_some(&tree.seat));
        }
    }

    fn seats_known(&self) -> bool {
        !self.incomplete_ready
            && self.unattributed.is_empty()
            && self
                .family_details
                .iter()
                .all(|(_, seat, _)| Seat::new(seat).is_ok_and(|s| !s.is_reserved()))
    }

    fn seats(&self) -> impl Iterator<Item = String> + '_ {
        self.family_details.iter().map(|(_, seat, _)| seat.clone())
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

#[cfg(all(test, feature = "integration-tests"))]
pub(crate) async fn record(
    bus: &Bus,
    repo: &str,
    pr: u64,
    tasks: impl IntoIterator<Item = u64>,
    families: impl IntoIterator<Item = Family>,
) -> Result<()> {
    let facts = Ledger {
        tasks: tasks.into_iter().collect(),
        unattributed: families.into_iter().collect(),
        ..Ledger::default()
    };
    merge(bus, repo, pr, &facts).await
}

/// Union facts into a ledger, retrying compare-and-set conflicts. No other operation writes it.
async fn merge(bus: &Bus, repo: &str, pr: u64, facts: &Ledger) -> Result<()> {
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
        ledger.tasks.extend(&facts.tasks);
        ledger.incomplete_ready |= facts.incomplete_ready;
        ledger.unattributed.extend(&facts.unattributed);
        ledger
            .family_details
            .extend(facts.family_details.iter().cloned());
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

fn track_seats(s: &Settings, repo: &str) -> bool {
    s.gates
        .get(&s.repo_name(repo))
        .is_some_and(|g| g.gpt_review_waiver)
}

/// Record every live tree in its task ledger, then each open pull request's direct facts.
pub(crate) async fn record_round(
    bus: &Bus,
    s: &Settings,
    infos: &[PrInfo],
    trees: &[TreeRecord],
) -> Result<()> {
    for tree in trees.iter().filter(|tree| !tree.review) {
        let mut facts = Ledger::default();
        facts.add_tree(tree, track_seats(s, &tree.task.repo));
        merge(bus, &tree.task.repo, tree.task.issue, &facts).await?;
    }
    for info in infos {
        let repo = info.row.repo.as_str();
        let pr = info.row.number;
        let track = track_seats(s, repo);
        let mut facts = Ledger {
            incomplete_ready: track && (info.comment_gap || info.ready_gpt_seats.contains(&None)),
            ..Ledger::default()
        };
        for &family in &info.ready_families {
            if track && family == Family::Gpt && info.ready_gpt_seats.iter().any(Option::is_some) {
                for seat in info.ready_gpt_seats.iter().flatten() {
                    facts.add(family, Some(seat));
                }
            } else {
                facts.add(family, None);
            }
        }
        for tree in trees.iter().filter(|tree| {
            !tree.review
                && tree.task.repo == repo
                && (tree.task.issue == pr || tree.branch.as_deref() == Some(info.branch.as_str()))
        }) {
            facts.add_tree(tree, track);
        }
        merge(bus, repo, pr, &facts).await?;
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
    let track = track_seats(s, repo);
    let mut facts = Ledger::default();
    facts.tasks.insert(stamp.task.issue);
    for &family in &stamp.families {
        facts.add(family, track.then_some(&note.sender));
    }
    merge(bus, repo, note.issue, &facts).await?;
    for tree in bus
        .trees()
        .await?
        .iter()
        .filter(|t| !t.review && t.task == stamp.task)
    {
        facts.add_tree(tree, track);
    }
    merge(bus, repo, stamp.task.issue, &facts).await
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
    if waiver {
        match bus.trees_strict().await {
            Ok(trees) => return from_ledger(bus, repo, branch, closes, ledger, &trees).await,
            Err(error) => {
                tracing::warn!(%error, "incomplete tree records, disabling review waiver")
            }
        }
    }
    // Preserve the ordinary family check even when an unrelated record is
    // malformed. A real failure of the ordinary hub read still propagates.
    let mut authors = from_ledger(bus, repo, branch, closes, ledger, &bus.trees().await?).await?;
    authors.gpt_seats.clear();
    Ok(authors)
}

/// Land check can also bind a plain Ready through the registered branch.
/// Without a task binding only the branch tasks attest to authorship.
pub(crate) async fn authors_or_branch_tasks(
    bus: &Bus,
    repo: &str,
    pr: u64,
    branch: &str,
) -> Result<Authors> {
    let ledger = read(bus, repo, pr).await?;
    let trees = bus
        .trees_strict()
        .await
        .map_err(|e| invalid(format!("tree records not read whole: {e}")))?;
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
    let mut complete = ledger.seats_known();
    let mut seats: BTreeSet<_> = ledger.seats().collect();
    let mut families = BTreeSet::new();
    if ledger.tasks.is_empty() {
        // An unbound PR cannot supply a missing implementation family, but
        // its earlier authors must still exclude a waiver on the branch path.
        complete &= ledger.families().all(|family| family == Family::Gpt);
    } else {
        families.extend(ledger.families());
    }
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
    for task in &tasks {
        let task_ledger = read(bus, repo, *task).await?;
        complete &= task_ledger.seats_known()
            && (task_ledger.seats().next().is_some()
                || trees
                    .iter()
                    .filter(mine)
                    .any(|tree| tree.task.issue == *task && tree.families.contains(&Family::Gpt)));
        seats.extend(task_ledger.seats());
        families.extend(task_ledger.families());
    }
    for tree in trees
        .iter()
        .filter(mine)
        .filter(|tree| tasks.contains(&tree.task.issue))
    {
        families.extend(tree.families.iter().copied());
        complete &= !tree.seat.is_reserved();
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
    fn family_only_author_survives_detailed_entries_in_either_order() {
        for text in [
            "family gpt\nfamily gpt w2 -\n",
            "family gpt w2 -\nfamily gpt\n",
            "family gpt w2 -\nfamily gpt INVALID -\n",
        ] {
            let ledger = Ledger::parse(text).unwrap();
            assert!(!ledger.seats_known());
            assert_eq!(Ledger::parse(&ledger.render()).unwrap(), ledger);
        }
    }

    #[test]
    fn ledger_is_sorted_and_strict() {
        let ledger =
            Ledger::parse("task 10\nfamily gpt\nfamily claude w10 model-x\ntask 2\n").unwrap();
        assert_eq!(ledger.tasks, [2, 10].into_iter().collect());
        assert_eq!(
            ledger.families().collect::<BTreeSet<_>>(),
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
