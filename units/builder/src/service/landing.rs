//! The decision can follow the landing before its artifact builds end.
//! Join both halves by the task. A closed task has no builds to wait for.
//! The same row remembers a place held for unpushed work across a restart.
use super::*;

pub(crate) const CLAIMS: &str = "doc.builder.artifact-owner.";
pub(super) const WAKE: &str = "doc.builder.artifact-change";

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
pub(super) fn landing(h: &dyn Hub, repo: &str, issue: u64) -> String {
    format!("{}{repo}.{issue}", prefix(h))
}

/// An artifact that a landing asks for.
pub(super) struct Artifact {
    pub(super) id: String,
    pub(super) unit: String,
    pub(super) asked: Value,
    part: String,
}

impl Artifact {
    /// Its `n`th ID, where another build has each one before.
    pub(super) fn renumber(&mut self, m: &Message, n: usize) {
        self.id = next_id(m, &format!("{}-{n}", self.part));
        self.asked["event"]["body"]["id"] = self.id.clone().into();
    }
}

/// The IDs that the artifacts of the landing `m` have, or get as things are.
pub(super) async fn artifact_ids(h: &dyn Hub, m: &Message) -> Result<Value> {
    let mut found = Vec::new();
    for mut artifact in artifacts(m)? {
        for n in 1.. {
            let row = json!({"id":artifact.id,"asked":artifact.asked});
            if h.host().is_none() || !ids::is_taken(h, &row).await? {
                break;
            }
            artifact.renumber(m, n);
        }
        found.push(artifact.id);
    }
    Ok(json!(found))
}

/// The artifacts of the landing `m`, in the order of its units.
pub(super) fn artifacts(m: &Message) -> Result<Vec<Artifact>> {
    let main = field(&m.body["merge"], "resulting_main")?;
    let about = m.env.about.as_ref().context("missing landing")?;
    let repo = about.repo.as_deref().context("no repository")?;
    let mut found = Vec::new();
    for unit in m.body["units"].as_array().context("no units")? {
        let name = field(unit, "unit")?;
        // Older landings name them. They run nowhere, so there is no artifact.
        if crate::unit::is_area(name) {
            continue;
        }
        let platforms = unit["platforms"].as_array().into_iter().flatten();
        for platform in platforms.filter_map(Value::as_str) {
            let (os, arch) = platform.split_once('-').context("bad platform")?;
            let part = format!("{name}-{platform}");
            let id = next_id(m, &part);
            let body = json!({"repo":repo,"id":id,"unit":name,"head":main,"purpose":"artifact","platform":os,"arch":if arch=="arm64"{"aarch64"}else{arch}});
            let asked = json!({"event":{"kind":m.env.kind,"id":m.env.id,"body":body}});
            found.push(Artifact {
                id,
                unit: name.to_owned(),
                asked,
                part,
            });
        }
    }
    Ok(found)
}

/// Whether both halves of the end are saved. Its cleanup can have begun then.
pub(super) fn whole(row: &Value) -> bool {
    row["ended"] == true && row["builds"].is_array()
}

/// Whether its cleanup has begun and is not over: it goes on by itself, or waits for the
/// operator.
pub(super) fn under_way(row: &Value) -> bool {
    whole(row) && row["done"] != true && row["unproven"] != true
}

/// A later end covers the earlier one, but not the builds that this one waits for.
fn extend(row: &mut Value, part: &Value) {
    for (k, v) in part.as_object().into_iter().flatten() {
        match (row[k].as_array_mut(), v.as_array()) {
            (Some(all), Some(more)) if k == "builds" => {
                let new: Vec<_> = more.iter().filter(|b| !all.contains(b)).cloned().collect();
                all.extend(new);
            }
            _ => row[k] = v.clone(),
        }
    }
}

/// Name the builds of `row` by the IDs that they got `instead`.
fn rename(row: &mut Value, instead: &Value) {
    for build in row["builds"].as_array_mut().into_iter().flatten() {
        if let Some(id) = build.as_str().and_then(|id| instead.get(id)) {
            *build = id.clone();
        }
    }
}

fn holds(row: &Value, part: &Value) -> bool {
    let mut both = row.clone();
    extend(&mut both, part);
    both == *row
}

fn older(part: &Value, row: &Value) -> bool {
    let (part, row) = (&part["end"], &row["end"]);
    part.is_object() && part["evt"] == row["evt"] && part["place"].as_u64() < row["place"].as_u64()
}

/// Add `part` of an end to the task's row. Once that is whole it stays what it is until it
/// is done, and `next` keeps what later ends tell meanwhile. `stands`: the place is there,
/// so what is done is to be done again.
pub(super) fn join(row: &mut Value, part: &Value, stands: bool) {
    let again = stands && row["done"] == true;
    if older(part, row) {
        if row["done"] != true {
            wait_for(row, part);
        }
        return;
    }
    if !again && holds(row, part) {
        return;
    }
    if again || row["unproven"] == true && part["end"].is_object() {
        // Nothing of the row is under way.
        let next = row["next"].take();
        renew(row, &next);
    }
    if row["done"] != true && !whole(row) {
        return extend(row, part);
    }
    if older(part, &row["next"]) {
        return wait_for(&mut row["next"], part);
    }
    extend(&mut row["next"], part);
    follow(row);
}

/// An end that comes late, after that of a later life, still names builds to wait for.
fn wait_for(row: &mut Value, part: &Value) {
    if row["builds"].is_array() && part["builds"].is_array() {
        extend(row, &json!({"builds":part["builds"]}));
    }
}

/// `next` takes the place of the row. The end of the row stays known as `past`.
fn renew(row: &mut Value, next: &Value) {
    let ended = if row["end"].is_object() {
        "end"
    } else {
        "past"
    };
    let (past, seq) = (row[ended].take(), row["ended_seq"].take());
    *row = json!({"repo":row["repo"],"issue":row["issue"]});
    if seq.is_u64() {
        row["ended_seq"] = seq;
    }
    if past.is_object() {
        row["past"] = past;
    }
    extend(row, next);
}

/// Once the row is done, the end that came after it takes its place.
pub(super) fn follow(row: &mut Value) -> bool {
    let next = row["done"] == true && whole(&row["next"]);
    if next {
        let of_next = row["next"].take();
        renew(row, &of_next);
    }
    next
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
    /// Each host announces its start before reading the others. Revisions in
    /// the builder bucket increase across keys. Of simultaneous contenders
    /// only the first can see no earlier announcement. A running build keeps
    /// the turn even when progress writes have raised its revision.
    pub(super) async fn unit_turn(&self, h: &dyn Hub, d: &Doc) -> Result<UnitTurn> {
        let r = &d.value;
        let claims = if r["landing"].is_u64() && h.host().is_some() {
            let held = self
                .artifact_claims
                .get_or_try_init(|| h.doc_hold(CLAIMS))
                .await?;
            Some(held.newest().await?)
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
            let candidate = json!({"host":selected.as_ref().unwrap_or(&self.lane.cfg.host),
                "unsupported":selected.is_none(), "asked":asked, "landing":issue, "landing_seq":seq});
            match h.doc_create(&name, candidate).await {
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
                    claim.value["host"] = here.clone().into();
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
                    claim.value["host"] = next.clone().into();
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
        self.save_end(h, repo, issue, part, false).await
    }

    /// `stands`: tree has a place of the life that ended.
    pub(super) async fn save_end(
        &self,
        h: &dyn Hub,
        repo: &str,
        issue: u64,
        mut part: Value,
        stands: bool,
    ) -> Result<()> {
        // Without `cleanup`: a removal under way holds that for as long as it takes, and
        // the service takes no build request until this event is handled (hgl-ai#6569).
        // The removal finds its row changed then, and is tried again.
        let name = landing(h, repo, issue);
        let instead = part["instead"].take();
        let ended_seq = part["ended_seq"].as_u64();
        if let Some(part) = part.as_object_mut() {
            part.remove("instead");
            part.remove("ended_seq");
        }
        loop {
            let old = h.doc_get(&name).await?;
            let had = old.as_ref().map(|r| r.value.clone());
            let mut row = old
                .as_ref()
                .map(|r| r.value.clone())
                .unwrap_or_else(|| json!({"repo":repo,"issue":issue}));
            ensure!(row.is_object(), "bad landing record");
            // A decision that came first could not know that an artifact got another ID.
            rename(&mut row, &instead);
            if let Some(next) = row.get_mut("next") {
                rename(next, &instead);
            }
            // The last end that this host heard of, also where its cleanup is still to come.
            let ended = row["ended_seq"].as_u64().max(ended_seq);
            join(&mut row, &part, stands);
            if ended.is_some() {
                row["ended_seq"] = ended.into();
            }
            let wrote = match old {
                Some(d) if had.as_ref() == Some(&row) => Ok(d.revision),
                Some(d) => h.doc_update(&name, row, d.revision).await,
                None => h.doc_create(&name, row).await,
            };
            match wrote {
                Ok(_) => {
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
        let over = life.is_null()
            || row.value["ended_seq"]
                .as_u64()
                .zip(life.as_u64())
                .is_some_and(|(ended, life)| ended > life);
        // The end can also be one that no decision told this host.
        Ok(over || self.life_over(h, r).await?)
    }

    /// Whether the life that the build `r` names has ended here. Tree knows it only where it
    /// had a place of that life, and nothing tells it of others without the danger that it
    /// removes a place that came meanwhile.
    pub(super) async fn life_over(&self, h: &dyn Hub, r: &Value) -> Result<bool> {
        let life = life_of(r);
        let Some(issue) = task_issue(r).filter(|_| life > 0 && !crate::lane::pooled(r)) else {
            return Ok(false);
        };
        let Some(row) = h.doc_get(&landing(h, field(r, "repo")?, issue)).await? else {
            return Ok(false);
        };
        let row = &row.value;
        for end in [&row["end"], &row["next"]["end"], &row["past"]] {
            if self.cutoff(h, end).await? >= Some(life) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Resume the saved landings. A listing that fails is tried again, also at the start.
    pub(super) async fn look_at_landings(&self, h: &dyn Hub) {
        if let Err(error) = self.resume_landings(h).await {
            tracing::warn!(%error, "listing the landings needs retry");
            self.retry_landing.notify_one();
        }
    }

    pub(super) async fn resume_landings(&self, h: &dyn Hub) -> Result<()> {
        for name in h.doc_keys(&prefix(h)).await? {
            let _lock = self.cleanup.lock().await;
            self.attempt_remove(h, &name).await;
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

    pub(super) async fn attempt_remove(&self, h: &dyn Hub, name: &str) {
        if let Err(error) = self.settle_end(h, name).await {
            tracing::warn!(%name,%error,"task cleanup needs retry");
            self.retry_landing.notify_one();
        }
    }

    async fn settle_end(&self, h: &dyn Hub, name: &str) -> Result<()> {
        while self.try_remove(h, name).await? {}
        Ok(())
    }

    // The override holds cleanup and tree has already removed this place.
    // Journal that fact before deleting files so recovery needs no second removal.
    pub(super) async fn finish_salvage(&self, h: &dyn Hub, repo: &str, issue: u64) -> Result<bool> {
        let name = landing(h, repo, issue);
        let Some(mut row) = h.doc_get(&name).await? else {
            return Ok(false);
        };
        if row.value["waiting_for_salvage"] != true {
            return Ok(false);
        }
        row.value["waiting_for_salvage"] = false.into();
        row.value["salvaged"] = true.into();
        h.doc_update(&name, row.value, row.revision).await?;
        self.settle_end(h, &name).await?;
        Ok(true)
    }

    /// Whether the row is that of a later end now, which is to be looked at too.
    // Every caller holds cleanup, including delivery of either event.
    async fn try_remove(&self, h: &dyn Hub, name: &str) -> Result<bool> {
        let Some(mut row) = h.doc_get(name).await? else {
            return Ok(false);
        };
        if ["done", "waiting_for_salvage", "unproven"]
            .iter()
            .any(|k| row.value[*k] == true)
        {
            return Ok(false);
        }
        let Some(builds) = row.value["builds"].as_array() else {
            return Ok(false);
        };
        let repo = field(&row.value, "repo")?;
        if row.value["ended"] != true {
            return Ok(false);
        }
        let issue = row.value["issue"].as_u64().context("missing issue")?;
        for id in builds {
            let Some(build) = h
                .doc_get(&key(id.as_str().context("bad artifact id")?))
                .await?
            else {
                self.retry_landing.notify_one();
                return Ok(false);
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
                return Ok(false);
            }
        }
        let removed = if row.value["salvaged"] == true {
            self.drop_task_outputs(h, repo, issue, &row.value["end"])
                .await
        } else {
            self.remove(h, repo, issue, &row.value["end"]).await
        };
        if let Err(e) = removed {
            let place = format!("{}={repo}={issue}", self.lane.cfg.host);
            if e.is::<Unproven>() {
                tracing::warn!(%name, %e, "the place {place} stays");
                row.value["unproven"] = true.into();
                h.doc_update(name, row.value, row.revision).await?;
                return Ok(false);
            }
            if !e.is::<crate::lane::LaterLife>() {
                if !e.is::<crate::lane::NotOnForge>() {
                    return Err(e);
                }
                tracing::warn!(%name, %e, "task cleanup waits for \
                    `hgl-ai build override tree-remove {place} --reason TEXT`, which saves the work");
                row.value["waiting_for_salvage"] = true.into();
                h.doc_update(name, row.value, row.revision).await?;
                return Ok(false);
            }
            // The task was opened again. The place and the results are the new life's.
        }
        row.value["done"] = true.into();
        let next = follow(&mut row.value);
        h.doc_update(name, row.value, row.revision).await?;
        Ok(next)
    }
}
