//! The decision can follow the landing before its artifact builds end.
//! Join both halves by the task. A closed task has no builds to wait for.
//! The same row remembers a place held for unpushed work across a restart.
use super::*;

pub(crate) const CLAIMS: &str = "doc.builder.artifact-owner.";
pub(super) const WAKE: &str = "doc.builder.artifact-change";

const CLAIMS_CHECK: &str = "artifact claims";

/// Let `host` have `claim`, before the claim is written again. For the host that has it
/// already, `since` keeps when it got it: the hub's time of the document is that of the
/// last write.
pub(super) fn assign(claim: &mut Doc, host: &str) {
    if claim.value["host"] != host {
        claim.value["host"] = host.into();
        claim.value["since"] = Value::Null;
    } else if claim.value["since"].is_null() {
        claim.value["since"] = json!(claim.created);
    }
}

/// Since when the host of `claim` has it.
fn assigned(claim: &Doc) -> hgl_ai_kit::Time {
    serde_json::from_value(claim.value["since"].clone()).unwrap_or(claim.created)
}

/// Whether `build`, the record under the ID of `claim`, is the build of that claim. Another
/// build can have the ID.
pub(super) fn is_build_of(build: &Value, claim: &Value) -> bool {
    ["asked", "landing"].iter().all(|k| build[*k] == claim[*k])
}

/// What [`Worker::watch_claims`] keeps from one look to the next. Its copies of the claims
/// and the builds are its own: a look that hangs with the worker's must not hold this one.
#[derive(Default)]
pub(super) struct ClaimAges {
    claims: Option<hgl_ai_kit::Held>,
    builds: Option<hgl_ai_kit::Held>,
    /// The late claims that the log has.
    told: BTreeSet<String>,
}

/// The documents under `prefix` now, by the copy in `held`, which the first call makes.
async fn newest(
    held: &mut Option<hgl_ai_kit::Held>,
    h: &dyn Hub,
    prefix: &str,
) -> Result<hgl_ai_kit::HeldDocs> {
    let held = match held {
        Some(held) => held,
        none => none.insert(h.doc_hold(prefix).await?),
    };
    Ok(held.newest().await?)
}

/// The election of a builder for the landed artifact `id`.
pub(crate) fn claim_doc(id: &str) -> String {
    format!("{CLAIMS}{id}")
}

// Cleanup belongs to a place on one host. The list it waits for is the
// entire landing on every host, including builds not submitted yet.
fn prefix(h: &dyn Hub) -> String {
    match h.host() {
        Some(host) => format!("doc.builder.retire.{host}."),
        None => "doc.builder.landing.".into(),
    }
}
fn landing(h: &dyn Hub, repo: &str, issue: u64) -> String {
    format!("{}{repo}.{issue}", prefix(h))
}

/// Add what an event told to a row, or to what came late for it.
fn add(row: &mut Value, part: &Value) -> Result<()> {
    if row.is_null() {
        *row = json!({});
    }
    let row = row.as_object_mut().context("bad landing record")?;
    row.extend(part.as_object().context("bad landing record")?.clone());
    Ok(())
}

/// The last end of the task of a row, 0 for none.
fn end_of(row: &Value) -> u64 {
    row["ended_seq"].as_u64().unwrap_or(0)
}

/// Whether the row `name` asks for the removal `by`. See [`Worker::end_is_due`].
fn asks_for(name: &str, by: &str) -> bool {
    by.rsplit_once('@').is_some_and(|(row, _)| row == name)
}

fn forget_removal(row: &mut Value) {
    if let Some(row) = row.as_object_mut() {
        row.remove("removing");
        row.remove("late");
    }
}

/// The build that is to replace an input of a release.
pub(super) struct Replacement {
    pub(super) id: String,
    /// While it has no record of its own: the document that saved it, and the build.
    saved: Option<(String, Value)>,
}

/// The replacement that `r` has saved, while no record in `rows` is that build. The
/// pointer is written first, and another build can have taken its ID.
fn unsubmitted<'a>(r: &'a Value, rows: &[Value]) -> Option<&'a Value> {
    let by = r["replaced"]["by"].as_str()?;
    let next = &r["replacement"];
    let host = next["host"].as_str()?;
    let submitted = rows
        .iter()
        .any(|v| v["id"] == by && same_build(v, next, host));
    (!submitted).then_some(next)
}

fn same_target(r: &Value, other: &Value) -> bool {
    ["repo", "unit", "platform", "arch"]
        .iter()
        .all(|k| r[*k] == other[*k])
}

/// Compare original landing deliveries, never the issue numbers, build ID
/// suffixes or the order in which builders happened to resume their queues.
pub(super) fn newer<'a>(r: &Value, rows: impl Iterator<Item = &'a Value>) -> Option<&'a str> {
    // Before landing_seq was recorded, only the second of the event
    // survives in next_id. Never break a tie by its random-looking suffix.
    let stamp = r["id"].as_str()?.get(..15)?;
    let later = |next: &Value| match (r["landing_seq"].as_u64(), next["landing_seq"].as_u64()) {
        (Some(a), Some(b)) => b > a,
        _ => next["id"]
            .as_str()
            .and_then(|id| id.get(..15))
            .is_some_and(|t| t > stamp),
    };
    if r["purpose"] != "artifact"
        || !r["landing"].is_u64()
        || !r["retry_of"].is_null()
        || !r["replaces"].is_null()
    {
        return None;
    }
    rows.filter(|next| {
        next["purpose"] == "artifact"
            && next["landing"].is_u64()
            && same_target(r, next)
            && next["retry_of"].is_null()
            && next["replaces"].is_null()
            && later(next)
            && next["status"] != "not-run"
    })
    .max_by_key(|next| next["landing_seq"].as_u64())
    .and_then(|next| next["id"].as_str())
}

pub(super) enum UnitTurn {
    Start,
    Wait(String),
    Superseded(String),
}

pub(super) fn starting_or_running(r: &Value) -> bool {
    r["status"] == "running" || r["status"] == "queued" && r["starting_unit"] == true
}

impl Worker {
    async fn claims(&self, h: &dyn Hub) -> Result<hgl_ai_kit::HeldDocs> {
        let held = self
            .artifact_claims
            .get_or_try_init(|| h.doc_hold(CLAIMS))
            .await?;
        Ok(held.newest().await?)
    }

    /// The claims for this host whose build has no record yet, by the ID of the build.
    async fn untaken(&self, h: &dyn Hub) -> Result<Vec<String>> {
        let claims = self.claims(h).await?;
        // Second, so that a claim that was just taken has its record here.
        let history = self.history(h).await?;
        let ids = claims.iter().filter_map(|(name, claim)| {
            let id = name.strip_prefix(CLAIMS)?;
            let own = claim.value["host"] == self.lane.cfg.host;
            (own && !history.contains_key(&key(id))).then(|| id.to_owned())
        });
        Ok(ids.collect())
    }

    /// Take the claims that another builder made for this one, and try again those that
    /// this one could not submit. The landing event may come here much later: a builder
    /// that has just joined first reads all earlier events (hgl-ai#6591).
    pub(super) async fn take_claims(&self, h: Bus) -> Result<()> {
        match self.untaken(h.as_ref()).await {
            Ok(ids) => {
                let names = ids.iter().map(|id| claim_doc(id));
                self.unsubmitted.lock().unwrap().extend(names);
            }
            Err(error) => tracing::warn!(%error, "listing the artifact claims needs retry"),
        }
        self.resume_artifacts(h, false).await
    }

    /// Look through the claims from time to time: the hub can lose no claim, but a wake can
    /// be missed.
    pub(super) async fn look_at_claims(&self, h: &Bus) {
        if h.host().is_none() {
            return std::future::pending().await;
        }
        loop {
            let waits = &self.lane.cfg.waits;
            waits.pause(h.clock().as_ref(), |w| w.claim_look).await;
            if let Err(error) = self.take_claims(h.clone()).await {
                tracing::warn!(%error, "taking the artifact claims needs retry");
            }
        }
    }

    /// Log each claim of this host that has no build after `waits.claim_late`, once, and keep
    /// what `health` says of them. It runs beside the looks that take claims and shares no
    /// copy or lock with them, so it also tells of one that hangs.
    pub(super) async fn watch_claims(&self, h: &Bus) {
        if h.host().is_none() {
            return std::future::pending().await;
        }
        let mut ages = ClaimAges::default();
        loop {
            for id in self.see_claims(h.as_ref(), &mut ages).await {
                tracing::warn!(%id, "a landed artifact for this host has no build after \
                    builder.waits.claim_late");
            }
            let waits = &self.lane.cfg.waits;
            waits.pause(h.clock().as_ref(), |w| w.claim_look).await;
        }
    }

    /// One look of [`Self::watch_claims`]: the claims that are late and not told yet. A
    /// hub that does not answer is waited for no longer than until the next look is due.
    pub(super) async fn see_claims(&self, h: &dyn Hub, ages: &mut ClaimAges) -> Vec<String> {
        use hgl_ai_kit::Check;
        let waits = &self.lane.cfg.waits;
        let clock = h.clock();
        let read = tokio::select! {
            read = self.waiting_claims(h, ages) => read,
            () = waits.pause(clock.as_ref(), |w| w.claim_look) => {
                Err(anyhow::anyhow!("the hub did not answer within builder.waits.claim_look"))
            }
        };
        let (check, new) = match read {
            Err(error) => {
                let why = format!("not known: {error}");
                let check = Check::warn(CLAIMS_CHECK, why, "check that the hub runs");
                (check, Vec::new())
            }
            Ok((waiting, late)) => {
                let check = match late.first() {
                    None => Check::ok(CLAIMS_CHECK, format!("{waiting} not started, none late")),
                    Some(first) => Check::warn(
                        CLAIMS_CHECK,
                        format!(
                            "{} of {waiting} landed artifacts for this host have no build after \
                             {}s (builder.waits.claim_late), first {first}",
                            late.len(),
                            waits.get().claim_late.as_secs()
                        ),
                        "see `hgl-ai build status ID`: a release waits for its packages; else \
                         read the builder's log",
                    ),
                };
                ages.told.retain(|id| late.contains(id));
                let new = late.into_iter().filter(|id| ages.told.insert(id.clone()));
                (check, new.collect())
            }
        };
        self.claims_seen.send_replace(Some(check));
        new
    }

    /// How many claims of this host have no build, and which of them wait for it longer than
    /// `waits.claim_late`, by the hub's times: a claim that is made or moved now is not late,
    /// however old its landing is.
    async fn waiting_claims(
        &self,
        h: &dyn Hub,
        ages: &mut ClaimAges,
    ) -> Result<(usize, Vec<String>)> {
        let here = &self.lane.cfg.host;
        let claims = newest(&mut ages.claims, h, CLAIMS).await?;
        // Second, so that a claim that was just taken has its record here. Read at each look:
        // a record can go again.
        let builds = newest(&mut ages.builds, h, PREFIX).await?;
        let mut waiting = Vec::new();
        for (name, claim) in claims.iter() {
            if let Some(id) = name.strip_prefix(CLAIMS)
                && claim.value["host"] == *here
                && !builds
                    .get(&key(id))
                    .is_some_and(|build| is_build_of(&build.value, &claim.value))
            {
                waiting.push((id.to_owned(), assigned(claim)));
            }
        }
        let count = waiting.len();
        if count > 0 {
            let now = alive::hub_now(h, here).await?;
            let limit = self.lane.cfg.waits.get().claim_late;
            waiting.retain(|(_, since)| (now - *since).to_std().is_ok_and(|age| age > limit));
        }
        Ok((count, waiting.into_iter().map(|(id, _)| id).collect()))
    }

    /// What the last look of [`Self::watch_claims`] found. It asks nothing of the hub.
    pub(super) fn claims_check(&self) -> hgl_ai_kit::Check {
        let seen = self.claims_seen.borrow().clone();
        seen.unwrap_or_else(|| hgl_ai_kit::Check::ok(CLAIMS_CHECK, "not looked at yet"))
    }

    /// Each host announces its start before reading the others. Revisions in
    /// the builder bucket increase across keys. Of simultaneous contenders
    /// only the first can see no earlier announcement. A running build keeps
    /// the turn even when progress writes have raised its revision.
    pub(super) async fn unit_turn(&self, h: &dyn Hub, d: &Doc) -> Result<UnitTurn> {
        let r = &d.value;
        let claims = if r["landing"].is_u64() && h.host().is_some() {
            Some(self.claims(h).await?)
        } else {
            None
        };
        // Read projections second. A claim retains its queued submission
        // forever, even after the projected build was cancelled or moved.
        let history = self.history(h).await?;
        let unprojected = claims
            .iter()
            .flat_map(|docs| docs.iter())
            .filter_map(|(name, doc)| {
                let id = name.strip_prefix(CLAIMS)?;
                let row = &doc.value["submission"];
                (row["status"] == "queued" && row["id"] == id && !history.contains_key(&key(id)))
                    .then_some(row)
            });
        let rows = history.values().map(|doc| &doc.value);
        if let Some(id) = newer(r, rows.chain(unprojected)) {
            return Ok(UnitTurn::Superseded(id.into()));
        }
        for other in history.values() {
            let v = &other.value;
            if v["host"] != r["host"]
                && v["id"] != r["id"]
                && crate::lane::pooled(v)
                && same_target(r, v)
                && starting_or_running(v)
                && (v["status"] == "running" || other.revision < d.revision)
            {
                return Ok(UnitTurn::Wait(field(v, "id")?.into()));
            }
        }
        Ok(UnitTurn::Start)
    }

    // A queued build or a claim has no checkout version yet. Its head
    // may still identify that version through a snapshot or Git history.
    async fn can_supply(
        &self,
        h: &dyn Hub,
        body: &Value,
        packages: &Value,
        platform: &str,
        producer: &Value,
    ) -> Result<bool> {
        if producer["purpose"] != "artifact"
            || producer["unit"] == "release"
            || producer["repo"] != body["repo"]
            || producer["platform"] != body["platform"]
            || producer["arch"] != body["arch"]
            || !producer["without"].is_null()
        {
            return Ok(false);
        }
        let Some(required) = packages[platform].as_object() else {
            return Ok(true);
        };
        let unit = field(producer, "unit")?;
        let Some(version) = required.get(unit).and_then(Value::as_str) else {
            return Ok(false);
        };
        if let Some(actual) = producer["version"].as_str() {
            return Ok(actual == version);
        }
        let Some(head) = producer["head"].as_str() else {
            return Ok(true);
        };
        if producer["head"] == body["head"] {
            return Ok(true);
        }
        // Missing comparison data is not proof of a different version.
        let actual = self.version_of(h, producer, head, platform).await?;
        Ok(actual.is_none_or(|actual| actual == version))
    }

    /// The version that `producer`, which has none yet, builds at `head`, where a
    /// snapshot or the Git history tells it.
    async fn version_of(
        &self,
        h: &dyn Hub,
        producer: &Value,
        head: &str,
        platform: &str,
    ) -> Result<Option<String>> {
        let unit = field(producer, "unit")?;
        if let Some(index) = self.package_snapshot(h, head).await?
            && let Some(actual) = index[platform][unit].as_str()
        {
            return Ok(Some(actual.to_owned()));
        }
        let sources = &self.lane.cfg.placement_sources;
        if let Some(src) = sources.get(field(producer, "repo")?)
            && crate::recipe::unit_ok(unit)
        {
            let lane = self.lane.clone();
            let (src, dir, head) = (src.clone(), crate::unit::dir(unit), head.to_owned());
            let found = tokio::task::spawn_blocking(move || lane.version_at(&src, &dir, &head));
            return Ok(found.await?.ok());
        }
        Ok(None)
    }

    /// The pending builds of other commits that are known to make a package that
    /// `packages`, the list of the commit of `body`, requires.
    pub(super) async fn coming_packages(
        &self,
        h: &dyn Hub,
        body: &Value,
        packages: &Value,
        rows: &[Value],
    ) -> Result<BTreeSet<String>> {
        let mut coming = BTreeSet::new();
        for r in rows {
            if !pending(r)
                || r["purpose"] != "artifact"
                || r["repo"] != body["repo"]
                || r["head"] == body["head"]
                || !r["without"].is_null()
            {
                continue;
            }
            let (Some(id), Some(unit), Some(os), Some(arch)) = (
                r["id"].as_str(),
                r["unit"].as_str(),
                r["platform"].as_str(),
                r["arch"].as_str(),
            ) else {
                continue;
            };
            let platform = format!("{os}-{arch}");
            let Some(required) = packages[&platform][unit].as_str() else {
                continue;
            };
            let version = match (r["version"].as_str(), r["head"].as_str()) {
                (Some(version), _) => Some(version.to_owned()),
                (None, Some(head)) => self.version_of(h, r, head, &platform).await?,
                (None, None) => None,
            };
            if version.as_deref() == Some(required) {
                coming.insert(id.to_owned());
            }
        }
        Ok(coming)
    }

    // Wait without holding the main tree, an execution slot or a queue
    // entry. An elected producer may not have projected its build yet.
    pub(super) async fn awaiting_packages(
        &self,
        h: &dyn Hub,
        body: &Value,
        packages: &Value,
        rows: &[Value],
    ) -> Result<bool> {
        let platform = format!("{}-{}", field(body, "platform")?, field(body, "arch")?);
        for row in rows {
            if pending(row) && self.can_supply(h, body, packages, &platform, row).await? {
                return Ok(true);
            }
            if let Some(next) = unsubmitted(row, rows)
                && self.can_supply(h, body, packages, &platform, next).await?
                && !self.is_gone(h, field(next, "host")?).await?
            {
                return Ok(true);
            }
        }
        let submitted: BTreeSet<_> = rows.iter().filter_map(|r| r["id"].as_str()).collect();
        for name in h.doc_keys(CLAIMS).await? {
            if let Some(id) = name.strip_prefix(CLAIMS)
                && !submitted.contains(id)
                && let Some(d) = h.doc_get(&name).await?
                && self
                    .can_supply(h, body, packages, &platform, asked_body(&d.value["asked"]))
                    .await?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// A build of this host that replaces an input of the release `r` and is pending, or
    /// saved and not submitted yet. The input itself counts for nothing any more, so the
    /// release cannot be packed yet, unless another package of the same version is here.
    pub(super) async fn replaced_input(
        &self,
        h: &dyn Hub,
        r: &Value,
    ) -> Result<Option<Replacement>> {
        self.replaced_among(h, r, &records(h).await?).await
    }

    /// [`Self::replaced_input`] by the records `rows`.
    pub(super) async fn replaced_among(
        &self,
        h: &dyn Hub,
        r: &Value,
        rows: &[Value],
    ) -> Result<Option<Replacement>> {
        let find = |id: &str| rows.iter().find(|v| v["id"] == id);
        // `fresh` marks the build that did the work, which can be a gate that `v` reused.
        let marked = |v: &Value| {
            [v["id"].as_str(), Some(work(v))]
                .into_iter()
                .flatten()
                .filter_map(find)
                .find(|v| v["replaced"]["by"].is_string())
        };
        let (os, arch) = (field(r, "platform")?, field(r, "arch")?);
        let platform = format!("{os}-{arch}");
        let packed = |unit: &Value, version: &Value| {
            version.is_string()
                && rows.iter().any(|v| {
                    v["unit"] == *unit
                        && v["version"] == *version
                        && package_available(rows.iter(), v, r, &self.lane.cfg.host, os, arch)
                        && self.has_package(work(v))
                })
        };
        let mut packages = None;
        for old in rows.iter().filter(|v| v["host"] == r["host"]) {
            let mut seen = BTreeSet::new();
            let mut last = old;
            let mut saved = None;
            while let Some(from) = marked(last)
                && let Some(by) = from["replaced"]["by"].as_str()
                && seen.insert(by)
            {
                if let Some(next) = unsubmitted(from, rows) {
                    saved = Some((key(field(from, "id")?), next.clone()));
                    last = next;
                    break;
                }
                let Some(next) = find(by) else { break };
                last = next;
            }
            // The new build of a gate itself makes no package.
            if seen.is_empty() || !pending(last) || last["purpose"] != "artifact" {
                continue;
            }
            if packages.is_none() {
                packages = Some(
                    match self.placement_data(h, asked_body(&r["asked"])).await {
                        Ok(data) => data.packages,
                        Err(error) if is_away(&error) => return Err(error),
                        // The checkout tells what is wrong with it.
                        Err(_) => Value::Null,
                    },
                );
            }
            let packages = packages.as_ref().unwrap();
            let needed = packages[&platform]
                .get(field(old, "unit")?)
                .unwrap_or(&old["version"]);
            if self.can_supply(h, r, packages, &platform, old).await?
                && !packed(&old["unit"], needed)
            {
                let id = field(last, "id")?.to_owned();
                return Ok(Some(Replacement { id, saved }));
            }
        }
        Ok(None)
    }

    /// Wait until [`Self::replaced_input`] can have another answer than `input`.
    pub(super) async fn replacement_changed(
        &self,
        h: &dyn Hub,
        input: &Replacement,
        stop: &tokio::sync::Notify,
    ) -> Result<()> {
        // Each watch gives the current revision first, so no write is missed.
        let mut builds = h.doc_watch(&key(&input.id)).await?;
        let Some((from, next)) = &input.saved else {
            loop {
                tokio::select! {
                    () = stop.notified() => return Ok(()),
                    row = builds.next() => {
                        if !pending(&row.context("build stream ended")??.value) {
                            return Ok(());
                        }
                    }
                }
            }
        };
        let mut marks = h.doc_watch(from).await?;
        loop {
            tokio::select! {
                () = stop.notified() => return Ok(()),
                row = builds.next() => {
                    let row = row.context("build stream ended")??.value;
                    // Not where another build has the ID: the mark then gets a new one.
                    if same_build(&row, next, &self.lane.cfg.host) {
                        return Ok(());
                    }
                }
                row = marks.next() => {
                    let row = row.context("build stream ended")??.value;
                    if row["replaced"]["by"] != input.id.as_str() {
                        return Ok(());
                    }
                }
            }
        }
    }

    pub(super) async fn place_artifact(
        &self,
        h: Bus,
        id: &str,
        issue: u64,
        asked: Value,
        seq: u64,
    ) -> Result<()> {
        let name = claim_doc(id);
        if h.doc_get(&name).await?.is_none() {
            let selected = if let Some(old) = h.doc_get(&key(id)).await? {
                // The caller goes on to the next ID, at each delivery the same one.
                ensure!(old.value["asked"] == asked, IdTaken);
                ensure!(old.value["landing"] == issue, "artifact of another landing");
                Some(field(&old.value, "host")?.to_owned())
            } else {
                self.select(h.as_ref(), asked_body(&asked), None, None)
                    .await?
            };
            let here = &self.lane.cfg.host;
            let owner = selected.as_ref().unwrap_or(here);
            let candidate = json!({"host":owner,
                "unsupported":selected.is_none(), "asked":asked, "landing":issue, "landing_seq":seq});
            match h.doc_create(&name, candidate).await {
                // Its owner may not have come to this landing yet.
                Ok(_) if owner != here => {
                    if let Err(error) = owner::replace(h.as_ref(), WAKE, json!({})).await {
                        tracing::warn!(%name, %error, "claim wake failed, its owner looks again");
                    }
                }
                Ok(_) | Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
        self.submit_owned(h, &name, &asked, issue).await
    }

    // Commit the entire queue entry (or terminal result) on the same
    // revision as the election. The build key is an idempotent projection
    // of that decision, including after a crash between the two writes.
    pub(super) async fn submit_owned(
        &self,
        h: Bus,
        name: &str,
        asked: &Value,
        issue: u64,
    ) -> Result<()> {
        let body = asked_body(asked);
        let id = field(body, "id")?;
        let here = &self.lane.cfg.host;
        loop {
            let mut claim = h.doc_get(name).await?.context("lost artifact claim")?;
            ensure!(
                claim.value["asked"] == *asked && claim.value["landing"] == issue,
                "artifact id collision"
            );
            // The ID may have been kept for another build before this claim was there. Nobody
            // has begun this one then: each looks here first.
            let row = json!({"id":id,"asked":asked});
            let record = h.doc_get(&key(id)).await?;
            let other = record.is_some_and(|d| d.value["asked"] != *asked);
            if other || !ids::keeps(h.as_ref(), &row).await? {
                ids::withdraw(h.as_ref(), &row).await?;
                match h.doc_delete(name, claim.revision).await {
                    Ok(()) => return Err(IdTaken.into()),
                    Err(HubError::Conflict { .. }) => continue,
                    Err(e) => return Err(e.into()),
                }
            }
            let owner = field(&claim.value, "host")?;
            if let Some(row) = claim.value.get("submission") {
                ensure!(
                    row["host"] == owner
                        && row["asked"] == *asked
                        && row["id"] == id
                        && row["landing"] == issue
                        && row["purpose"] == "artifact"
                        && row["repo"] == body["repo"]
                        && row["unit"] == body["unit"]
                        && row["head"] == body["head"]
                        && row["platform"] == body["platform"]
                        && row["arch"] == body["arch"]
                        && if claim.value["unsupported"] == true {
                            unplaced(row)
                        } else {
                            row["status"] == "queued"
                        },
                    "invalid artifact submission"
                );
            }
            if let Some(d) = h.doc_get(&key(id)).await? {
                if d.value["asked"] != *asked {
                    continue;
                }
                ensure!(d.value["landing"] == issue, "artifact of another landing");
                if d.value["host"] != claim.value["host"]
                    && h.doc_get(name)
                        .await?
                        .is_some_and(|current| current.revision != claim.revision)
                {
                    continue;
                }
                // The claim keeps the builder that submitted it. Its build can move later.
                ensure!(
                    d.value["host"] == claim.value["host"] || had(&d.value, owner),
                    "wrong artifact owner"
                );
                if d.value["host"] == *here && d.value["status"] == "queued" {
                    // The create may have succeeded just before a lost reply.
                    self.start_claimed(h, id, name).await?;
                } else if unplaced(&d.value) && d.value["published"] != true {
                    // Whoever finds it finishes it: its reporter may be gone.
                    publish(h.as_ref(), &d.value, &self.lane).await?;
                    self.artifact_ended(h.as_ref(), id).await?;
                }
                return Ok(());
            }
            if let Some(submission) = claim.value.get("submission") {
                // Queued work is its owner's. An end without any builder is not work.
                if owner != here && !unplaced(submission) {
                    return Ok(());
                }
                match h.doc_create(&key(id), submission.clone()).await {
                    Err(HubError::Conflict { .. }) => continue,
                    Err(e) => {
                        self.retry_claim(name);
                        return Err(e.into());
                    }
                    Ok(_) if unplaced(submission) => {
                        publish(h.as_ref(), submission, &self.lane).await?;
                        self.artifact_ended(h.as_ref(), id).await?;
                    }
                    Ok(_) => self.start_claimed(h, id, name).await?,
                }
                return Ok(());
            }
            // A peer may have elected us from stale directory reports.
            // Recheck even if a concurrent worker already repaired them.
            if owner == here {
                self.refresh_inputs(h.as_ref(), body).await?;
            }
            let unplaced = claim.value["unsupported"] == true;
            if owner == here
                || unplaced
                || self
                    .select(h.as_ref(), body, None, Some(owner))
                    .await?
                    .is_none()
            {
                let placement = self
                    .recheck_claim(h.as_ref(), body, (!unplaced).then_some(owner))
                    .await?;
                if matches!(placement, routing::Placement::AwaitingPackages(_)) {
                    self.retry_claim(name);
                    return Ok(());
                }
                // Settle it in one write. A builder that comes back finds the
                // claim taken, and only `again` places the build anew.
                if let routing::Placement::Away(builder, reason) = &placement {
                    let mut r = self.initial(h.as_ref(), id, asked.clone());
                    r["landing"] = issue.into();
                    routing::away(h.as_ref(), &mut r, builder, reason);
                    assign(&mut claim, here);
                    claim.value["unsupported"] = true.into();
                    claim.value["submission"] = r;
                    match h.doc_update(name, claim.value, claim.revision).await {
                        Ok(_) | Err(HubError::Conflict { .. }) => continue,
                        Err(e) => return Err(e.into()),
                    }
                }
                let selected = placement.host();
                let next = selected.as_ref().unwrap_or(here);
                if next != owner || claim.value["unsupported"] != selected.is_none() {
                    assign(&mut claim, next);
                    claim.value["unsupported"] = selected.is_none().into();
                    match h.doc_update(name, claim.value, claim.revision).await {
                        Ok(_) => owner::replace(h.as_ref(), WAKE, json!({})).await?,
                        Err(HubError::Conflict { .. }) => continue,
                        Err(e) => return Err(e.into()),
                    };
                    continue;
                }
            }

            // Reselection may have found the same peer eligible again.
            if owner != here {
                self.retry_claim(name);
                return Ok(());
            }
            let mut r = self.initial(h.as_ref(), id, asked.clone());
            r["landing"] = issue.into();
            if let Some(seq) = claim.value.get("landing_seq") {
                r["landing_seq"] = seq.clone();
            }
            let unavailable = claim.value["unsupported"] == true;
            if unavailable {
                self.end_unsupported(h.as_ref(), &mut r).await?;
            }
            assign(&mut claim, here);
            claim.value["submission"] = r;
            match h.doc_update(name, claim.value, claim.revision).await {
                Ok(_) | Err(HubError::Conflict { .. }) => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }

    async fn start_claimed(&self, h: Bus, id: &str, name: &str) -> Result<()> {
        let started = self.start_queued(h, id).await;
        if started.is_err() {
            self.retry_claim(name);
        }
        started
    }

    fn retry_claim(&self, name: &str) {
        self.unsubmitted.lock().unwrap().insert(name.into());
        self.retry_landing.notify_one();
    }

    pub(super) async fn resume_artifacts(&self, h: Bus, startup: bool) -> Result<()> {
        let names = if startup {
            h.doc_keys(CLAIMS).await?
        } else {
            std::mem::take(&mut *self.unsubmitted.lock().unwrap())
                .into_iter()
                .collect()
        };
        for name in names {
            let result = async {
                // It went back, as its ID is another build's. The landing makes a new one.
                let Some(d) = h.doc_get(&name).await? else {
                    return Ok(());
                };
                let issue = d.value["landing"].as_u64().context("missing landing")?;
                self.submit_owned(h.clone(), &name, &d.value["asked"], issue)
                    .await
            }
            .await;
            if let Err(error) = result
                && !error.is::<IdTaken>()
            {
                tracing::warn!(%name,%error,"artifact submission needs retry");
                self.retry_claim(&name);
            }
        }
        Ok(())
    }

    pub(super) async fn record_landing(
        &self,
        h: &dyn Hub,
        repo: &str,
        issue: u64,
        part: Value,
    ) -> Result<()> {
        // Without `cleanup`: a removal holds that for as long as tree takes, and the service
        // takes no request until this event is handled (hgl-ai#6569).
        let name = landing(h, repo, issue);
        loop {
            let old = h.doc_get(&name).await?;
            let mut row = old
                .as_ref()
                .map(|r| r.value.clone())
                .unwrap_or_else(|| json!({"repo":repo,"issue":issue}));
            // A task that was opened again ends again, also after the cleanup of its first life.
            let ended = row["ended_seq"].as_u64().max(part["ended_seq"].as_u64());
            if row["done"] == true || row["waiting_for_salvage"] == true {
                // An earlier try to write this can have left it. No removal follows.
                self.due.settled(|by| asks_for(&name, by));
                if row["ended_seq"].as_u64() == ended {
                    return Ok(());
                }
                row["ended_seq"] = ended.into();
                match h
                    .doc_update(&name, row, old.context("lost landing")?.revision)
                    .await
                {
                    Ok(_) => return Ok(()),
                    Err(HubError::Conflict { .. }) => continue,
                    Err(e) => return Err(e.into()),
                }
            }
            // Its removal has begun and is by what the row said then. This part comes after it.
            let into = match row["removing"] == true {
                true => &mut row["late"],
                false => &mut row,
            };
            add(into, &part)?;
            let ends = row["ended"] == true;
            if ended.is_some() {
                row["ended_seq"] = ended.into();
            }
            let ended_seq = end_of(&row);
            // Before the write, as its answer can be lost: a build that is asked for before
            // the event comes again is behind this end too.
            if ends {
                self.end_is_due(&name, repo, issue, ended_seq);
            }
            let wrote = match old {
                Some(d) => h.doc_update(&name, row, d.revision).await,
                None => h.doc_create(&name, row).await,
            };
            match wrote {
                Ok(_) => {
                    // Again: a look at the row from before the write can have been the last.
                    if ends {
                        self.end_is_due(&name, repo, issue, ended_seq);
                    }
                    self.clean_up(h, &name).await;
                    return Ok(());
                }
                Err(HubError::Conflict { .. }) => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// The cleanup of a saved row that may be due. `start` does it beside the requests,
    /// which the service takes one at a time.
    async fn clean_up(&self, h: &dyn Hub, name: &str) {
        if self.own.lock().unwrap().is_some() {
            self.landed.notify_one();
            return;
        }
        let _lock = self.cleanup.lock().await;
        // The next builder looks at the landing once it finds the build let go.
        if !self.handed_over() {
            self.attempt_remove(h, name).await;
        }
    }

    /// Whether the task of the build `r` has ended, so that this builder's own cleanup would
    /// have ended the build. A landed artifact outlasts its task. An ask that names a life is
    /// of a task that was opened again, by the event at that place in EVT: only an end after
    /// that place is the end of that life.
    pub(super) async fn task_over(&self, h: &dyn Hub, r: &Value) -> Result<bool> {
        let Some(issue) = task_issue(r).filter(|_| r["landing"].is_null()) else {
            return Ok(false);
        };
        let row = h.doc_get(&landing(h, field(r, "repo")?, issue)).await?;
        let Some(row) = row.filter(|d| d.value["ended"] == true) else {
            return Ok(false);
        };
        let life = &asked_body(&r["asked"])["life"];
        Ok(life.is_null()
            || row.value["ended_seq"]
                .as_u64()
                .zip(life.as_u64())
                .is_some_and(|(ended, life)| ended > life))
    }

    /// Resume the saved landings. A listing that fails is tried again, also at the start.
    pub(super) async fn look_at_landings(&self, h: &dyn Hub) {
        if let Err(error) = self.resume_landings(h).await {
            tracing::warn!(%error, "listing the landings needs retry");
            self.retry_landing.notify_one();
        }
    }

    /// The row `name` asks for a removal by the end `ended_seq`. Without `start` the event
    /// itself waits for it.
    fn end_is_due(&self, name: &str, repo: &str, issue: u64, ended_seq: u64) {
        if self.own.lock().unwrap().is_some() {
            let by = format!("{name}@{ended_seq}");
            self.due.add(&by, (repo.into(), Some(issue)), ended_seq);
        }
    }

    /// The last end of the task of `place` that is known here, 0 for none.
    pub(super) async fn last_end(&self, h: &dyn Hub, place: &owner::Place) -> Result<u64> {
        let (repo, Some(issue)) = place else {
            return Ok(0);
        };
        let row = h.doc_get(&landing(h, repo, *issue)).await?;
        Ok(row.map_or(0, |d| end_of(&d.value)))
    }

    /// The build `r` that a former start left can come behind a removal by a landing row. It
    /// waits for the first try of it, also where the row still has to be written: the event
    /// then comes again.
    pub(super) fn put_behind_landings(&self, h: &dyn Hub, r: &Value) {
        let mark = &r[behind::BEHIND];
        let rows = prefix(h);
        for by in mark["by"].as_array().into_iter().flatten() {
            if let Some(by) = by.as_str().filter(|by| pending(r) && by.starts_with(&rows))
                && let Some(ended_seq) = by.rsplit_once('@').and_then(|(_, n)| n.parse().ok())
            {
                self.due.add(by, owner::place(r), ended_seq);
            }
        }
    }

    pub(super) async fn resume_landings(&self, h: &dyn Hub) -> Result<()> {
        for name in h.doc_keys(&prefix(h)).await? {
            let _lock = self.cleanup.lock().await;
            let last = self.due.last();
            // Only the ends that the row has by now are tried here. The write of a later one
            // can have failed, and its event comes again.
            let known = match self.due.has(|by| asks_for(&name, by)) {
                true => Some(h.doc_get(&name).await?.map_or(0, |d| end_of(&d.value))),
                false => None,
            };
            if self.attempt_remove(h, &name).await
                && let Some(known) = known
            {
                self.due.over(last, known, |by| asks_for(&name, by));
            }
        }
        Ok(())
    }
    pub(super) async fn artifact_ended(&self, h: &dyn Hub, id: &str) -> Result<()> {
        let build = get(h, id).await?;
        if let Some(issue) = build.value["landing"].as_u64() {
            let repo = field(&build.value, "repo")?;
            if h.host().is_some()
                && let Err(error) =
                    owner::replace(h, WAKE, json!({"repo":repo, "issue":issue})).await
            {
                tracing::warn!(%error, "completion wake failed, pending joins will retry");
            }
            self.clean_up(h, &landing(h, repo, issue)).await;
        }
        Ok(())
    }

    /// `false`: tree has removed the place, and the row does not say so yet.
    async fn attempt_remove(&self, h: &dyn Hub, name: &str) -> bool {
        let Err(error) = self.try_remove(h, name).await else {
            return true;
        };
        tracing::warn!(%name, error = %format!("{error:#}"), "task cleanup needs retry");
        self.retry_landing.notify_one();
        !error.is::<behind::Unsaved>()
    }

    // The override holds cleanup and tree has already removed this place.
    // Journal that fact before deleting files so recovery needs no second removal.
    pub(super) async fn finish_salvage(&self, h: &dyn Hub, repo: &str, issue: u64) -> Result<bool> {
        let name = landing(h, repo, issue);
        loop {
            let Some(mut row) = h.doc_get(&name).await? else {
                return Ok(false);
            };
            if row.value["waiting_for_salvage"] != true {
                return Ok(false);
            }
            row.value["waiting_for_salvage"] = false.into();
            row.value["salvaged"] = true.into();
            match h.doc_update(&name, row.value, row.revision).await {
                Ok(_) => break,
                // An event has told of another end of the task.
                Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
        self.try_remove(h, &name).await?;
        Ok(true)
    }

    // Every caller holds cleanup, including delivery of either event.
    async fn try_remove(&self, h: &dyn Hub, name: &str) -> Result<()> {
        let Some(mut row) = h.doc_get(name).await? else {
            return Ok(());
        };
        if row.value["done"] == true || row.value["waiting_for_salvage"] == true {
            return Ok(());
        }
        // A removal that did not succeed, or was cut short. Now its row counts as it is.
        if row.value["removing"] == true {
            let row = &mut row.value;
            let mut late = row["late"].take();
            if let Some(late) = late.as_object_mut() {
                // The row has the last one.
                late.remove("ended_seq");
            }
            if late.is_object() {
                add(row, &late)?;
            }
            forget_removal(row);
        }
        let Some(builds) = row.value["builds"].as_array() else {
            return Ok(());
        };
        let repo = field(&row.value, "repo")?;
        if row.value["ended"] != true {
            return Ok(());
        }
        let issue = row.value["issue"].as_u64().context("missing issue")?;
        for id in builds {
            let Some(build) = h
                .doc_get(&key(id.as_str().context("bad artifact id")?))
                .await?
            else {
                self.retry_landing.notify_one();
                return Ok(());
            };
            if h.host().is_some() {
                let claim = h
                    .doc_get(&format!("{CLAIMS}{}", field(&build.value, "id")?))
                    .await?
                    .context("lost artifact claim")?;
                ensure!(
                    claim.value["asked"] == build.value["asked"]
                        && claim.value["landing"] == issue
                        && build.value["landing"] == issue,
                    "wrong landing artifact"
                );
            }
            // It ended while its builders were away, or its builder is gone since. Once all
            // that could still run it are retired, no retry can use the place.
            let r = &build.value;
            if r["status"] == "not-run" && r["superseded_by"].is_string() {
                continue;
            }
            let left = r["away"].is_string()
                || r["status"] == "not-run" && self.is_gone(h, field(r, "host")?).await?;
            let over = left && !self.can_retry(h, r).await?;
            if !judged(&build.value)
                && build.value["not_run_cause"] != "no-builder"
                && !over
                && !records(h).await?.iter().any(|r| {
                    r["retry_of"] == *id && r["landing"] == build.value["landing"] && judged(r)
                })
            {
                // The result may be saved even if its wake never arrives.
                self.retry_landing.notify_one();
                return Ok(());
            }
        }
        // From here on no event changes what the removal is by. One that came since the row
        // was read makes this write fail, and the row is looked at again.
        let mut begun = row.value.clone();
        begun["removing"] = true.into();
        match h.doc_update(name, begun, row.revision).await {
            Ok(_) => {}
            Err(HubError::Conflict { .. }) => return Box::pin(self.try_remove(h, name)).await,
            Err(e) => return Err(e.into()),
        }
        if row.value["salvaged"] == true {
            self.drop_task_outputs(h, repo, issue).await?;
        } else if let Err(e) = self.remove(h, repo, issue, end_of(&row.value)).await {
            if !e.is::<crate::lane::NotOnForge>() {
                return Err(e);
            }
            let place = format!("{}={repo}={issue}", self.lane.cfg.host);
            tracing::warn!(%name, %e, "task cleanup waits for \
                `hgl-ai build override tree-remove {place} --reason TEXT`, which saves the work");
            return self.end_removal(h, name, "waiting_for_salvage").await;
        }
        let ended = self.end_removal(h, name, "done").await;
        ended.context(behind::Unsaved)
    }

    /// Save how the removal ended. What events told meanwhile came too late for it, but for
    /// `ended_seq`.
    async fn end_removal(&self, h: &dyn Hub, name: &str, how: &str) -> Result<()> {
        loop {
            let mut row = h.doc_get(name).await?.context("lost landing")?;
            forget_removal(&mut row.value);
            row.value[how] = true.into();
            match h.doc_update(name, row.value, row.revision).await {
                Ok(_) => return Ok(()),
                Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
}
