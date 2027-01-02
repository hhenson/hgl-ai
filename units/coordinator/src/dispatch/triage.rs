//! Triage passes (#4061, #4553). `note.triage` goes to the one control seat
//! with that role: at each tick of the schedule that the rules name, and once
//! enough issues of a repository were opened since its last pass.
//!
//! A pass is of a repository and of no task: it has no row, no place in N and
//! no decision. `doc.coordinator.triage.<repo>` holds the last pass and what
//! counts for the next. It is saved before the note goes out, so a redelivery
//! of the cause sends the same note.
use super::*;
use crate::worker::Triage;
use hgl_ai_kit::{
    About, Draft, Seat,
    clock::{parse_stamp, utc_stamp},
    hub::key_token,
};
use serde_json::json;
use sha2::{Digest, Sha256};

pub(super) const DOCS: &str = "doc.coordinator.triage.";
/// When the coordinator began to count for each repository. It is the unit's own
/// record, so no contract names it (units/README.md, rule 8).
const COUNTING: &str = "doc.coordinator.counting";
/// The repositories whose time in `COUNTING` no event of earlier rules can move
/// any more. One that is not listed can have its time from an issue, also from a
/// coordinator that kept no such list. The unit's own record too.
const SETTLED: &str = "doc.coordinator.settled";
/// The openings from before the time of a repository that is not settled, by
/// repository and then by `PART` issue numbers, so that no backlog outgrows a
/// document. The unit's own record too.
const EARLY: &str = "doc.coordinator.early.";
const PART: u64 = 1000;
const ROLE: &str = "triage";
/// How each note's ID begins, so that no other note's end reads a document.
const NOTE: &str = "triage-";
const RETRY: &str = "triage-retry";
const DAILY: &str = "daily";
const NEW_ISSUES: &str = "new-issues";

/// By issue, when the forge made it, as a stamp.
type Early = BTreeMap<u64, String>;

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Passes {
    repo: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pass: Option<Pass>,
    /// The issues that count for the next pass.
    opened: BTreeSet<u64>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Pass {
    note: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    to: Option<String>,
    cause: String,
    at: String,
    /// The EVT place of the event that started it.
    place: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    since: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    opened: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ended: Option<Ended>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retry_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retry_of: Option<u64>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Ended {
    at: String,
    how: String,
}

/// The ID of the note that this event causes for a repository.
fn note_id(cause: &str, repo: &str) -> String {
    let digest = format!("{:x}", Sha256::digest(format!("{cause}\0{repo}")));
    format!("{NOTE}{}", &digest[..32])
}

/// The rules as they are now, and when they were written. Before there are any,
/// no pass starts.
async fn rules_now(
    hub: &dyn Hub,
    reading: &Reading,
) -> Result<(std::sync::Arc<Rules>, Option<String>)> {
    Ok(match reading.rules_opt(hub).await? {
        Some(read) => (read.rules.clone(), Some(utc_stamp(read.doc.created))),
        None => (std::sync::Arc::new(Rules::default()), None),
    })
}

/// Since when each repository is counted. These get the time of the rules that
/// name them, unless they have an earlier one. So no later rules move it, and
/// earlier ones that are read late put it right.
async fn counting(
    hub: &dyn Hub,
    repos: impl IntoIterator<Item = String>,
    written: &str,
) -> Result<BTreeMap<String, String>> {
    let doc = hub.doc_get(COUNTING).await?;
    let revision = doc.as_ref().map(|d| d.revision);
    let mut since: BTreeMap<String, String> = match doc {
        Some(doc) => serde_json::from_value(doc.value)?,
        None => BTreeMap::new(),
    };
    let mut changed = false;
    for repo in repos {
        // Stamps of one form, so their order is that of time.
        if since.get(&repo).is_none_or(|at| written < at.as_str()) {
            since.insert(repo, written.to_owned());
            changed = true;
        }
    }
    if changed {
        write(hub, COUNTING, json!(since), revision).await?;
    }
    Ok(since)
}

/// How the key of each document with early openings of this repository begins.
fn early_prefix(repo: &str) -> Result<String> {
    let repo = key_token(repo).map_err(anyhow::Error::msg)?;
    Ok(format!("{EARLY}{repo}."))
}

/// Keep when this early opening was made, or drop it.
async fn keep_early(hub: &dyn Hub, task: &Task, made: Option<String>) -> Result<()> {
    let key = format!("{}{}", early_prefix(&task.repo)?, task.issue / PART);
    let doc = hub.doc_get(&key).await?;
    let revision = doc.as_ref().map(|d| d.revision);
    let before: Early = match doc {
        Some(doc) => serde_json::from_value(doc.value)?,
        None => Early::new(),
    };
    let mut now = before.clone();
    match made {
        Some(made) => now.insert(task.issue, made),
        None => now.remove(&task.issue),
    };
    if now != before {
        write(hub, &key, json!(now), revision).await?;
    }
    Ok(())
}

async fn settled(hub: &dyn Hub) -> Result<(BTreeSet<String>, Option<Revision>)> {
    Ok(match hub.doc_get(SETTLED).await? {
        Some(doc) => (serde_json::from_value(doc.value)?, Some(doc.revision)),
        None => (BTreeSet::new(), None),
    })
}

/// List these repositories as settled. Their early openings go first, so that a
/// redelivery ends what a restart cut.
async fn settle(
    hub: &dyn Hub,
    repos: impl IntoIterator<Item = String>,
    reads: usize,
) -> Result<()> {
    let (mut list, revision) = settled(hub).await?;
    let before = list.len();
    for repo in repos {
        for doc in hub.doc_list(&early_prefix(&repo)?, reads).await? {
            hub.doc_delete(&doc.name, doc.revision).await?;
        }
        list.insert(repo);
    }
    if list.len() > before {
        write(hub, SETTLED, json!(list), revision).await?;
    }
    Ok(())
}

async fn write(hub: &dyn Hub, key: &str, value: Value, revision: Option<Revision>) -> Result<()> {
    match revision {
        Some(r) => hub.doc_update(key, value, r).await?,
        None => hub.doc_create(key, value).await?,
    };
    Ok(())
}

/// The seat that the passes go to, or why there is none.
pub(super) fn seat(rules: &Rules) -> Result<String, String> {
    if let Some(Seat::Control { name }) = routing::control(rules, ROLE) {
        return Ok(name);
    }
    let seats = rules.seat.iter();
    let n = seats.filter(|s| s.role.as_deref() == Some(ROLE)).count();
    Err(match n {
        0 => format!("no control seat has the role {ROLE}"),
        n => format!("{n} control seats have the role {ROLE}, and one must"),
    })
}

/// Whether an issue that the forge made then is from before that time. An unknown
/// time is no proof of it.
fn made_before(made: Option<&String>, stamp: Option<&String>) -> bool {
    // Stamps of one form, so their order is that of time.
    made.zip(stamp).is_some_and(|(made, since)| made < since)
}

/// When the forge made this issue, as a stamp.
fn made(m: &Message) -> Option<String> {
    let at = chrono::DateTime::parse_from_rfc3339(m.body["at"].as_str()?).ok()?;
    Some(utc_stamp(at.to_utc()))
}

/// The notes with this prefix whose wait is over by this event, and how they ended.
pub(super) fn ended<'m>(m: &'m Message, prefix: &str) -> Option<(Vec<&'m str>, &'static str)> {
    let b = &m.body;
    let (ids, how) = match (m.env.kind.as_str(), b["phase"].as_str()) {
        ("evt.bridge.turn", Some(phase @ ("ended" | "failed"))) => {
            let notes = b["notes"].as_array().into_iter().flatten();
            let ids = notes.filter_map(|n| n["id"].as_str()).collect::<Vec<_>>();
            let clean = phase == "ended" && b["outcome"] == "clean";
            (ids, if clean { "done" } else { "failed" })
        }
        // A note that is moved to another seat still waits there.
        ("evt.bridge.note", _) if b["state"] == "ended" && b["end"] == "drop" => {
            (b["note"].as_str().into_iter().collect(), "dropped")
        }
        _ => return None,
    };
    let own: Vec<_> = ids
        .into_iter()
        .filter(|id| id.starts_with(prefix))
        .collect();
    (!own.is_empty()).then_some((own, how))
}

impl Passes {
    fn key(repo: &str) -> Result<String> {
        let repo = key_token(repo).map_err(anyhow::Error::msg)?;
        Ok(format!("{DOCS}{repo}"))
    }

    fn decode(key: &str, value: Value) -> Result<Self> {
        let passes: Self =
            serde_json::from_value(value).map_err(|error| anyhow::anyhow!("{key}: {error}"))?;
        if let Some(pass) = &passes.pass {
            ensure!(
                pass.ended.is_some() || pass.to.as_ref().is_some_and(|to| !to.is_empty()),
                "{key}: unfinished pass requires a seat in `to`"
            );
        }
        Ok(passes)
    }

    async fn read(hub: &dyn Hub, repo: &str) -> Result<(Self, Option<Revision>)> {
        let key = Self::key(repo)?;
        Ok(match hub.doc_get(&key).await? {
            Some(doc) => (Self::decode(&key, doc.value)?, Some(doc.revision)),
            None => {
                let new = Self {
                    repo: repo.to_owned(),
                    pass: None,
                    opened: BTreeSet::new(),
                };
                (new, None)
            }
        })
    }

    async fn all(hub: &dyn Hub, reads: usize) -> Result<Vec<(Self, Revision)>> {
        let mut all = Vec::new();
        for doc in hub.doc_list(DOCS, reads).await? {
            all.push((Self::decode(&doc.name, doc.value)?, doc.revision));
        }
        Ok(all)
    }

    async fn save(&self, hub: &dyn Hub, revision: Option<Revision>) -> Result<()> {
        let (key, value) = (Self::key(&self.repo)?, serde_json::to_value(self)?);
        write(hub, &key, value, revision).await
    }

    fn running(&self) -> bool {
        self.pass.as_ref().is_some_and(|p| p.ended.is_none())
    }

    /// Whether the last pass was started by this place or a later one, so that
    /// what stands there is not news.
    fn covers(&self, place: u64) -> bool {
        self.pass.as_ref().is_some_and(|p| p.place >= place)
    }
}

/// Whether a pass of the repository is under way or is to be tried again.
pub(super) async fn running(hub: &dyn Hub, repo: &str) -> Result<bool> {
    let passes = Passes::read(hub, repo).await?.0;
    let retry = passes.pass.as_ref().is_some_and(|p| p.retry_at.is_some());
    Ok(retry || passes.running())
}

/// Whether the last pass is the automatic one that this place starts.
pub(super) async fn began(hub: &dyn Hub, repo: &str, place: u64) -> Result<bool> {
    let last = Passes::read(hub, repo).await?.0.pass;
    Ok(last.is_some_and(|p| p.cause == DAILY && p.first() == place))
}

impl Pass {
    /// The place of the event that started it first, also after a retry.
    fn first(&self) -> u64 {
        self.retry_of.unwrap_or(self.place)
    }

    fn due(&self) -> Option<hgl_ai_kit::clock::Time> {
        self.retry_at.as_deref().and_then(parse_stamp)
    }

    fn retry_id(&self) -> String {
        format!("triage-retry-{}", self.note)
    }

    fn note(&self, repo: &str) -> Draft {
        let mut body = json!({"cause":self.cause});
        if let Some(since) = &self.since {
            body["since"] = json!(since);
        }
        if let Some(opened) = self.opened {
            body["opened"] = json!(opened);
        }
        // It names no issue, so it opens no topic at the seat.
        Draft::new("note.triage", body).id(&self.note).about(About {
            repo: Some(repo.to_owned()),
            ..About::default()
        })
    }
}

impl Handling<'_> {
    /// What this event means for the passes. It comes before the event is
    /// folded into the row of its task, which shows if the issue is known.
    pub(super) async fn triage(&self, hub: &dyn Hub, m: &Message) -> Result<()> {
        let b = &m.body;
        match (m.env.kind.as_str(), b["kind"].as_str()) {
            ("evt.rules.changed", _) => {
                self.send_owed(hub, m).await?;
                let late = self.named(hub, m).await?;
                self.other_rules(hub, m, late).await
            }
            ("evt.coordinator.decision", _)
                if m.env.sender == hub.identity() && b["rule"] == RETRY =>
            {
                self.send_owed(hub, m).await?;
                self.retry_pass(hub, m).await
            }
            ("evt.scheduler.tick", _) => {
                self.send_owed(hub, m).await?;
                self.tick(hub, m).await
            }
            ("evt.forge.issue", Some(kind @ ("issue-opened" | "issue-closed"))) => {
                self.send_owed(hub, m).await?;
                let about = m.env.about.as_ref();
                let repo = about.and_then(|a| a.repo.as_deref());
                let (Some(repo), Some(issue)) = (repo, b["number"].as_u64()) else {
                    return Ok(());
                };
                let repo = repo.to_owned();
                self.issue(hub, m, Task { repo, issue }, kind == "issue-opened")
                    .await
            }
            _ => {
                let Some((notes, how)) = ended(m, NOTE) else {
                    return Ok(());
                };
                self.send_owed(hub, m).await?;
                self.over(hub, m, &notes, how).await
            }
        }
    }

    /// Begin to count for each repository that these rules are the first to name,
    /// also where an issue that was read before them set a later time.
    /// The event can be read late, so they are read as they were then. If they are
    /// no longer kept, the repository's next issue begins it.
    ///
    /// The events of the rules come in their order. So a time that is no later than
    /// these rules is final, and what was opened since then counts after all. This
    /// gives those issues for each repository whose time becomes final by it.
    async fn named(&self, hub: &dyn Hub, m: &Message) -> Result<BTreeMap<String, BTreeSet<u64>>> {
        let mut late = BTreeMap::new();
        let revision = Revision(m.body["revision"].as_u64().unwrap_or(0));
        let Some(doc) = hub.doc_get_at(RULES, revision).await? else {
            return Ok(late);
        };
        let Ok(triage) = serde_json::from_value::<Triage>(doc.value["triage"].clone()) else {
            return Ok(late);
        };
        let written = utc_stamp(doc.created);
        let since = counting(hub, triage.repos, &written).await?;
        let (known, _) = settled(hub).await?;
        for (repo, at) in since {
            if at > written || known.contains(&repo) {
                continue;
            }
            let mut new = BTreeSet::new();
            let reads = self.reading.document_reads();
            for doc in hub.doc_list(&early_prefix(&repo)?, reads).await? {
                let kept: Early = serde_json::from_value(doc.value)?;
                // Stamps of one form, as above.
                let kept = kept.into_iter().filter(|(_, made)| *made >= at);
                new.extend(kept.map(|(issue, _)| issue));
            }
            late.insert(repo, new);
        }
        Ok(late)
    }

    /// Count these issues, and start each pass for which there are enough by the
    /// rules as they are now: they can ask for fewer, or name a seat at last.
    async fn other_rules(
        &self,
        hub: &dyn Hub,
        m: &Message,
        late: BTreeMap<String, BTreeSet<u64>>,
    ) -> Result<()> {
        let (rules, _) = rules_now(hub, &self.reading).await?;
        let repos: BTreeSet<_> = late.keys().chain(&rules.triage.repos).collect();
        for repo in repos {
            let (before, revision) = Passes::read(hub, repo).await?;
            let mut passes = before.clone();
            // A pass reads every issue that was open when it began.
            if passes.pass.is_none() {
                passes.opened.extend(late.get(repo).into_iter().flatten());
            }
            self.settle_passes(hub, &rules, (before, passes), revision, m)
                .await?;
        }
        // Last, so that a redelivery finds what is not counted yet.
        settle(hub, late.into_keys(), self.reading.document_reads()).await
    }

    /// Send each note that an earlier delivery of this event saved, unless it
    /// is out. The rules have no say in it: the pass has started.
    async fn send_owed(&self, hub: &dyn Hub, m: &Message) -> Result<()> {
        for (passes, _) in Passes::all(hub, self.reading.document_reads()).await? {
            if let Some(pass) = &passes.pass
                && pass.ended.is_none()
                && pass.place == m.place.seq
            {
                self.send_pass(hub, &passes.repo, pass).await?;
            }
        }
        Ok(())
    }

    async fn send_pass(&self, hub: &dyn Hub, repo: &str, pass: &Pass) -> Result<()> {
        let note = pass.note(repo);
        let to = Seat::Control {
            name: pass.to.clone().context("no seat for triage note")?,
        };
        // The note can outlive JetStream's duplicate window.
        if routing::published(hub, &note, Some(&to)).await?.is_none() {
            self.notes.send(hub, &to, note).await?;
        }
        Ok(())
    }

    /// Start a pass for each repository that the rules name.
    async fn tick(&self, hub: &dyn Hub, m: &Message) -> Result<()> {
        let (rules, _) = rules_now(hub, &self.reading).await?;
        let not_after = m.body["not_after"].as_str().and_then(parse_stamp);
        let late = not_after.is_none_or(|at| hub.clock().now() > at);
        if late || m.body["schedule"] != rules.triage.schedule {
            return Ok(());
        }
        for repo in &rules.triage.repos {
            let (passes, revision) = Passes::read(hub, repo).await?;
            if passes.pass.as_ref().is_some_and(|p| p.retry_at.is_some()) {
                continue;
            }
            self.start_pass(hub, &rules, (passes, revision), m, DAILY)
                .await?;
        }
        Ok(())
    }

    async fn issue(&self, hub: &dyn Hub, m: &Message, task: Task, opened: bool) -> Result<()> {
        let (rules, written) = rules_now(hub, &self.reading).await?;
        let (mut passes, revision) = Passes::read(hub, &task.repo).await?;
        if passes.covers(m.place.seq) {
            return Ok(());
        }
        let before = passes.clone();
        if !opened {
            // Also while the rules do not name the repository.
            passes.opened.remove(&task.issue);
            keep_early(hub, &task, None).await?;
        } else if rules.triage.repos.contains(&task.repo) {
            // The forge states an old issue the same way, when it is opened again
            // or first read. The last pass reads each one that was open when it
            // began. Before the first pass the bound is when the count began.
            let bound = match (&passes.pass, &written) {
                (Some(pass), _) => Some(pass.at.clone()),
                (None, Some(written)) => {
                    // Of this repository alone: the event of the rules that first
                    // named another can still be on its way.
                    let own = [task.repo.clone()];
                    let mut since = counting(hub, own, written).await?;
                    since.remove(&task.repo)
                }
                (None, None) => None,
            };
            let made = made(m);
            let old = made_before(made.as_ref(), bound.as_ref());
            if (!old || passes.pass.is_none())
                && Row::newest(hub, &task).await?.review.issue_state.unknown()
            {
                if !old {
                    passes.opened.insert(task.issue);
                } else if !settled(hub).await?.0.contains(&task.repo) {
                    // Its row knows it from here on, so nothing else would count it
                    // once the time moves back.
                    keep_early(hub, &task, made).await?;
                }
            }
        }
        self.settle_passes(hub, &rules, (before, passes), revision, m)
            .await
    }

    /// End the pass of each of these notes.
    async fn over(&self, hub: &dyn Hub, m: &Message, notes: &[&str], how: &str) -> Result<()> {
        for (before, revision) in Passes::all(hub, self.reading.document_reads()).await? {
            let mut passes = before.clone();
            let Some(pass) = &mut passes.pass else {
                continue;
            };
            if !notes.contains(&pass.note.as_str()) {
                continue;
            }
            if pass.ended.is_none() {
                if super::seat_failures::failed(&m.body) && pass.retry_of.is_none() {
                    let ended = m.body["ended_at"]
                        .as_str()
                        .and_then(parse_stamp)
                        .unwrap_or(m.env.time);
                    let at = ended
                        + chrono::Duration::seconds(self.tuning.get().triage_retry_seconds as i64);
                    pass.retry_at = Some(utc_stamp(at));
                }
                pass.ended = Some(Ended {
                    at: utc_stamp(m.env.time),
                    how: how.to_owned(),
                });
            }
            if pass.cause == DAILY
                && let Some(end) = pass.ended.as_ref().filter(|end| end.how == "done")
                && let Some(count) = pass.opened
            {
                let times = (pass.at.as_str(), end.at.as_str());
                expected::ended(hub, &before.repo, pass.first(), times, count).await?;
            }
            let (rules, _) = rules_now(hub, &self.reading).await?;
            self.settle_passes(hub, &rules, (before, passes), Some(revision), m)
                .await?;
        }
        Ok(())
    }

    /// Start a pass if enough issues count by now, or save what changed.
    async fn settle_passes(
        &self,
        hub: &dyn Hub,
        rules: &Rules,
        (before, passes): (Passes, Passes),
        revision: Option<Revision>,
        m: &Message,
    ) -> Result<()> {
        let changed = passes != before;
        let waits = passes.pass.as_ref().is_some_and(|p| {
            p.retry_at.is_some()
                || (p.retry_of.is_some() && p.ended.as_ref().is_some_and(|end| end.how != "done"))
        });
        let started = !waits
            && passes.opened.len() >= rules.triage.new_issues
            && self
                .start_pass(hub, rules, (passes.clone(), revision), m, NEW_ISSUES)
                .await?;
        if changed && !started {
            passes.save(hub, revision).await?;
        }
        Ok(())
    }

    async fn retry_pass(&self, hub: &dyn Hub, m: &Message) -> Result<()> {
        let Some(repo) = m.env.about.as_ref().and_then(|about| about.repo.as_deref()) else {
            return Ok(());
        };
        let (mut passes, revision) = Passes::read(hub, repo).await?;
        let Some(pass) = passes.pass.as_mut() else {
            return Ok(());
        };
        if pass.retry_id() != m.env.id || pass.due().is_none_or(|at| hub.clock().now() < at) {
            return Ok(());
        }
        let (rules, _) = rules_now(hub, &self.reading).await?;
        pass.retry_at = None;
        if let Ok(to) = seat(&rules)
            && rules.triage.repos.contains(repo)
        {
            pass.to = Some(to);
            pass.note = note_id(&m.env.id, repo);
            pass.retry_of = Some(pass.place);
            pass.place = m.place.seq;
            pass.at = utc_stamp(hub.clock().now());
            pass.ended = None;
            if let Some(opened) = pass.opened.as_mut() {
                *opened += passes.opened.len();
            }
            passes.opened.clear();
        }
        passes.save(hub, revision).await?;
        if let Some(pass) = &passes.pass
            && pass.place == m.place.seq
        {
            self.send_pass(hub, repo, pass).await?;
        }
        Ok(())
    }

    /// Start a pass, unless one is under way, this event is older than the last
    /// one, or the rules name no repository or seat for it.
    async fn start_pass(
        &self,
        hub: &dyn Hub,
        rules: &Rules,
        (mut passes, revision): (Passes, Option<Revision>),
        m: &Message,
        cause: &str,
    ) -> Result<bool> {
        if passes.running()
            || passes.covers(m.place.seq)
            || !rules.triage.repos.contains(&passes.repo)
        {
            return Ok(false);
        }
        // The health check says why there is none.
        let Ok(to) = seat(rules) else {
            return Ok(false);
        };
        if let Some(last) = passes.pass.as_ref().filter(|p| p.cause == DAILY) {
            expected::started(hub, &passes.repo, last.first()).await?;
        }
        let opened = std::mem::take(&mut passes.opened).len();
        let pass = Pass {
            note: note_id(&m.env.id, &passes.repo),
            to: Some(to),
            cause: cause.to_owned(),
            at: utc_stamp(hub.clock().now()),
            place: m.place.seq,
            since: passes.pass.take().map(|p| p.at),
            // Snapshot the set at start, including the first empty set.
            // Old passes without this measurement remain uncounted.
            opened: Some(opened),
            ended: None,
            retry_at: None,
            retry_of: None,
        };
        if cause == DAILY {
            expected::began(hub, &passes.repo, m).await?;
        }
        passes.pass = Some(pass.clone());
        passes.save(hub, revision).await?;
        self.send_pass(hub, &passes.repo, &pass).await?;
        Ok(true)
    }
}

/// Wake due retries through the normal EVT consumer, which owns pass writes.
pub async fn watch_retries(
    hub: std::sync::Arc<dyn Hub>,
    tuning: crate::Live,
) -> std::convert::Infallible {
    let clock = hub.clock();
    loop {
        if let Err(error) = follow_retries(hub.as_ref(), &tuning).await {
            let why = crate::redact::single_line(&format!("{error:#}"), 512);
            eprintln!("coordinator: triage retry watch failed: {why}");
        }
        clock
            .until(clock.now() + chrono::Duration::seconds(5))
            .await;
    }
}

async fn follow_retries(hub: &dyn Hub, tuning: &crate::Live) -> Result<()> {
    let mut changes = hub.doc_watch_all(DOCS).await?;
    let clock = hub.clock();
    let mut sent = BTreeSet::new();
    loop {
        let mut next: Option<hgl_ai_kit::clock::Time> = None;
        let mut current = BTreeSet::new();
        tuning.refresh();
        for (passes, _) in Passes::all(hub, tuning.get().document_reads).await? {
            let Some(pass) = passes.pass.as_ref() else {
                continue;
            };
            let Some(at) = pass.due() else {
                continue;
            };
            let id = pass.retry_id();
            if sent.contains(&id) {
                current.insert(id);
            } else if clock.now() < at {
                next = Some(next.map_or(at, |other| at.min(other)));
            } else {
                let body = json!({"trigger":pass.place,"rule":RETRY,"action":"again",
                    "state":"not-acted","to":null,"candidates":[],"reason":"retry the failed triage pass"});
                let draft = Draft::new("evt.coordinator.decision", body)
                    .v(2)
                    .id(id.clone())
                    .about(About {
                        repo: Some(passes.repo),
                        ..About::default()
                    });
                if routing::published(hub, &draft, None).await?.is_none() {
                    hub.publish(draft).await?;
                }
                current.insert(id);
            }
        }
        sent = current;
        let due = async {
            match next {
                Some(at) => clock.until(at).await,
                None => futures::future::pending().await,
            }
        };
        tokio::select! {
            () = due => (),
            change = changes.next() => {
                change.context("triage retry watch closed")??;
            }
        }
    }
}

/// Whether passes start, and where each repository stands.
pub(super) async fn check(hub: &dyn Hub, rules: Option<&Rules>) -> Check {
    const NAME: &str = "triage";
    let Some(rules) = rules else {
        return Check::warn(NAME, "no readable rules", "check doc.rules.rules");
    };
    let Triage {
        repos,
        new_issues,
        schedule,
    } = &rules.triage;
    if repos.is_empty() {
        return Check::ok(NAME, "off: the rules name no repository for it");
    }
    let to = match seat(rules) {
        Ok(to) => to,
        Err(why) => {
            return Check::warn(
                NAME,
                format!("no pass starts: {why}"),
                format!("give one control seat of the rules the role {ROLE}"),
            );
        }
    };
    let mut said = format!("to {to}, at each tick of {schedule} and after {new_issues} new issues");
    for repo in repos {
        let Ok((passes, _)) = Passes::read(hub, repo).await else {
            return Check::warn(
                NAME,
                format!("the triage document of {repo} cannot be read"),
                "check the hub and the coordinator's documents",
            );
        };
        said += &format!("; {repo}: {} new", passes.opened.len());
        if let Some(pass) = passes.pass {
            said += &match pass.ended {
                Some(end) => format!(", last pass {} at {}", end.how, end.at),
                None => format!(", {} is under way since {}", pass.note, pass.at),
            };
        }
    }
    Check::ok(NAME, said)
}
