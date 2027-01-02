//! An outstanding train is one decision. The last queue entry owns the
//! push. The prefix is pinned alongside it, including each saved review.
use super::*;

mod flow;
#[cfg(test)]
mod replay;
mod units;

const DISPATCH: &str = "doc.lander.dispatch.";

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub(super) struct SavedTrain {
    /// One individual gate proved the stack. There is no shared train job.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stack: bool,
    /// Original individual merges on the mirror. Older stack records lack these.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mirror_refs: Vec<(u64, String)>,
    pub attempt: attempt::Train,
    pub prefix: Vec<Reviewed>,
    /// Earlier and later PR of each pair that touched the same path.
    pub overlaps: Vec<[u64; 2]>,
    /// Keep any pre-upgrade decision's event bodies unchanged on replay.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub remaining: bool,
    /// Explicit operator decision on a replacement primary, whose mark
    /// need not descend from the original dispatch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aside: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub(super) struct Reviewed {
    pub ask: LandAsk,
    pub staged: Staged,
    pub review: Judgement,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<GateUnit>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub library: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read: Option<crate::contract_read::Read>,
}

impl SavedTrain {
    pub(super) fn validate(&self, record: &Record) -> Result<()> {
        let train = &self.attempt;
        ensure!(
            attempt::Train::read(json!(train))? == *train,
            "inconsistent train version"
        );
        train.check_repo(&record.ask.repo)?;
        ensure!(
            self.mirror_refs.is_empty()
                || self.stack
                    && self.mirror_refs.len() == train.land.members.len()
                    && self.mirror_refs.iter().zip(&train.land.members).all(
                        |((pr, merge), member)| {
                            *pr == member.pr && crate::git::full_head(merge)
                        }
                    ),
            "invalid saved stack mirror refs"
        );
        if train.v == 5 {
            ensure!(
                self.remaining && !self.stack && record.review.revision == train.land.rules_rev,
                "invalid saved flow revision or suffix"
            );
            let reviews = self
                .prefix
                .iter()
                .map(|m| &m.review)
                .chain([&record.review]);
            for (review, member) in reviews.zip(&train.land.members) {
                ensure!(
                    review.judged == member.audit()?,
                    "saved flow decision differs from mark"
                );
            }
        }
        ensure!(
            !train.is_scoped() || self.remaining && !self.stack,
            "invalid saved scoped train"
        );
        self.validate_units(record)?;
        ensure!(
            self.aside.as_ref().is_none_or(
                |by| hub::is_id(by) && matches!(record.state, State::Landed | State::Finished)
            ) && train.nonce == record.nonce
                && (train.receiver == record.primary || self.aside.is_some())
                && record.over.is_none()
                && record.proofs.iter().all(|p| p.main.is_none())
                && record.staged.tree == train.land.tree
                && record.staged.merge == train.land.tip
                && self.prefix.len() + 1 == train.land.members.len(),
            "invalid saved train"
        );
        for m in &self.prefix {
            let a = &m.ask;
            ensure!(
                a.repo == record.ask.repo
                    && !a.under_way
                    && a.revision > 0
                    && hub::is_id(&a.request)
                    && a.issue.is_none_or(|i| i > 0 && i != a.pr)
                    && crate::git::full_head(&m.staged.tree)
                    && Record::valid_success(&m.review)
                    && m.review.revision == record.review.revision,
                "invalid saved train review"
            );
        }
        let mut requests = BTreeSet::new();
        let mut places = BTreeMap::new();
        let steps = self
            .prefix
            .iter()
            .map(|m| (&m.ask, &m.staged))
            .chain([(&record.ask, &record.staged)]);
        for (i, ((ask, staged), (base, member))) in steps.zip(train.steps()).enumerate() {
            ensure!(
                requests.insert(&ask.request)
                    && member.issue.is_none_or(|task| task == ask.task())
                    && ask.pr == member.pr
                    && ask.head == member.head
                    && staged.main == base
                    && staged.pr == member.pr
                    && staged.head == member.head
                    && staged.merge == member.merge,
                "saved member differs from train mark"
            );
            places.insert(ask.pr, i);
        }
        ensure!(
            self.overlaps.iter().all(|[a, b]| {
                matches!((places.get(a), places.get(b)), (Some(i),Some(j)) if i < j)
            }),
            "unknown or out-of-order train overlap"
        );
        Ok(())
    }
}

impl Journal {
    /// A replacement may lack the original mark. If it inherited that
    /// history, check the accepted push before fencing the exact ref read.
    pub(super) async fn fence_aside(
        &self,
        record: &Record,
        remote: &Remotes,
        named: &Aside,
        outcome: Said,
        allowed: &Allowed<'_>,
    ) -> Result<String> {
        let saved = record.train.as_ref().context("missing saved train")?;
        let current = remote.current_mark().await?.unwrap_or_default();
        if let Some(prior) = &saved.aside {
            record
                .verify_aside(prior, &self.kept, self.hub.as_ref())
                .await?;
        } else {
            // A second override must not become the first by losing its
            // pointer, even when the receiver did not change.
            let check = |aside: &Value| {
                ensure!(
                    aside["attempt"] != record.nonce,
                    "missing prior train set-aside"
                );
                Ok::<_, anyhow::Error>(())
            };
            for aside in self.kept.drops.iter().filter_map(|d| d.aside.as_ref()) {
                check(aside)?;
            }
            let prefix = format!("doc.lander.dropped.{}.", queue::token(&self.repo)?);
            for key in self.hub.doc_keys(&prefix).await? {
                if let Some(doc) = self.hub.doc_get(&key).await? {
                    check(&doc.value["aside"])?;
                }
            }
            if !current.is_empty() && remote.ws.is_ancestor(&record.mark, &current).await? {
                let accepted = current != record.mark
                    && remote
                        .accepted_train(&record.mark, &current, &saved.attempt)
                        .await?;
                ensure!(
                    accepted || outcome == Said::Missed,
                    "missing accepted train mark"
                );
            }
        }
        remote
            .advance_from(&named.receiver, &current, allowed)
            .await
    }
}

impl TrainGate {
    pub(crate) fn check_jobs(&self, jobs: &TrainJobs) -> Result<()> {
        let request = self.request()?;
        let tag = crate::plan::request_tag(&request, self.after(), None);
        let prefix = format!("gate-{tag}-");
        let targets = self.targets()?;
        if self.unit_train() {
            return self.check_unit_jobs(jobs, &targets, &request, &prefix);
        }
        ensure!(
            jobs.iter()
                .all(|(id, job)| crate::builds::valid_id(&job.build)
                    && job.unit.is_none()
                    && self.platforms.contains(&job.platform)
                    && id.strip_prefix(&prefix).is_some_and(
                        |digest| digest.len() == 24 && digest.starts_with(&job.build[16..])
                    )),
            "train jobs do not match the saved gate"
        );
        Ok(())
    }
}

/// A recorded send owns the exact gate until all work is settled.
pub(super) fn ownership(raw: &Value) -> Result<(Option<TrainGate>, TrainJobs)> {
    let gate = TrainGate::read(raw)?;
    let jobs: TrainJobs = if let Some(gate) = &gate {
        let jobs: TrainJobs = part(raw, "train_jobs")?.context("missing train_jobs")?;
        gate.check_jobs(&jobs)?;
        jobs
    } else {
        ensure!(raw.get("train_jobs").is_none(), "train jobs without a gate");
        TrainJobs::new()
    };
    if let Some(sent) = raw.get("train_sent") {
        ensure!(
            gate.is_some()
                && sent["train_gate"] == raw["train_gate"]
                && sent["train_jobs"] == raw["train_jobs"],
            "train ownership differs from the saved send"
        );
    }
    Ok((gate, jobs))
}

/// Either copy may be shorter after damage. The gate digest in each
/// request binds all its members and platforms. Never retire a job that
/// appears in only one copy or choose between incompatible owners.
pub(super) fn repair_ownership(raw: &Value) -> Result<(Option<TrainGate>, TrainJobs)> {
    let sent = raw
        .get("train_sent")
        .context("cannot release unverified train work")?;
    let mut jobs = TrainJobs::new();
    for copy in [raw, sent] {
        let rows: TrainJobs = part(copy, "train_jobs")?.unwrap_or_default();
        for (id, job) in rows {
            if let Some(other) = jobs.get(&id) {
                ensure!(*other == job, "conflicting train job {id}");
            } else {
                jobs.insert(id, job);
            }
        }
    }
    ensure!(!jobs.is_empty(), "missing saved train work");
    let mut gates = [raw, sent]
        .into_iter()
        .filter_map(|copy| TrainGate::read(copy).ok().flatten())
        .filter(|gate| gate.check_jobs(&jobs).is_ok());
    let gate = gates.next().context("no gate owns all train jobs")?;
    ensure!(gates.all(|other| other == gate), "conflicting train gates");
    Ok((Some(gate), jobs))
}

/// Whether any copy says that this repository can own a place in the roster.
fn reserves(raw: &Value) -> bool {
    raw["train_place"] == true
        || raw["train_gate"].is_object()
        || raw["train_sent"]["train_gate"].is_object()
}

/// Whether compiles are left to end or to release. A stop of compiling ahead alone is none.
fn owns_compiles(raw: &Value) -> bool {
    match part::<crate::ahead::Book>(raw, "compile_ahead") {
        Ok(None) => false,
        Ok(Some(book)) => !book.rows.is_empty() || !book.retired.is_empty(),
        Err(_) => true,
    }
}

/// [reserves] of a whole dispatch document. One without a mark has to read, its lease too:
/// without that a damaged one can pass for an empty journal.
fn reserved(repo: &str, doc: Doc) -> Result<bool> {
    let (doc, lease) = split(doc);
    if reserves(&doc.value) {
        return Ok(true);
    }
    lease.and_then(|_| Journal::restore(repo, &doc.value))?;
    Ok(false)
}

/// The dispatch document with its place marked, and with both copies of the train as
/// [repair_ownership] has them where they do not agree.
fn with_ownership(repo: &str, raw: &Value) -> Result<Value> {
    ensure!(raw.is_object(), "the dispatch state is no object");
    let mut new = raw.clone();
    new["train_place"] = json!(true);
    if ownership(raw).is_err() {
        let (gate, jobs) = repair_ownership(raw)?;
        new["train_gate"] = json!(gate);
        new["train_jobs"] = json!(jobs);
        new["train_sent"] = json!({"train_gate":gate, "train_jobs":jobs});
    }
    Journal::restore(repo, &new)?;
    Ok(new)
}

impl Journal {
    /// Following a repository must not create a dispatch journal. A mark that does not read
    /// was set once.
    pub(crate) async fn needs_drain(hub: &dyn Hub, repo: &str) -> Result<bool> {
        let name = format!("{DISPATCH}{}", queue::token(repo)?);
        let doc = hub.doc_get(&name).await?;
        Ok(doc.is_some_and(|d| {
            reserves(&d.value)
                || owns_compiles(&d.value)
                || part::<bool>(&d.value, "train_place").is_err()
        }))
    }

    /// Restore a train that only a part of the dispatch document still has. A followed
    /// repository takes no `queue-renew`, and its train has to drain all the same. Any other
    /// damage stays as it is. The write is under the lease, so it fences an older holder.
    pub(crate) async fn mend_train(
        hub: Arc<dyn Hub>,
        repo: &str,
        holder: &str,
        ttl: chrono::Duration,
        mended: &Mended,
    ) -> Result<()> {
        let name = format!("{DISPATCH}{}", queue::token(repo)?);
        let unread = match Self::readable(hub.as_ref(), &name, repo).await {
            Err(e) if e.is::<Unread>() => e,
            read => return read,
        };
        let doc = hub.doc_get(&name).await?.context("lost dispatch state")?;
        let (doc, lease) = split(doc);
        if lease.is_err() || with_ownership(repo, &doc.value).is_err() {
            return Err(unread);
        }
        let mut lease = take_lease(hub.clone(), &name, holder, ttl).await?;
        let work = async {
            // Another holder can have written since the read above.
            let raw = lease.value().clone();
            if Self::restore(repo, &raw).is_ok() {
                return Ok(());
            }
            let new = with_ownership(repo, &raw)?;
            let kept = unread::keep_value(hub.as_ref(), &name, &raw).await?;
            let token = lease.revision();
            fenced_write(&mut lease, token, new).await?;
            let how = format!(
                "it could not be read: its train was restored from what was left of it. The old \
                 value is in {kept}"
            );
            mended.add(&name, &how);
            anyhow::Ok(())
        };
        let done = work.await;
        if let Err(e) = lease.release().await {
            let why = crate::redact::redact(&e.to_string());
            tracing::warn!(repo, %why, "lease not released");
        }
        done
    }

    /// Read the gate and its count together, without acquiring the lease.
    pub async fn train_status(hub: &dyn Hub, repo: Option<&str>) -> Result<Vec<TrainStatus>> {
        let keys = match repo {
            Some(repo) => vec![format!("{DISPATCH}{}", queue::token(repo)?)],
            None => hub.doc_keys(DISPATCH).await?,
        };
        let mut rows = Vec::new();
        for key in keys {
            let token = key.strip_prefix(DISPATCH).context("wrong dispatch key")?;
            let repo = hub::read_key_token(token).map_err(anyhow::Error::msg)?;
            let Some(doc) = hub.doc_get(&key).await? else {
                continue;
            };
            if let Some(gate) = TrainGate::read(&doc.value)? {
                let members: Vec<_> = gate.members.iter().map(|m| m.staged.pr).collect();
                let mut seen = BTreeSet::new();
                ensure!(
                    members.iter().all(|&pr| pr > 0 && seen.insert(pr)),
                    "invalid train members in {key}"
                );
                rows.push(TrainStatus {
                    repo,
                    members,
                    refused_attempts: part(&doc.value, "train_refusals")?.unwrap_or_default(),
                    held: part(&doc.value, "train_held")?,
                });
            }
        }
        rows.sort_by(|a, b| a.repo.cmp(&b.repo));
        Ok(rows)
    }

    /// The repositories whose dispatch document says that they can own a place in the roster:
    /// it says so before the roster does, and until after the place is given up. One that
    /// does not read and does not say so is an error, as its place may only be lost there.
    pub(crate) async fn train_owners(hub: &dyn Hub) -> Result<BTreeSet<String>> {
        let mut owners = BTreeSet::new();
        for key in hub.doc_keys(DISPATCH).await? {
            let token = key.strip_prefix(DISPATCH).context("wrong dispatch key")?;
            let repo = hub::read_key_token(token).map_err(anyhow::Error::msg)?;
            let Some(doc) = hub.doc_get(&key).await? else {
                continue;
            };
            if reserved(&repo, doc).with_context(|| format!("{key} cannot be read"))? {
                owners.insert(repo);
            }
        }
        Ok(owners)
    }

    /// Whether this row of the roster can be of a reservation. A journal that reads and has
    /// no mark of one shows that it is over: the mark is saved before the roster has the row.
    /// One that is gone or does not read shows nothing.
    pub(crate) async fn may_reserve(hub: &dyn Hub, repo: &str) -> Result<bool> {
        let Ok(token) = queue::token(repo) else {
            return Ok(false);
        };
        let Some(doc) = hub.doc_get(&format!("{DISPATCH}{token}")).await? else {
            return Ok(true);
        };
        Ok(reserved(repo, doc).unwrap_or(true))
    }

    pub(crate) fn mended(&self) -> &Mended {
        &self.mended
    }
}

pub(super) fn check_answers(
    gate: Option<&TrainGate>,
    jobs: &TrainJobs,
    answers: &crate::plan::Asked,
) -> Result<()> {
    let owner = gate.map(TrainGate::request).transpose()?;
    ensure!(
        answers
            .iter()
            .all(|(id, (request, _))| jobs.contains_key(id) && Some(request) == owner.as_ref()),
        "train reply has no matching request"
    );
    Ok(())
}

pub(crate) fn train_key(repo: &str, tip: &str) -> Result<String> {
    ensure!(crate::git::full_head(tip), "invalid landed train tip");
    Ok(format!("doc.lander.overlaps.{}.{tip}", queue::token(repo)?))
}

pub(crate) fn publication_key(repo: &str, tip: &str) -> Result<String> {
    ensure!(crate::git::full_head(tip), "invalid published train tip");
    let token = queue::token(repo)?;
    Ok(format!("doc.lander.published.{token}.{tip}"))
}

/// Renewal can archive membership before stating the events. Keep a
/// separate receipt only after every member's publication was verified.
pub(super) async fn published<'a>(
    h: &dyn Hub,
    repo: &str,
    tip: &str,
    members: impl Iterator<Item = (u64, &'a str, &'a str)>,
) -> Result<()> {
    let key = publication_key(repo, tip)?;
    write_once(h, &key, receipt(repo, tip, members)).await
}

fn receipt<'a>(
    repo: &str,
    tip: &str,
    members: impl Iterator<Item = (u64, &'a str, &'a str)>,
) -> Value {
    let rows: Vec<_> = members
        .map(|(pr, head, merge)| json!({"pr":pr,"head":head,"merge":merge}))
        .collect();
    json!({"repo":repo,"tip":tip,"members":rows})
}

/// What the receipt names of each member, in landing order.
fn landings(train: &attempt::Train) -> impl Iterator<Item = (u64, &str, &str)> {
    let members = train.land.members.iter();
    members.map(|m| (m.pr, m.head.as_str(), m.merge.as_str()))
}

/// Whether the receipt of exactly this train is there. Another one under its
/// name does not count: [archive_published] refuses that.
pub(super) async fn is_published(h: &dyn Hub, repo: &str, train: &attempt::Train) -> Result<bool> {
    let tip = &train.land.tip;
    let doc = h.doc_get(&publication_key(repo, tip)?).await?;
    Ok(doc.is_some_and(|doc| doc.value == receipt(repo, tip, landings(train))))
}

/// Keep the membership and then the receipt. Only for a train whose every
/// event was checked against its mark or is stated from its record.
pub(super) async fn archive_published(
    h: &dyn Hub,
    repo: &str,
    train: &attempt::Train,
    pairs: &[[u64; 2]],
) -> Result<()> {
    archive_overlaps(h, repo, train, pairs).await?;
    published(h, repo, &train.land.tip, landings(train)).await
}

/// A later dispatch replaces the record. Keep membership even without
/// overlaps so a replacement lacking the train mark can recognise it.
pub(super) async fn archive_overlaps(
    h: &dyn Hub,
    repo: &str,
    train: &attempt::Train,
    pairs: &[[u64; 2]],
) -> Result<()> {
    let land = &train.land;
    let key = train_key(repo, &land.tip)?;
    let members: Vec<_> = land
        .members
        .iter()
        .map(|m| json!({"pr":m.pr,"head":m.head,"visit":m.visit,"merge":m.merge}))
        .collect();
    write_once(
        h,
        &key,
        json!({"repo":repo,"tip":land.tip,"members":members,"pairs":pairs}),
    )
    .await
}

impl TrainGate {
    pub(super) fn overlaps(&self) -> Vec<[u64; 2]> {
        self.members
            .iter()
            .flat_map(|m| m.overlaps.iter().map(|earlier| [*earlier, m.staged.pr]))
            .collect()
    }

    pub(super) fn matches_mark(&self, train: &attempt::Train) -> bool {
        self.matches_targets(train)
            && self.search.is_none()
            && self.members.len() == train.land.members.len()
            && self.tip().tree == train.land.tree
            && self
                .members
                .iter()
                .zip(train.steps())
                .all(|(pin, (base, m))| {
                    pin.visit == m.visit
                        && pin.staged.pr == m.pr
                        && pin.staged.head == m.head
                        && pin.staged.main == base
                        && pin.staged.merge == m.merge
                })
    }
}

impl Record {
    pub(super) async fn archive_overlaps(&self, h: &dyn Hub) -> Result<()> {
        if let Some(saved) = &self.train {
            archive_published(h, &self.ask.repo, &saved.attempt, &saved.overlaps).await?;
        }
        Ok(())
    }

    /// Keep the gate through publication, even after a confirmed push.
    pub(super) fn check_train_gate(&self, gate: Option<&TrainGate>) -> Result<()> {
        if !self.outstanding() {
            // A later gate can coexist with the previous settled record.
            return Ok(());
        }
        let (saved, gate) = match (&self.train, gate) {
            (None, None) => return Ok(()),
            (Some(saved), None) if saved.stack || !saved.attempt.needs_gate() => return Ok(()),
            (None, Some(gate))
                if !gate.unit_train()
                    && gate.search.is_none()
                    && gate.platforms == self.unit.platforms
                    && gate.members.len() == 1
                    && gate.members[0].request == self.ask.request
                    && gate.tip() == &self.staged
                    && self.over.is_none() =>
            {
                return Ok(());
            }
            (Some(saved), Some(gate)) => (saved, gate),
            _ => anyhow::bail!("outstanding attempt and train gate disagree"),
        };
        let stages = self
            .prefix()
            .map(|m| (&m.ask, &m.staged))
            .chain([(&self.ask, &self.staged)]);
        ensure!(
            gate.matches_mark(&saved.attempt)
                && self.matches_units(gate)
                && gate.overlaps() == saved.overlaps
                && gate.members.iter().zip(stages).all(|(pin, (ask, staged))| {
                    pin.request == ask.request && pin.staged == *staged
                }),
            "saved train does not match its train gate"
        );
        Ok(())
    }

    /// Only the shorter individual gates become redundant on confirmation.
    pub(crate) fn stack_prefix(&self) -> Vec<&LandAsk> {
        self.train
            .iter()
            .filter(|t| t.stack)
            .flat_map(|t| t.prefix.iter().map(|m| &m.ask))
            .collect()
    }

    pub(super) fn prefix(&self) -> impl Iterator<Item = &Reviewed> {
        self.train.iter().flat_map(|t| &t.prefix)
    }

    pub(super) fn asks(&self) -> impl Iterator<Item = &LandAsk> {
        self.prefix().map(|m| &m.ask).chain([&self.ask])
    }

    /// Used also for a set-aside on a replacement primary. Never accept a
    /// prefix as evidence of a landing.
    pub(super) async fn on_primary(&self, remote: &Remotes) -> Result<bool> {
        let Some(saved) = &self.train else {
            return remote.on_primary(&self.staged).await;
        };
        let main = remote.required_main().await?;
        if !remote.ws.is_ancestor(&self.staged.merge, &main).await? {
            for member in self.prefix() {
                ensure!(
                    !remote.ws.is_ancestor(&member.staged.merge, &main).await?,
                    "only a prefix of the train is on main"
                );
            }
            return Ok(false);
        }
        remote.verify_train(&saved.attempt, &main).await?;
        self.verify_units(remote, saved).await?;
        for m in self.prefix() {
            ensure!(
                remote.ws.tree_of(&m.staged.merge).await? == m.staged.tree,
                "saved train tree differs from primary"
            );
        }
        Ok(true)
    }

    /// The operator confirms the entire decision, including the original
    /// train evidence, every review and entry, and the replacement fence.
    pub(super) fn decision_digest(&self) -> Result<String> {
        use sha2::{Digest, Sha256};
        Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(self)?)))
    }

    /// Independent of the current primary. Its predecessor's fence need
    /// not be present on a replacement, but its decision still binds.
    pub(super) async fn verify_aside(&self, by: &str, kept: &Kept, hub: &dyn Hub) -> Result<()> {
        let drop = kept
            .dropped(hub, &self.ask.repo, by)
            .await?
            .context("missing train set-aside")?;
        let decision = drop.aside.context("missing train set-aside outcome")?;
        ensure!(
            drop.ask == self.ask
                && decision["outcome"] == Said::Landed.word()
                && decision["attempt"] == self.nonce
                && decision["receiver"] == self.primary
                && decision["merge"] == self.staged.merge
                && decision["decision"] == self.decision_digest()?,
            "different train set-aside"
        );
        Ok(())
    }

    /// Both normal replay and queue repair need the same evidence before
    /// publishing even one member on a replacement primary.
    pub(super) async fn verify_landed(
        &self,
        remote: &Remotes,
        kept: &Kept,
        hub: &dyn Hub,
    ) -> Result<()> {
        ensure!(self.state == State::Landed, "unconfirmed landing");
        let current = remote.bound(&self.mark).await?;
        if let Some(saved) = &self.train {
            if let Some(by) = &saved.aside {
                self.verify_aside(by, kept, hub).await?;
            } else {
                ensure!(
                    remote
                        .accepted_train(&self.mark, &current, &saved.attempt)
                        .await?,
                    "missing accepted train mark"
                );
            }
        } else if let Some(mark) = &self.scoped {
            ensure!(
                remote.accepted_single(&self.mark, &current, mark).await?,
                "missing accepted mark"
            );
        }
        ensure!(
            self.on_primary(remote).await?,
            "saved landing missing from primary"
        );
        Ok(())
    }

    pub(super) async fn resolve(&self, remote: &Remotes) -> Result<bool> {
        // The same tip could have reached main independently. The mark
        // immediately after ours must agree with the entire saved attempt.
        let accepted = match (&self.train, &self.scoped) {
            (Some(saved), _) => remote.fence_train(&self.mark, &saved.attempt).await?,
            (None, Some(mark)) => remote.fence_single(&self.mark, mark).await?,
            (None, None) => {
                return Ok(remote
                    .resume(&self.staged, &self.mark, &self.primary)
                    .await?
                    .1);
            }
        };
        ensure!(
            self.on_primary(remote).await? == accepted,
            "the accepted mark and primary main disagree"
        );
        Ok(accepted)
    }
}

/// The passes are for the ordered membership and the exact proposed tip: one for each
/// unit and platform of the gate, in its order.
pub(crate) struct TrainWork {
    /// Individual gate stack, with each verified mirror ref in landing order.
    pub stack: Option<Vec<(u64, String)>>,
    pub gate: TrainGate,
    pub passes: Vec<DispatchPass>,
}

pub(crate) struct MemberCheck<'a> {
    pub planned: Option<&'a crate::flow::Flow>,
    pub ask: &'a LandAsk,
    pub gate: Gate<'a>,
    pub proof: Proof,
    pub through: u64,
}

/// The tail checked every intervening event against every member. Strict
/// marks need that read on every EVT subject. Scoped marks leave other
/// subjects for the receiver to judge against its own scope.
fn bind_tail(bounds: &mut [attempt::Bound], read: u64, through: u64, strict: bool) -> Result<()> {
    let mut events = bounds.iter().filter(|b| b.stream == hub::EVENTS);
    ensure!(
        events
            .clone()
            .filter(|b| b.subject == "evt.bridge.turn")
            .count()
            == 1,
        "missing or repeated train turn bound"
    );
    ensure!(
        through > read && events.all(|b| b.after == read),
        "event interval does not follow the train decision"
    );
    for bound in bounds {
        if bound.stream == hub::EVENTS && (strict || bound.subject == "evt.bridge.turn") {
            bound.after = through;
        }
    }
    Ok(())
}

/// One set of bounds for the receiver. Keep the earliest observation of a
/// shared subject. A replacement stream invalidates the entire decision.
fn combined(evidence: Vec<attempt::Evidence>) -> Result<attempt::Bounds> {
    let settings = evidence.first().context("empty train")?.settings.clone();
    let mut hub = BTreeMap::new();
    let mut streams = BTreeMap::new();
    for member in evidence {
        ensure!(member.settings == settings, "landing settings changed");
        for bound in member.hub {
            let created = streams.entry(bound.stream.clone()).or_insert(bound.created);
            ensure!(*created == bound.created, "evidence stream replaced");
            let key = (bound.stream.clone(), bound.subject.clone());
            hub.entry(key)
                .and_modify(|first: &mut attempt::Bound| first.after = first.after.min(bound.after))
                .or_insert(bound);
        }
    }
    Ok(attempt::Bounds {
        settings,
        hub: hub.into_values().collect(),
    })
}

impl Kept {
    fn narrow(&mut self, gate: &TrainGate, next: TrainGate) {
        // One that went back without a probe counts as one, so that a red main ends too.
        let unprobed = self.refusal.is_some() && !self.spent().1;
        self.replace_gate((self.refusal.is_none() || next.members.len() > 1).then_some(next));
        let red = self.red(gate);
        red.builds += usize::from(unprobed);
        // Each build of a probe is extra. Once a refusal is stated, the rest begins anew.
        red.charged = true;
    }
}

impl Journal {
    /// The next probe or the one refusal and the retirement of the old
    /// requests are a single fenced write. On a crash, state_refusal
    /// finishes publication before the survivors can form another gate.
    pub(crate) async fn narrow_train(
        &mut self,
        gate: &TrainGate,
        decision: Result<Search, (&LandAsk, Value, Option<SetAside>)>,
    ) -> Result<()> {
        ensure!(
            self.train_gate() == Some(gate)
                && self.train().starts_with(&gate.members)
                && self.kept.refusal.is_none()
                && !self.outstanding(),
            "train changed during failure isolation"
        );
        let mut kept = self.kept.clone();
        let mut next = gate.clone();
        next.sent = None;
        match decision {
            Ok(search) => next.search = Some(search),
            Err((ask, body, aside)) => {
                self.queue().refusable(ask)?;
                ensure!(
                    gate.members
                        .iter()
                        .any(|m| m.request == ask.request && m.staged.head == ask.head),
                    "refusal is outside the failed train"
                );
                kept.refusal = Some(Refusal {
                    ask: ask.clone(),
                    body,
                    aside,
                });
                // Keep the original group pinned while it is restacked.
                next.search = None;
            }
        }
        kept.narrow(gate, next);
        self.save(kept).await?;
        self.state_refusal().await
    }

    /// The same members again from the start, as the evidence of a search changed.
    pub(crate) async fn restart_train(&mut self, gate: &TrainGate) -> Result<()> {
        ensure!(
            self.train_gate() == Some(gate),
            "train changed before its restart"
        );
        let mut full = gate.clone();
        full.restart();
        let mut kept = self.kept.clone();
        kept.replace_gate(Some(full));
        kept.red(gate).charged = true;
        self.save(kept).await
    }

    /// Use the same lease, receiver questions and recovery as singles.
    pub(crate) async fn dispatch_train<F: Future<Output = Result<(u64, bool)>>>(
        &mut self,
        remote: &Remotes,
        mark: String,
        work: TrainWork,
        checks: &[MemberCheck<'_>],
        tail: impl Fn() -> F,
        allowed: impl Fn() -> Result<()>,
    ) -> Result<()> {
        self.sent = Sent::No;
        let members = &work.gate.members;
        let base = &members.first().context("empty train")?.staged.main;
        let tip = &members.last().context("empty train")?.staged;
        let last = checks.last().context("missing train checks")?;
        let primary = self.primary(remote, &last.gate).await?;
        self.refresh().await?;
        ensure!(
            !self.outstanding() && self.overriding().is_none(),
            UNSETTLED
        );
        let current = if work.stack.is_some() {
            self.train_gate().is_none() && members.len() >= 2 && work.gate.unit_train()
        } else if work.passes.is_empty() {
            self.train_gate().is_none() && self.train().starts_with(members)
        } else {
            self.train_gate() == Some(&work.gate) && self.train().starts_with(members)
        };
        ensure!(
            work.gate.search.is_none() && checks.len() == members.len() && current,
            "train changed before dispatch"
        );
        let proofs = if work.passes.is_empty() {
            Vec::new()
        } else {
            work.proofs()?
        };
        self.unspent(tip, &mark, &primary)?;
        let mut kept = self.kept.clone();
        let active = kept.queue.begin(last.ask)?;
        let hub = self.hub.clone();
        let mut decisions = Vec::new();
        let mut reviewed = Vec::new();
        let mut entries = Vec::new();
        let owners = gate::Owners::default();
        let mut observations = Vec::new();
        for (member, check) in members.iter().zip(checks) {
            let staged = &member.staged;
            let asked = check.gate.asked.map_err(|why| anyhow::anyhow!("{why}"))?;
            ensure!(asked.receiver == primary, OTHER_PRIMARY);
            let (after, timed) = if asked.moved.is_some() {
                let target = crate::evidence::Target {
                    repo: &check.ask.repo,
                    issue: check.ask.task(),
                    pr: check.ask.pr,
                    head: &check.ask.head,
                    main: &staged.main,
                };
                let originals =
                    crate::evidence::complete_originals(check.gate.events, check.gate.passed)
                        .map_err(anyhow::Error::msg)?;
                let push = crate::tier::bound(target, &originals)?.0.after;
                let cutoff = Asked::cutoff(Some(asked), push);
                (cutoff.request_after(&originals), cutoff.timed_bound())
            } else {
                (asked.after, None)
            };
            ensure!(
                asked.visit == member.visit
                    && after <= member.after
                    && timed == member.moved
                    && self.to_dispatch(staged)? == *check.ask
                    && check.ask.request == member.request,
                "train member changed"
            );
            let (decision, _) = check
                .gate
                .check(
                    hub.as_ref(),
                    remote,
                    check.ask,
                    staged,
                    &mark,
                    &check.proof,
                    Some((base, &work)),
                    &owners,
                    std::future::ready(Ok(check.through)),
                )
                .await?;
            ensure!(
                decision.flow.mark.as_ref() == check.planned.and_then(|f| f.mark.as_ref()),
                "landing row or waiver changed during train formation"
            );
            observations.push(decision.before(hub.as_ref()).await?);
            reviewed.push(Reviewed {
                unit: if work.passes.is_empty() {
                    let deployed = decision.changed()?;
                    (!decision.library && crate::plan::is_unit(&deployed.unit))
                        .then(|| deployed.clone())
                } else if work.gate.unit_train() {
                    Some(decision.changed()?.clone())
                } else {
                    None
                },
                library: decision.library,
                ask: check.ask.clone(),
                staged: staged.clone(),
                review: decision.review.clone(),
                read: decision.read.clone(),
            });
            entries.push(attempt::Member {
                issue: None,
                judged: None,
                pr: staged.pr,
                head: staged.head.clone(),
                visit: asked.visit.clone(),
                merge: staged.merge.clone(),
                issues: asked.issues.clone(),
                facts: asked.facts.clone(),
            });
            decisions.push(decision);
        }
        let (read, _) = tail().await?;
        let mut evidence = Vec::new();
        for ((decision, before), check) in decisions.iter().zip(observations).zip(checks) {
            evidence.push(decision.evidence(
                check.gate.asked.map_err(|why| anyhow::anyhow!("{why}"))?,
                before,
                read,
            ));
        }
        let nonce = hub::new_id();
        let v5 = decisions.iter().any(|d| d.flow.mark.is_some());
        ensure!(v5 || !proofs.is_empty(), "cannot skip a legacy gate");
        ensure!(
            !v5 || work.stack.is_none(),
            "flow landing needs a fresh train"
        );
        // Individual gate repositories use the v2 atomic push. The v4 receiver
        // requires jobs requested for the batch commit itself.
        let gate = (work.gate.unit_train() && work.stack.is_none() && !proofs.is_empty())
            .then(|| units::mark_rows(&proofs));
        let full = decisions.iter().all(|d| d.full_train);
        let takes = |mode| {
            let gate = &last.gate;
            gate.takes_train(&self.repo, mode, members.len(), full)
        };
        let mode = work.scope().filter(|mode| !v5 && takes(*mode));
        let (train, single) = if !v5 && mode.is_none() && reviewed.len() == 1 && gate.is_none() {
            // One member of a repository-only train uses the single-landing contract
            // where v9 is not written. Its gate ran on the merge, and v6 proves work
            // on the head of the PR only.
            let entry = entries.pop().context("missing member")?;
            let land = Land {
                repo: None,
                issue: None,
                pr: tip.pr,
                base: base.clone(),
                head: tip.head.clone(),
                visit: entry.visit,
                by: By::Rules,
                evidence: evidence.pop(),
            };
            (None, Some(land))
        } else {
            if mode.is_some() {
                for (entry, member) in entries.iter_mut().zip(&reviewed) {
                    entry.issue = Some(member.ask.task());
                }
            }
            let mut attempt = attempt::Train {
                v: if v5 {
                    5
                } else if let Some(mode) = mode {
                    mode.version(members.len())
                } else if gate.is_some() {
                    4
                } else {
                    2
                },
                receiver: primary.clone(),
                nonce: nonce.clone(),
                land: attempt::Batch {
                    mode,
                    repo: mode.map(|_| self.repo.clone()),
                    rules_rev: None,
                    hold_labels: None,
                    by: By::Rules,
                    base: base.clone(),
                    tip: tip.merge.clone(),
                    tree: tip.tree.clone(),
                    members: entries,
                    gate,
                    evidence: combined(evidence)?,
                },
            };
            if v5 {
                flow::fill(&mut attempt, &self.repo, &decisions, &mut reviewed, &proofs)?;
            }
            let saved = SavedTrain {
                stack: work.stack.is_some(),
                mirror_refs: work.stack.clone().unwrap_or_default(),
                attempt,
                prefix: reviewed.drain(..reviewed.len() - 1).collect(),
                overlaps: work.gate.overlaps(),
                remaining: true,
                aside: None,
            };
            (Some(Box::new(saved)), None)
        };
        let final_review = reviewed.pop().context("missing final review")?;
        let mut record = Record {
            ask: active,
            staged: tip.clone(),
            primary,
            mark,
            nonce,
            review: final_review.review,
            read: final_review.read,
            train,
            scoped: None,
            unit: decisions.last().context("missing pass")?.changed()?.clone(),
            library: final_review.library,
            proofs,
            over: None,
            state: State::Dispatched,
        };
        record.validate(&self.repo)?;
        if record.gate_free()
            && !kept
                .attempt
                .as_ref()
                .is_some_and(|old| record.repeats_free_decision(old))
        {
            kept.train_refusals = 0;
        }
        kept.attempt = Some(record.clone());
        allowed()?;
        self.save(kept).await?;
        self.refresh().await?;
        if v5 && record.proofs.is_empty() {
            // Pinning a prefix without a gate can revise its queue entries.
            record = self.record().context("missing saved train")?.clone();
        }
        // Recheck every member after saving. All observations predate this
        // second collect, including the bounds on sets of documents.
        let owners = owners.next();
        let acceptance = owners.next();
        let mut policies = Vec::new();
        for ((member, check), decision) in members.iter().zip(checks).zip(&decisions) {
            let (current, facts) = check
                .gate
                .check(
                    hub.as_ref(),
                    remote,
                    check.ask,
                    &member.staged,
                    &record.mark,
                    &check.proof,
                    Some((base, &work)),
                    &owners,
                    std::future::ready(Ok(check.through)),
                )
                .await?;
            ensure!(&current == decision, "train decision changed");
            remote.ready(&member.staged, &record.mark).await?;
            policies.push(
                current
                    .before_acceptance(hub.as_ref(), &facts, check.gate.settings, &acceptance)
                    .await?,
            );
        }
        self.refresh().await?;
        // All members have now been judged again.
        let (through, turns) = tail().await?;
        let message = if let Some(mut land) = single {
            if through > read {
                let evidence = land.evidence.as_mut().context("missing single evidence")?;
                bind_tail(&mut evidence.hub, read, through, true)?;
            }
            Attempt::new(&record.primary, &record.nonce, Some(land)).message()?
        } else {
            let saved = record.train.as_mut().context("missing train")?;
            let strict = matches!(saved.attempt.v, 2 | 4);
            let advance = if strict { through > read } else { turns };
            if advance {
                bind_tail(&mut saved.attempt.land.evidence.hub, read, through, strict)?;
            }
            let message = saved.attempt.message()?;
            if advance {
                allowed()?;
                self.save_mark(&record).await?;
            }
            message
        };
        let next = remote.mark_message(&record.mark, &message).await?;
        let final_read = owners.next();
        for decision in &decisions {
            decision.unchanged(hub.as_ref(), &final_read).await?;
        }
        if v5 {
            gate::same_revision(hub.as_ref(), record.review.revision).await?;
        }
        for ((check, decision), rules) in checks.iter().zip(&decisions).zip(&policies) {
            let gate = &check.gate;
            decision.settled(
                gate.settings,
                rules,
                &self.repo,
                hub.clock().now(),
                &(gate.hold_labels)(),
            )?;
            ensure!(!(gate.news)(), "news of the train during the last checks");
        }
        allowed()?;
        if v5 {
            flow::live(&decisions, hub.clock().now())?;
        }
        self.push(remote, &record, &next).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_conflict_on_a_saved_job_blocks_retirement() {
        let job = TrainJob {
            unit: None,
            build: "20261218-010000-000003".into(),
            platform: "linux-x86_64".into(),
            until: Time::UNIX_EPOCH,
        };
        let mut raw = json!({"train_jobs":{"id":job},"train_sent":{"train_jobs":{"id":job}}});
        raw["train_sent"]["train_jobs"]["id"]["platform"] = json!("macos-arm64");
        let err = repair_ownership(&raw).unwrap_err();
        assert!(err.to_string().contains("conflicting train job"), "{err:#}");
    }

    #[test]
    fn only_a_contiguous_read_can_extend_the_event_bounds() -> Result<()> {
        let bound = |subject: &str| attempt::Bound {
            stream: hub::EVENTS.into(),
            subject: subject.into(),
            created: Time::UNIX_EPOCH,
            after: 17,
        };
        let turns = bound("evt.bridge.turn");
        let receipt = bound("evt.roles.receipt");
        let mut proof = [turns.clone(), receipt.clone()];
        assert!(bind_tail(&mut proof, 18, 217, true).is_err());
        assert!(bind_tail(&mut proof, 17, 16, true).is_err());
        assert!(bind_tail(&mut proof[1..], 17, 217, true).is_err());
        assert!(bind_tail(&mut [turns.clone(), turns.clone()], 17, 217, true).is_err());
        proof[1].after = 16;
        assert!(bind_tail(&mut proof, 17, 217, true).is_err());
        assert_eq!(proof[0], turns);
        proof[1].after = 17;
        bind_tail(&mut proof, 17, 217, false)?;
        assert_eq!(
            proof,
            [
                attempt::Bound {
                    after: 217,
                    ..turns
                },
                receipt
            ]
        );
        Ok(())
    }

    #[test]
    fn strict_marks_advance_every_event_bound_but_keep_document_revisions() -> Result<()> {
        let mut proof: Vec<_> = crate::history::kinds(true, true)
            .map(|subject| attempt::Bound {
                stream: hub::EVENTS.into(),
                subject: subject.into(),
                created: Time::UNIX_EPOCH,
                after: 17,
            })
            .collect();
        let document = attempt::Bound {
            stream: "KV_doc_forge".into(),
            subject: "$KV.doc_forge.risk.demo.1".into(),
            created: Time::UNIX_EPOCH,
            after: 12,
        };
        proof.push(document.clone());
        bind_tail(&mut proof, 17, 18, true)?;
        assert_eq!(proof.pop(), Some(document));
        assert!(proof.iter().all(|b| b.after == 18));
        Ok(())
    }

    #[test]
    fn shared_bounds_keep_the_earliest_place_and_one_stream_creation() -> Result<()> {
        let member = |after| attempt::Evidence {
            issues: vec![],
            facts: "facts".into(),
            settings: "same".into(),
            hub: vec![attempt::Bound {
                stream: "EVT".into(),
                subject: "evt.roles.receipt".into(),
                created: Time::UNIX_EPOCH,
                after,
            }],
        };
        let merged = combined(vec![member(9), member(4), member(7)])?;
        assert_eq!(merged.hub, member(4).hub);
        let mut changed = member(7);
        changed.settings = "other".into();
        assert!(combined(vec![member(4), changed]).is_err());
        let mut remade = member(1);
        remade.hub[0].subject = "evt.builder.built".into();
        remade.hub[0].created = Time::from_timestamp(1, 0).unwrap();
        assert!(combined(vec![member(4), remade]).is_err());
        Ok(())
    }
}
