//! Append-only per-pull-request authorship ledgers for ROLE-11.

use std::collections::BTreeSet;

use hgl_ai_bus::{Bus, BusError};
use hgl_ai_proto::{Family, Kind, Note, Seat, TreeRecord};
use serde::{Deserialize, Serialize};

use crate::lock::LandLock;
use crate::table::PrInfo;
use crate::{Result, invalid};

const PREFIX: &str = "authors.";
const RECORD_ATTEMPTS: usize = 200;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Ledger {
    pub tasks: BTreeSet<u64>,
    pub families: BTreeSet<Family>,
    seats: BTreeSet<String>,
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
                ["seat", seat] => {
                    ledger.seats.insert((*seat).to_owned());
                }
                ["family", family] | ["family", family, _, _] => {
                    let family = family.parse().ok()?;
                    if fields.len() == 4 {
                        ledger.seats.insert(fields[2].to_owned());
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

    // Stamps and trees name contributor seats without a historical model.
    // Keep the four-field form understood by older readers, including any
    // actual model details already on file.
    fn contributor(&mut self, seat: &str, families: impl IntoIterator<Item = Family>) {
        self.seats.insert(seat.to_owned());
        for family in families {
            self.families.insert(family);
            self.family_details
                .insert((family, seat.to_owned(), "-".into()));
        }
    }

    fn tree(&mut self, tree: &TreeRecord) {
        self.tasks.insert(tree.task.issue);
        self.contributor(tree.seat.as_str(), tree.families.iter().copied());
    }

    fn render(&self) -> String {
        let mut lines = self
            .tasks
            .iter()
            .map(|issue| format!("task {issue}"))
            .collect::<Vec<_>>();
        let mut bare = self.families.clone();
        let mut signers = self.seats.clone();
        for (family, seat, model) in &self.family_details {
            bare.remove(family);
            signers.remove(seat);
            lines.push(format!("family {family} {seat} {model}"));
        }
        lines.extend(bare.iter().map(|family| format!("family {family}")));
        lines.extend(signers.iter().map(|seat| format!("seat {seat}")));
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

#[cfg(all(test, feature = "integration-tests"))]
pub(crate) async fn record(
    bus: &Bus,
    repo: &str,
    pr: u64,
    tasks: impl IntoIterator<Item = u64>,
    families: impl IntoIterator<Item = Family>,
) -> Result<()> {
    union(
        bus,
        repo,
        pr,
        &Ledger {
            tasks: tasks.into_iter().collect(),
            families: families.into_iter().collect(),
            ..Default::default()
        },
    )
    .await
}

/// Union facts into a ledger, retrying compare-and-set conflicts. No other operation writes it.
async fn union(bus: &Bus, repo: &str, pr: u64, facts: &Ledger) -> Result<()> {
    union_if_current(bus, repo, pr, facts, None)
        .await
        .map(|_| ())
}

async fn union_if_current(
    bus: &Bus,
    repo: &str,
    pr: u64,
    facts: &Ledger,
    owner: Option<(&crate::Settings, &crate::land::owner::Authority)>,
) -> Result<bool> {
    let key = key(repo, pr);
    // The console's ownland.REPO.PR and both authors.REPO.NUMBER
    // ledgers share this filter. Take its token before *either* read. A
    // replacement or withdrawal wins even against a delayed KV publish.
    let filter = Bus::state_filter(&format!("*.{repo}."));
    if owner.is_some() {
        // Disjoint from numeric ledgers, even at the one-digit key limit.
        bus.fence_check(&filter, &format!("authors.{repo}.p"))
            .await?;
    }
    for _ in 0..RECORD_ATTEMPTS {
        let token = if owner.is_some() {
            Some(bus.state_filter_revision(&filter).await?)
        } else {
            None
        };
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
        ledger.seats.extend(facts.seats.iter().cloned());
        ledger.families.extend(&facts.families);
        ledger
            .family_details
            .extend(facts.family_details.iter().cloned());
        if ledger == before {
            return Ok(true);
        }
        // Recheck after Forge verification and before each durable write,
        // including retries after another writer changed the ledger.
        if let Some((s, authority)) = owner
            && !Box::pin(authority.active(s, bus)).await?
        {
            return Ok(false);
        }
        let result = match token {
            Some(token) => {
                bus.fenced_write(&key, Some(&ledger.render()), &filter, token)
                    .await
            }
            None => bus.state_update(&key, &ledger.render(), revision).await,
        };
        match result {
            Ok(_) => return Ok(true),
            Err(BusError::Conflict { .. } | BusError::Fenced { .. }) => continue,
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
        let mut facts = Ledger::default();
        facts.tree(tree);
        union(bus, &tree.task.repo, tree.task.issue, &facts).await?;
    }
    for info in infos {
        let repo = info.row.repo.as_str();
        let pr = info.row.number;
        let mut facts = Ledger::default();
        facts.families.extend(&info.ready_families);
        for (seat, family) in &info.ready_signers {
            facts.contributor(seat, *family);
        }
        for tree in trees.iter().filter(|tree| {
            !tree.review
                && tree.task.repo == repo
                && (tree.task.issue == pr || tree.branch.as_deref() == Some(info.branch.as_str()))
        }) {
            facts.tree(tree);
        }
        union(bus, repo, pr, &facts).await?;
    }
    Ok(())
}

/// Record a stamp where it says, with no pull request or head lookup. `trees` is the pass's
/// one registry read, made after the note was sent: a listing per note cost minutes (hgl-ai#3047).
pub(crate) async fn record_ready(bus: &Bus, trees: &[TreeRecord], note: &Note) -> Result<()> {
    let Some(stamp) = &note.ready_authors else {
        return Ok(());
    };
    let Some(repo) = note.repo.as_deref() else {
        return Ok(());
    };
    let mut facts = Ledger::default();
    facts.tasks.insert(stamp.task.issue);
    facts.contributor(note.sender.as_str(), stamp.families.iter().copied());
    union(bus, repo, note.issue, &facts).await?;
    for tree in trees.iter().filter(|t| !t.review && t.task == stamp.task) {
        facts.tree(tree);
    }
    union(bus, repo, stamp.task.issue, &facts).await
}

/// `HGL_STATE` key of the controller Readys already recorded. Under the ledgers' prefix, which
/// only the coordinator may write: moving it would hide a contributor.
const READYS: &str = "authors.through";

/// The controller's inbox is read once: the ledgers only grow, and [`record_round`] adds
/// each live tree every pass. Another stream, controller seat or note intake starts again.
#[derive(Default, PartialEq, Eq, Serialize, Deserialize)]
struct Readys {
    stream: String,
    inbox: String,
    /// [`Bus::intake_id`]: a Ready refused under one configuration can count under the next.
    #[serde(default)]
    intake: String,
    through: u64,
}

/// Record the Readys in the controller's inbox up to `through` that no earlier pass did.
/// Returns how many it read. The cursor moves only after its page is recorded, so a pass
/// cut short records the rest next time.
pub(crate) async fn record_controller_readys(
    bus: &Bus,
    controller: &Seat,
    trees: &[TreeRecord],
    lease: &LandLock,
    through: u64,
) -> Result<usize> {
    let (stream, last) = bus.notes_tail().await?;
    let through = through.min(last);
    let (mut done, mut revision) = match bus.state_get(READYS).await? {
        // Only a position: an unreadable one costs a full read, never a Ready.
        Some(e) => (
            serde_json::from_str::<Readys>(&e.value).unwrap_or_default(),
            e.revision,
        ),
        None => (Readys::default(), 0),
    };
    let intake = bus.intake_id();
    if done.stream != stream || done.inbox != controller.as_str() || done.intake != intake {
        done = Readys {
            stream,
            inbox: controller.to_string(),
            intake,
            through: 0,
        };
    }
    let mut recorded = 0;
    while done.through < through {
        let (notes, last) = bus
            .read_page(std::slice::from_ref(controller), done.through + 1, 256)
            .await?;
        for item in notes.iter().take_while(|item| item.seq <= through) {
            if item.note.kind == Kind::Ready {
                record_ready(bus, trees, &item.note).await?;
                recorded += 1;
            }
        }
        done.through = last.map_or(through, |last| last.min(through));
        lease.confirm("recording Ready authorship").await?;
        revision = bus
            .state_update(
                READYS,
                &serde_json::to_string(&done).expect("Ready cursor encodes"),
                revision,
            )
            .await?;
    }
    Ok(recorded)
}

pub(crate) const TASK_UNKNOWN: &str =
    "ROLE-11: task unknown; send a Ready addressed to the pull request number from the task's tree";

/// The coordinator remains the only writer of the append-only ledgers.
pub(crate) async fn record_owner_requests<F: crate::forge::Forge>(
    forge_for: impl Fn(&str) -> Result<F>,
    s: &crate::Settings,
    bus: &Bus,
    through: u64,
) -> Result<()> {
    for authority in crate::land::owner::registrations(s, bus, through).await? {
        let work = &authority.work;
        let t = &work.target;
        if !registered(bus, t).await?
            && Box::pin(work.verified(&forge_for(&t.repo)?, s, bus)).await?
        {
            register(bus, s, &authority).await?;
        }
    }
    Ok(())
}

async fn register(
    bus: &Bus,
    s: &crate::Settings,
    authority: &crate::land::owner::Authority,
) -> Result<()> {
    let t = &authority.work.target;
    let mut facts = Ledger::default();
    facts.tasks.insert(t.task);
    facts.contributor(t.author.as_str(), [t.family]);
    // Publish the PR binding last so an interrupted registration cannot
    // declare completion before the task carries the contributor.
    if union_if_current(bus, &t.repo, t.task, &facts, Some((s, authority))).await? {
        union_if_current(bus, &t.repo, t.pr, &facts, Some((s, authority))).await?;
    }
    Ok(())
}

pub(crate) async fn registered(bus: &Bus, t: &crate::land::owner::Target) -> Result<bool> {
    for number in [t.pr, t.task] {
        let ledger = read(bus, &t.repo, number).await?;
        if !ledger.tasks.contains(&t.task)
            || !ledger
                .family_details
                .contains(&(t.family, t.author.to_string(), "-".into()))
        {
            return Ok(false);
        }
    }
    Ok(true)
}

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

#[derive(PartialEq, Eq)]
pub(crate) struct Authorship {
    pub seats: BTreeSet<String>,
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
    let mut tasks = ledger.tasks.clone();
    tasks.extend(closes);
    tasks.extend(
        trees
            .iter()
            .filter(|tree| {
                !tree.review && tree.task.repo == repo && tree.branch.as_deref() == Some(branch)
            })
            .map(|tree| tree.task.issue),
    );
    let mut seats = BTreeSet::new();
    let mut families = BTreeSet::new();
    let mut include = |ledger: Ledger| {
        families.extend(ledger.families);
        seats.extend(ledger.seats);
    };
    include(ledger);
    for task in &tasks {
        include(read(bus, repo, *task).await?);
    }
    for tree in trees
        .iter()
        .filter(|tree| !tree.review && tree.task.repo == repo && tasks.contains(&tree.task.issue))
    {
        families.extend(tree.families.iter().copied());
        seats.insert(tree.seat.to_string());
    }
    Ok(Authorship {
        seats,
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
    authors_with_trees(bus, repo, pr, branch, None).await
}

/// [`authors_or_branch_tasks`] with the tree registry a Land check already read whole
/// (hgl-ai#2275). Without one, the registry is read strictly here.
pub(crate) async fn authors_with_trees(
    bus: &Bus,
    repo: &str,
    pr: u64,
    branch: &str,
    registry: Option<&[TreeRecord]>,
) -> Result<Authorship> {
    let ledger = read(bus, repo, pr).await?;
    let read;
    let trees = match registry {
        Some(trees) => trees,
        None => {
            read = author_trees(bus).await?;
            &read
        }
    };
    if !ledger.tasks.is_empty() {
        return from_ledger(bus, repo, branch, None, ledger, trees).await;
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
    from_ledger(bus, repo, branch, None, Ledger { tasks, ..ledger }, trees).await
}

/// The whole tree registry, or `None` when any record is unreadable. A caller then reads
/// it again per use, keeping that use's own error.
pub(crate) async fn whole_registry(bus: &Bus) -> Option<Vec<TreeRecord>> {
    bus.trees_strict().await.ok()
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
        let multi =
            Ledger::parse("family gpt\nfamily gpt w1 model-a\nfamily gpt w2 model-b\n").unwrap();
        assert_eq!(multi.family_details.len(), 2);
        assert_eq!(Ledger::parse(&multi.render()), Some(multi));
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
