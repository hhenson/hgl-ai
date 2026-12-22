//! A verdict names the work. Never carry a cached "passed" bit across a check.
use super::*;

#[derive(Default, Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct Entry {
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(default)]
    pub builds: Map<String, String>,
    #[serde(default)]
    pub runs: Map<String, String>,
}
#[derive(Default, Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct Release {
    pub units: Map<String, Entry>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Plan {
    #[serde(flatten)]
    pub release: Release,
    pub landed: Map<String, Map<String, Vec<String>>>,
    pub wanted: Map<String, String>,
    // Unlike a roll request, only a landing changes the tree a package saw.
    pub main_versions: Map<String, String>,
    pub release_inputs: Map<String, Map<String, String>>,
    // Unit and version to the platforms on which an artifact's own record
    // names its landing. `landed` has every platform of a gate, so a part of
    // one never goes there. See `recover_inputs`.
    #[serde(skip_serializing_if = "Map::is_empty")]
    pub recovered: Map<String, Map<String, Set<String>>>,
    pub builds: Map<String, Artifact>,
    // Latest release attempt per build, including attempts awaiting retry.
    // Only a verdict can supply evidence for the selected attempt.
    pub runs: Map<String, String>,
    pub verdicts: Map<String, String>,
    // A not-run or queued retry displaced by a later attempt has no
    // verdict to keep replay or upgrade from promoting it again.
    #[serde(skip_serializing_if = "Set::is_empty")]
    pub superseded_runs: Set<String>,
    pub retries: Map<String, String>,
    pub retried: Map<String, String>,
    // An artifact retry may finish after a newer producer attempt. Keep
    // its dispatch order until the first result establishes its identity.
    #[serde(skip_serializing_if = "Map::is_empty")]
    pub build_dispatches: Map<String, u64>,
    // Gate and Ready retries are not landed artifacts. Track their exact
    // dispatches and terminal events separately from the artifact index.
    #[serde(skip_serializing_if = "Map::is_empty")]
    pub side_attempts: Map<String, Option<String>>,
    // Exact build/run that needs fresh evidence -> work that prevented
    // retry. A self-reference records a permanent "still in force" reply.
    #[serde(skip_serializing_if = "Map::is_empty")]
    pub waiting: Map<String, String>,
    pub up: Map<String, Map<String, Value>>,
    pub drains: Map<String, Map<u64, Value>>,
    pub asks: Map<String, Roll>,
    // Requests that ended without their roll, the newest ones.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub closed: Vec<Closed>,
    // The figures of the host file in force, and why it was not taken.
    pub requests: Requests,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settings_error: Option<String>,
    // Signed orders from elsewhere. Our own carry a sequence instead.
    pub seen: Set<String>,
    // Absent only in a set that an older service wrote. See `load`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fences: Option<prune::Fences>,
    // Sequence of the newest order this service signed.
    pub orders: u64,
    pub flight: Option<Flight>,
    pub blocked: Option<String>,
    // Last admission failure for each unit, including while another rolls.
    #[serde(skip_serializing_if = "Map::is_empty")]
    pub stalled: Map<String, String>,
    // What each unit that rolls consumes and no version in use provides. It
    // holds no roll: its provider can still be to come.
    #[serde(skip_serializing_if = "Map::is_empty")]
    pub unprovided: Map<String, Unprovided>,
    // The newest event taken. An older one can still come: `unskip` gives it
    // at its first place. `places` decides what such an event may change.
    pub seq: u64,
    // Absent only in a set that an older service wrote. See `load`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub places: Option<Places>,
    pub tick: String,
    pub last_round: String,
    pub main: String,
    pub health: crate::restart::FleetHealth,
}
/// The place in the event stream of the event behind each fact. An event
/// changes a fact only from a later place, so the order in which events come
/// does not matter and a copy changes nothing.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Places {
    main: u64,
    tick: u64,
    // Unit to its version to where that landed.
    pub(crate) landings: Map<String, Map<String, u64>>,
    // Unit to the landing, or the roll that was taken after it.
    wanted: Map<String, u64>,
    main_versions: Map<String, u64>,
    // Build or run to the event that gave its evidence.
    pub(crate) builds: Map<String, u64>,
    pub(crate) verdicts: Map<String, u64>,
    // Run to its first event or its dispatch. The latest one counts.
    pub(crate) runs: Map<String, u64>,
}
// True if the event at `at` is the first or a later one for the fact.
fn advance(places: &mut Map<String, u64>, key: &str, at: u64) -> bool {
    match places.get_mut(key) {
        Some(place) if *place >= at => false,
        Some(place) => {
            *place = at;
            true
        }
        None => {
            places.insert(key.into(), at);
            true
        }
    }
}

#[derive(Serialize, Deserialize, Debug)]
pub struct Artifact {
    pub unit: String,
    pub version: String,
    pub platform: String,
    pub without: Vec<String>,
    pub passed: bool,
    pub evidence: String,
    pub seq: u64,
}
impl Artifact {
    pub(crate) fn from_summary(b: &Value, seq: u64) -> Self {
        Self {
            unit: string(&b["unit"]).into(),
            version: b["version"]
                .as_str()
                .unwrap_or_else(|| string(&b["head"]))
                .into(),
            platform: platform(b),
            without: b["without"]
                .as_str()
                .map(String::from)
                .into_iter()
                .collect(),
            passed: b["status"] == "pass",
            evidence: counted_key(b, build_key(b)),
            seq,
        }
    }
}
#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct Roll {
    pub unit: String,
    pub version: String,
    pub prior: Option<String>,
    pub signed: Option<SignedOrder>,
    pub force: Option<String>,
    #[serde(default)]
    pub builds: Map<String, String>,
    // When it was taken, or last gave an order. See `Requests::wait`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub since: String,
    // The version that was wanted before an ordinary request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instead_of: Option<String>,
}
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Closed {
    pub id: String,
    pub unit: String,
    pub version: String,
    pub reason: String,
    pub at: String,
}
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Flight {
    pub signed: SignedOrder,
    pub prior_build: String,
    pub platform: String,
    pub without: Vec<String>,
    pub force: Option<String>,
    pub request: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proof: Option<String>,
}
impl Flight {
    pub fn op(&self) -> &Operation {
        &self.signed.order.operation
    }
    pub fn id(&self) -> &str {
        &self.signed.order.id
    }
}

pub fn platform(b: &Value) -> String {
    let arch = match string(&b["arch"]) {
        "aarch64" => "arm64",
        a => a,
    };
    format!("{}-{arch}", string(&b["platform"]))
}

impl Plan {
    pub async fn load(h: &dyn Hub) -> Result<(Self, Revision)> {
        match h.doc_get(SET).await? {
            Some(d) => {
                let mut p: Self = serde_json::from_value(d.value)?;
                p.fence_legacy();
                p.place_legacy();
                Ok((p, d.revision))
            }
            None => {
                let p = Self {
                    fences: Some(Default::default()),
                    places: Some(Default::default()),
                    ..Self::default()
                };
                Ok((p, Revision(0)))
            }
        }
    }
    pub async fn save(&self, h: &dyn Hub, rev: Revision) -> Result<Revision> {
        put(h, SET, serde_json::to_value(self)?, rev).await
    }

    // An older service kept no places. It took every event up to its cursor
    // in order, so nothing at or before the cursor may change what it left.
    fn place_legacy(&mut self) {
        if self.places.is_some() {
            return;
        }
        let at = self.seq;
        let all = |ids: &mut dyn Iterator<Item = &String>| ids.map(|id| (id.clone(), at)).collect();
        self.places = Some(Places {
            main: at,
            tick: at,
            landings: Map::new(),
            wanted: all(&mut self.wanted.keys()),
            main_versions: all(&mut self.main_versions.keys()),
            builds: all(&mut self.builds.keys().chain(self.side_attempts.keys())),
            verdicts: all(&mut self.verdicts.keys()),
            runs: all(&mut self.runs.values()),
        });
    }

    // A roll replaces the wanted version, and every landing taken so far.
    pub(crate) fn want(&mut self, unit: &str, version: &str) {
        let at = self.seq;
        self.wanted.insert(unit.into(), version.into());
        let places = self.places.get_or_insert_default();
        places.wanted.insert(unit.into(), at);
    }

    /// A tick that no newer one has overtaken.
    pub(crate) fn next_tick(&self, m: &Message) -> bool {
        m.env.kind == "evt.scheduler.tick"
            && self.places.as_ref().is_none_or(|p| m.place.seq > p.tick)
    }

    // Old writers queued not-run IDs without advancing runs[build]. No
    // ordering survives between that attempt and the indexed verdict. Require
    // fresh proof before ingesting later events or acting on a saved flight.
    pub(crate) async fn restore_attempts(&mut self, h: &dyn Hub, repo: &str) -> Result<()> {
        // Old queues also lack an index for builds that never ran. Recover
        // missing slots without displacing any sequenced build result.
        for (id, kind) in &self.retries {
            if kind == "builder"
                && !self.builds.contains_key(id)
                && let Some(doc) = h.doc_get(&format!("doc.builder.build.{id}")).await?
            {
                let b = &doc.value;
                if b["id"] == *id
                    && b["repo"] == repo
                    && b["purpose"] == "artifact"
                    && matches!(string(&b["status"]), "not-run" | "stopped")
                {
                    self.builds.insert(id.clone(), Artifact::from_summary(b, 0));
                }
            }
        }
        // Acceptance moved the old retry into retried without updating
        // runs. Only the unresolved end of each chain can still be waiting
        // for an event. A document alone never supplies its verdict.
        let dispatched: Vec<_> = self
            .retried
            .iter()
            .filter(|(from, to)| {
                !self.builds.contains_key(*from)
                    && !self.builds.contains_key(*to)
                    && !self.side_attempts.contains_key(*to)
                    && !self.retried.contains_key(*to)
                    && !self.retries.contains_key(*to)
                    && !self.verdicts.contains_key(*to)
                    && !self.superseded_runs.contains(*to)
                    && !self.runs.values().any(|run| run == *to)
            })
            .map(|(from, to)| (from.clone(), to.clone()))
            .collect();
        for (from, to) in dispatched {
            // The original attempt identifies the artifact even before
            // the tester publishes the new run's document.
            let build = if let Some(build) = retry_build(h, repo, &from).await? {
                build
            } else if let Some(build) = retry_build(h, repo, &to).await? {
                build
            } else {
                continue;
            };
            if self
                .runs
                .get(&build)
                .is_some_and(|id| self.retries.contains_key(id) && !self.verdicts.contains_key(id))
            {
                // Keep a known pending attempt eligible for retry.
                self.displace(&build, &to);
                self.superseded_runs.insert(to);
            } else {
                self.select_run(&build, &to);
            }
        }
        let unknown: Vec<_> = self
            .retries
            .iter()
            .filter(|(id, kind)| {
                *kind == "tester"
                    && !self.verdicts.contains_key(*id)
                    && !self.runs.values().any(|run| run == *id)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in unknown {
            if let Some(build) = retry_build(h, repo, &id).await? {
                self.select_run(&build, &id);
            } else {
                self.retries.remove(&id);
            }
        }
        Ok(())
    }

    // Retire the previous retry while the event order is known. A later
    // reader cannot infer that order from two different IDs.
    pub(crate) fn select_run(&mut self, build: &str, id: &str) {
        self.select_run_at(build, id, self.seq);
    }

    // False if the build has a run from a later place. This one is then the
    // displaced one: a verdict for it is kept, and never promoted.
    fn select_run_at(&mut self, build: &str, id: &str, at: u64) -> bool {
        let places = self.places.get_or_insert_default();
        places.runs.entry(id.into()).or_insert(at);
        if let Some(current) = self.runs.get(build)
            && current != id
            && places.runs.get(current).is_some_and(|place| *place > at)
        {
            if !self.verdicts.contains_key(id) {
                self.superseded_runs.insert(id.into());
            }
            self.displace(build, id);
            return false;
        }
        if let Some(old) = self.runs.insert(build.into(), id.into())
            && old != id
        {
            self.displace(build, &old);
            if self.retries.get(&old).is_some_and(|kind| kind == "tester") {
                self.retries.remove(&old);
            }
            if !self.verdicts.contains_key(&old) {
                self.superseded_runs.insert(old);
            }
        }
        true
    }

    // `unskip` can give a landing after later ones. A release that landed
    // after it packed this version, unless a later landing came between.
    fn land(&mut self, unit: &str, version: &str, platforms: &Value, at: u64) {
        self.landed.entry(unit.into()).or_default().insert(
            version.into(),
            serde_json::from_value(platforms.clone()).unwrap(),
        );
        let places = self.places.get_or_insert_default();
        let landings = &mut places.landings;
        landings
            .entry(unit.into())
            .or_default()
            .insert(version.into(), at);
        if places.wanted.get(unit).is_none_or(|place| *place <= at) {
            self.wanted.insert(unit.into(), version.into());
            places.wanted.insert(unit.into(), at);
        }
        let main = &mut places.main_versions;
        if main.get(unit).is_none_or(|place| *place <= at) {
            self.main_versions.insert(unit.into(), version.into());
            main.insert(unit.into(), at);
        }
        for (release, inputs) in &mut self.release_inputs {
            let place = |unit: &str, version: &str| landings.get(unit)?.get(version).copied();
            if place("release", release).is_none_or(|place| place <= at) {
                continue;
            }
            match inputs.get(unit).map(|input| place(unit, input)) {
                Some(Some(place)) if place < at => {
                    inputs.insert(unit.into(), version.into());
                }
                // Nothing here says which came first. The records can.
                Some(None) => {
                    inputs.remove(unit);
                }
                _ => {}
            }
        }
    }

    // The packed versions that are certain. A unit whose latest landing came
    // after the release is left out.
    fn snapshot(&self, at: u64) -> Map<String, String> {
        let places = self.places.as_ref().map(|p| &p.main_versions);
        self.main_versions
            .iter()
            .filter(|(unit, _)| {
                places
                    .and_then(|p| p.get(*unit))
                    .is_none_or(|place| *place <= at)
            })
            .map(|(unit, version)| (unit.clone(), version.clone()))
            .collect()
    }

    pub fn ingest(&mut self, m: &Message, repo: &str) {
        let b = &m.body;
        let id = string(&b["id"]);
        let at = m.place.seq;
        self.seq = self.seq.max(at);
        let places = self.places.get_or_insert_default();
        match m.env.kind.as_str() {
            "evt.lander.landed"
                if m.env.about.as_ref().and_then(|a| a.repo.as_deref()) == Some(repo) =>
            {
                let head = string(&b["merge"]["resulting_main"]);
                if places.main <= at {
                    self.main = head.into();
                    places.main = at;
                }
                let mut release = false;
                for row in b["units"].as_array().into_iter().flatten() {
                    let unit = string(&row["unit"]);
                    if matches!(unit, "kit" | "contracts") {
                        continue;
                    }
                    self.land(unit, head, &row["platforms"], at);
                    release |= unit == "release";
                }
                if release && !self.release_inputs.contains_key(head) {
                    self.release_inputs.insert(head.into(), self.snapshot(at));
                }
            }
            "evt.builder.built" | "evt.builder.not_run"
                if b["repo"] == repo
                    && matches!(string(&b["purpose"]), "gate" | "ready")
                    && self.side_attempts.contains_key(id) =>
            {
                if m.env.kind == "evt.builder.built" {
                    if !advance(&mut places.builds, id, at) {
                        return;
                    }
                    self.retries.remove(id);
                    self.side_attempts.insert(id.into(), Some(side_key(b)));
                } else if self.side_attempts[id].is_none()
                    && !self.retried.contains_key(id)
                    && !self.waiting.contains_key(id)
                {
                    self.retries.insert(id.into(), "builder".into());
                }
            }
            "evt.builder.built" | "evt.builder.not_run"
                if b["repo"] == repo
                    && b["purpose"] == "artifact"
                    && (m.env.kind == "evt.builder.not_run" || b["version"] == b["head"]) =>
            {
                if self.late_build(id, b) {
                    return;
                }
                let places = self.places.get_or_insert_default();
                let missing = m.env.kind == "evt.builder.not_run";
                if missing {
                    if self.builds.contains_key(id) || self.retried.contains_key(id) {
                        return;
                    }
                    places.builds.insert(id.into(), at);
                    self.retries.insert(id.into(), "builder".into());
                } else {
                    if !advance(&mut places.builds, id, at) {
                        return;
                    }
                    self.retries.remove(id);
                    if self.builds.get(id).is_some_and(|a| !a.passed) {
                        self.waiting.remove(id);
                    }
                }
                // Preserve order across both late replies and redelivery.
                let seq = self.build_dispatches.remove(id).unwrap_or(at);
                let seq = self.builds.get(id).map_or(seq, |a| a.seq);
                self.builds
                    .insert(id.into(), Artifact::from_summary(b, seq));
            }
            "evt.tester.verdict"
                if b["repo"] == repo && b["purpose"] == "artifact" && b["kind"] == "release" =>
            {
                if self.late_run(id, string(&b["build"])) {
                    return;
                }
                let places = self.places.get_or_insert_default();
                if !advance(&mut places.verdicts, id, at) {
                    return;
                }
                self.retries.remove(id);
                if self
                    .verdicts
                    .insert(id.into(), counted_key(b, verdict_key(b, &b["word"])))
                    .is_none()
                {
                    self.waiting.remove(id);
                    // A fresh result can supersede a dispatched retry before
                    // its first verdict. Keep the evidence without promoting
                    // it. The verdict index now guards against replay.
                    if !self.superseded_runs.remove(id) {
                        self.select_run_at(string(&b["build"]), id, at);
                    }
                }
            }
            "evt.tester.not_run"
                if b["repo"] == repo && b["purpose"] == "artifact" && b["kind"] == "release" =>
            {
                if !self.verdicts.contains_key(id)
                    && !self.retries.contains_key(id)
                    && !self.retried.contains_key(id)
                    && !self.waiting.contains_key(id)
                    && !self.superseded_runs.contains(id)
                    && !self.late_run(id, string(&b["build"]))
                    && self.select_run_at(string(&b["build"]), id, at)
                {
                    self.retries.insert(id.into(), "tester".into());
                }
            }
            "evt.bridge.drain" => {
                let (host, hold) = (string(&b["host"]), b["hold"].as_u64().unwrap());
                if self.late_drain(host, hold) {
                    return;
                }
                self.drains
                    .entry(host.into())
                    .or_default()
                    .entry(hold)
                    .or_insert_with(|| b.clone());
            }
            "evt.scheduler.tick" => {
                if places.tick < at {
                    self.tick = m.env.id.clone();
                    places.tick = at;
                }
            }
            k if k.ends_with(".up") => {
                if let Some(host) = b["host"].as_str() {
                    let unit = k.split('.').nth(1).unwrap();
                    let ups = self.up.entry(host.into()).or_default();
                    if ups
                        .get(unit)
                        .is_some_and(|up| up["seq"].as_u64() > Some(at))
                    {
                        return;
                    }
                    let mut up = b.clone();
                    up["seq"] = at.into();
                    ups.insert(unit.into(), up);
                }
            }
            _ => {}
        }
    }

    pub fn artifact(
        &self,
        unit: &str,
        version: &str,
        platform: &str,
        explicit: Option<&String>,
    ) -> Result<(&str, &Artifact)> {
        let (id, a) = self
            .latest_attempt(unit, version, platform, explicit)
            .with_context(|| format!("waiting for artifact {unit} {version} {platform}"))?;
        ensure!(a.passed, "artifact {id} failed");
        Ok((id, a))
    }

    // Retry selection needs the same attempt as the candidate even when
    // that attempt has not produced a passing build or a test verdict yet.
    pub(crate) fn latest_attempt(
        &self,
        unit: &str,
        version: &str,
        platform: &str,
        explicit: Option<&String>,
    ) -> Option<(&String, &Artifact)> {
        self.builds
            .iter()
            .filter(|(id, a)| {
                a.unit == unit
                    && a.version == version
                    && a.platform == platform
                    && explicit.map_or(a.without.is_empty(), |wanted| *id == wanted)
            })
            .max_by_key(|(_, a)| a.seq)
    }

    fn packed_landing(&self, unit: &str, version: &str, platform: &String) -> bool {
        let landed = self.landed.get(unit).and_then(|v| v.get(version));
        let recovered = self.recovered.get(unit).and_then(|v| v.get(version));
        landed.is_some_and(|p| p.contains(platform))
            || recovered.is_some_and(|p| p.contains(platform))
    }

    pub(crate) fn pinned_build(&self, id: &str) -> bool {
        self.asks.values().any(|r| {
            r.signed
                .as_ref()
                .is_some_and(|s| s.order.operation.build == id)
                || r.builds.values().any(|build| build == id)
        })
    }

    pub(crate) fn wanted_builds(&self) -> Set<String> {
        let mut selected = Set::new();
        for (unit, version) in &self.wanted {
            self.select_builds(unit, version, &mut selected);
        }
        selected
    }

    pub(crate) fn select_builds(&self, unit: &str, version: &str, selected: &mut Set<String>) {
        if let Some(platforms) = self.landed.get(unit).and_then(|v| v.get(version)) {
            for platform in platforms {
                if let Some((id, _)) = self.latest_attempt(unit, version, platform, None) {
                    selected.insert(id.clone());
                }
            }
        }
    }

    pub(crate) fn waiting_for(&self, build: &str, tests: bool) -> bool {
        self.waiting.contains_key(build)
            || (tests
                && self
                    .runs
                    .get(build)
                    .is_some_and(|id| self.waiting.contains_key(id)))
    }

    pub(crate) fn last_retry<'a>(&'a self, root: &'a str) -> Result<&'a str> {
        let mut seen = Set::new();
        let mut id = root;
        while let Some(next) = self.retried.get(id) {
            ensure!(seen.insert(id), "cyclic retry");
            id = next;
        }
        Ok(id)
    }

    // Ordinary orders follow the wanted version and its entire landing gate.
    // An incoming signed order pins one landed build on a single platform.
    pub(crate) fn candidate(&self, unit: &str, signed: Option<&Operation>) -> Result<Entry> {
        let version = match signed {
            Some(op) => &op.version,
            None => self.wanted.get(unit).context("target no longer wanted")?,
        };
        let mut e = Entry {
            version: version.clone(),
            commit: Some(version.clone()),
            ..Default::default()
        };
        let platforms = self
            .landed
            .get(unit)
            .and_then(|versions| versions.get(version))
            .filter(|platforms| !platforms.is_empty())
            .with_context(|| format!("no landed platforms for {unit} {version}"))?;
        let platforms = if let Some(op) = signed {
            let platform = &self
                .builds
                .get(&op.build)
                .context("unknown signed build")?
                .platform;
            ensure!(
                platforms.contains(platform),
                "no landing for {unit} on {platform}"
            );
            std::slice::from_ref(platform)
        } else {
            platforms.as_slice()
        };
        for platform in platforms {
            ensure!(
                !e.builds.contains_key(platform),
                "duplicate platform for {unit}"
            );
            let explicit = signed.map(|op| &op.build);
            let (id, _) = self.artifact(unit, version, platform, explicit)?;
            ensure!(
                !self.waiting_for(id, true),
                "waiting for fresh proof of {id}"
            );
            let run = self
                .runs
                .get(id)
                .filter(|run| self.verdicts.contains_key(*run))
                .with_context(|| format!("waiting for release tests of {id}"))?;
            e.builds.insert(platform.clone(), id.into());
            e.runs.insert(platform.clone(), run.clone());
        }
        Ok(e)
    }
}

// Legacy queues included custom runs and rehearsals. Only an artifact
// release run for this repository can be retried as deployment proof.
pub(crate) async fn retry_build(h: &dyn Hub, repo: &str, id: &str) -> Result<Option<String>> {
    Ok(h.doc_get(&format!("doc.tester.run.{id}"))
        .await?
        .filter(|d| {
            d.value["id"] == id
                && d.value["repo"] == repo
                && d.value["kind"] == "release"
                && d.value["purpose"] == "artifact"
        })
        .and_then(|d| d.value["build"].as_str().map(str::to_owned)))
}

pub struct Proof<'a> {
    pub hub: &'a dyn Hub,
    pub schemas: &'a Schemas,
    pub repo: &'a str,
    pub manifests: &'a std::path::Path,
}

pub(crate) struct Checked {
    pub proof: String,
    pub records: Map<String, Value>,
}

pub(crate) struct Work {
    pub record: Value,
    sources: Vec<Value>,
    inputs: Vec<Work>,
    chain: String,
}

impl Work {
    fn maker(&self) -> &Value {
        self.sources.last().unwrap_or(&self.record)
    }
}

// Compare each artifact to its own event, even when a different build
// restates its work. The evidence digests alone do not bind its identity.
fn artifact_matches(d: &Value, unit: &str, version: &str, platform_key: &str) -> bool {
    d["purpose"] == "artifact"
        && d["unit"] == unit
        && d["version"] == version
        && d["head"] == version
        && d["base_sha"] == version
        && platform(d) == platform_key
}

impl Plan {
    // Gate work and package inputs may predate the deploy index. Whenever
    // we did record a result, its document must still match that event.
    fn check_evidence(&self, kind: &str, id: &str, d: &Value) -> Result<()> {
        if kind == "builder" {
            if let Some(a) = self.builds.get(id) {
                let key = build_key(d);
                ensure!(
                    a.passed
                        && artifact_matches(d, &a.unit, &a.version, &a.platform)
                        && (a.evidence == key
                            || a.evidence == counted_key(d, key)
                            || a.evidence == legacy_build_key(d)),
                    "changed build {id}"
                );
            } else if let Some(event) = self.side_attempts.get(id) {
                ensure!(
                    event.as_ref() == Some(&side_key(d)),
                    "missing or changed side build {id}"
                );
            }
        } else if let Some(v) = self.verdicts.get(id) {
            let key = verdict_key(d, &d["status"]);
            ensure!(
                *v == key
                    || *v == counted_key(d, key)
                    || *v == verdict_key_with(d, &d["status"], &d["set"]),
                "failed or mismatched verdict {id}"
            );
        }
        Ok(())
    }
}

impl Proof<'_> {
    // Restatements carry no independent proof. Follow them back to their
    // maker, even when the work there was for the gate rather than deploy.
    async fn work(&self, plan: &Plan, kind: &str, id: &str) -> Result<Work> {
        let (prefix, schema) = if kind == "builder" {
            ("doc.builder.build", "doc.builder.build.v2")
        } else {
            ("doc.tester.run", "doc.tester.run.v1")
        };
        let mut current = id.to_owned();
        let mut first: Option<Value> = None;
        let mut seen = Set::new();
        let mut sources = Vec::new();
        let mut evidence = Ok(());
        let mut chain = Vec::new();
        loop {
            ensure!(seen.insert(current.clone()), "cyclic reuse at {current}");
            let d = self
                .schemas
                .doc(self.hub, &format!("{prefix}.{current}"), schema)
                .await?
                .value;
            ensure!(
                d["id"] == current && d["repo"] == self.repo,
                "wrong work for {current}"
            );
            if d.get("replaced").is_some_and(|r| !r.is_null()) {
                return Err(Replaced {
                    kind: kind.into(),
                    id: id.to_owned(),
                    current,
                    dependency: Dependency::Direct,
                }
                .into());
            }
            ensure!(d["status"] == "pass", "{kind} {current} did not pass");
            ensure!(
                d["dirty"] != true && d["worktree"] != true && complete(&d),
                "incomplete work at {current}"
            );
            if kind == "tester" {
                let ask = &d["asked"]["event"];
                ensure!(
                    d["full"] == true
                        && ask["worktree_trigger"] == "full"
                        && ["build", "unit", "purpose"]
                            .iter()
                            .all(|k| ask[*k] == d[*k]),
                    "wrong release tests {current}"
                );
            }
            // Still follow a changed restatement to detect replacement
            // underneath it and trigger recovery for the right work.
            evidence = evidence.and_then(|_| plan.check_evidence(kind, &current, &d));
            // Bind intermediate links too, even when no event survives for
            // the maker of a restatement.
            let key = if kind == "builder" {
                side_key(&d)
            } else {
                counted_key(&d, verdict_key(&d, &d["status"]))
            };
            chain.push((current.clone(), key));
            let from = d["reused"]["from"].as_str().map(str::to_owned);
            // The builder also marks a restatement whose task ended. Only
            // the maker's record says that the files themselves are gone.
            ensure!(
                from.is_some() || d["removed"] != true,
                "removed {kind} {current}"
            );
            if let Some(initial) = &first {
                ensure!(
                    [
                        "unit",
                        "recipe_rev",
                        "without",
                        "full",
                        "kind",
                        "packed",
                        "tree"
                    ]
                    .iter()
                    .all(|k| d[*k] == initial[*k])
                        && platform(&d) == platform(initial)
                        && (kind != "builder"
                            || !d["tree"].is_null()
                            || (d["head"].is_string()
                                && d["head"] == initial["head"]
                                && d["base_sha"] == initial["base_sha"])),
                    "different work at {current}"
                );
                // Each reused test run names its own build. For a build
                // only the terminal producer is needed after this walk.
                if kind == "tester" || from.is_none() {
                    sources.push(d);
                }
            } else {
                first = Some(d);
            }
            if let Some(from) = from {
                current = from;
            } else {
                break;
            }
        }
        evidence?;
        Ok(Work {
            record: first.unwrap(),
            sources,
            inputs: Vec::new(),
            chain: digest((kind, chain)),
        })
    }

    async fn selected_builds(&self, p: &Plan) -> Set<String> {
        let mut selected = p.wanted_builds();
        for roll in p.asks.values() {
            selected.extend(roll.builds.values().cloned());
            if let Some(signed) = &roll.signed {
                selected.insert(signed.order.operation.build.clone());
            }
        }
        let inputs = self.packed_inputs(p, &selected).await;
        selected.extend(inputs.into_keys());
        selected
    }

    // A package may be the only remaining user of an old input's verdict.
    // Revalidate its exact inputs before extending retry selection. A broken
    // package is handled by its own retry walk, including replaced inputs.
    pub(crate) async fn packed_inputs(
        &self,
        p: &Plan,
        selected: &Set<String>,
    ) -> Map<String, String> {
        let mut inputs = Map::new();
        for id in selected {
            if let Some(a) = p.builds.get(id)
                && a.unit == "release"
                && a.passed
                && let Ok(package) = self.indexed_build(p, id, a).await
            {
                for input in package.inputs {
                    let build = string(&input.record["id"]);
                    if !selected.contains(build) {
                        inputs.insert(build.to_owned(), id.clone());
                    }
                }
            }
        }
        inputs
    }

    // A package or test waiting on a dependency can itself be replaced
    // later. Its own ask then becomes retryable, even for a signed target.
    pub(crate) async fn refresh_waits(&self, p: &mut Plan) -> Set<String> {
        let mut packages = Set::new();
        if p.waiting.is_empty() {
            return packages;
        }
        let selected = self.selected_builds(p).await;
        for build in selected {
            let run = p.runs.get(&build).cloned();
            for (kind, id) in [("builder", Some(build.clone())), ("tester", run)] {
                if let Some(id) = id
                    && let Some(cause) = p.waiting.get(&id).filter(|cause| *cause != &id)
                    && ((kind == "tester"
                        && p.last_retry(cause)
                            .is_ok_and(|last| p.retries.contains_key(last)))
                        || self
                            .work(p, kind, &id)
                            .await
                            .is_err_and(|e| e.is::<Replaced>()))
                {
                    p.waiting.remove(&id);
                }
            }
            // Held packages are excluded from candidate proof. Keep checking
            // their inputs until the package itself is superseded.
            if p.waiting.get(&build).is_some_and(|cause| cause != &build)
                && p.builds.get(&build).is_some_and(|a| a.unit == "release")
            {
                packages.insert(build);
            }
        }
        packages
    }

    pub async fn build(
        &self,
        plan: &Plan,
        op: &Operation,
        platform_key: &str,
        without: &[String],
    ) -> Result<Work> {
        ensure!(
            plan.builds.contains_key(&op.build),
            "unknown build {}",
            op.build
        );
        let mut work = self.work(plan, "builder", &op.build).await?;
        let d = &work.record;
        ensure!(
            artifact_matches(d, &op.unit, &op.version, platform_key)
                && d["without"]
                    .as_str()
                    .into_iter()
                    .eq(without.iter().map(String::as_str)),
            "wrong artifact {}",
            op.build
        );
        if op.unit == "release" {
            work.inputs = self.packed(plan, op, platform_key, d).await?;
        }
        Ok(work)
    }

    // Builder packs the maker's ID. For gate or Ready work, recover the
    // landed ask that states that exact work, including for an older version
    // or a signed roll that selects only the package. Retry that ask, too.
    pub(crate) async fn packed_artifact(&self, plan: &Plan, row: &Value) -> Result<Option<String>> {
        let id = string(&row["build"]);
        if plan.builds.contains_key(id) {
            return Ok(Some(id.into()));
        }
        let unit = string(&row["unit"]);
        let version = string(&row["version"]);
        let key = platform(row);
        // A directly packed artifact can predate the index. A later
        // restatement of it must not change which build the package proves.
        if self
            .hub
            .doc_get(&format!("doc.builder.build.{id}"))
            .await?
            .is_some_and(|d| artifact_matches(&d.value, unit, version, &key))
        {
            return Ok(Some(id.into()));
        }
        let mut candidates: Vec<_> = plan
            .builds
            .iter()
            .filter(|(_, a)| {
                a.unit == unit
                    && a.version == version
                    && a.platform == key
                    && a.passed
                    && a.without.is_empty()
            })
            .collect();
        candidates.sort_unstable_by_key(|(_, a)| std::cmp::Reverse(a.seq));
        for (artifact, _) in candidates {
            if let Some(d) = self
                .hub
                .doc_get(&format!("doc.builder.build.{artifact}"))
                .await?
                && d.value["reused"]["from"] == id
                && plan.check_evidence("builder", artifact, &d.value).is_ok()
            {
                return Ok(Some(artifact.clone()));
            }
        }
        // Never retry an unlinked gate or Ready ask in place of an artifact.
        Ok(None)
    }

    /// The place of the landing that asked for this artifact, while the hub
    /// still has the event. The builder keeps what asked in the record.
    async fn landing(&self, p: &Plan, d: &Value) -> Result<Option<u64>> {
        let (id, unit, version) = (string(&d["id"]), string(&d["unit"]), string(&d["version"]));
        let key = platform(d);
        if let Some(place) = p
            .places
            .as_ref()
            .and_then(|places| places.landings.get(unit)?.get(version))
        {
            ensure!(
                p.landed
                    .get(unit)
                    .and_then(|versions| versions.get(version))
                    .is_some_and(|platforms| platforms.contains(&key)),
                "{unit} {version} not landed on {key}"
            );
            return Ok(Some(*place));
        }
        let event = &d["asked"]["event"];
        let ask = &event["body"];
        ensure!(
            event["kind"] == "evt.lander.landed"
                && ask["purpose"] == "artifact"
                && ask["repo"] == self.repo
                && ask["unit"] == unit
                && ask["head"] == version
                && platform(ask) == key,
            "no landing for packed artifact {id} on {key}"
        );
        let Some(m) = self.hub.fetch(string(&event["id"])).await? else {
            return Ok(None);
        };
        ensure!(
            m.env.kind == "evt.lander.landed"
                && m.env.about.as_ref().and_then(|a| a.repo.as_deref()) == Some(self.repo)
                && m.body["merge"]["resulting_main"] == version
                && m.body["units"].as_array().is_some_and(|rows| {
                    rows.iter().any(|row| {
                        row["unit"] == unit
                            && row["platforms"]
                                .as_array()
                                .is_some_and(|platforms| platforms.contains(&json!(key)))
                    })
                }),
            "packed artifact {id} names another landing"
        );
        Ok(Some(m.place.seq))
    }

    /// Fill in what a release packed, where the set did not see the landing
    /// or an older service left no entry. The builder read each version from
    /// the release tree and named it in the package's record, which must match
    /// its event. The artifact's own record must name its landing. Every
    /// landing that is known must agree.
    pub(crate) async fn recover_inputs(&self, p: &mut Plan, release: &str) -> Result<()> {
        let mut inputs = p.release_inputs.get(release).cloned().unwrap_or_default();
        let mut recovered = p.recovered.clone();
        let mut place = None;
        for (id, a) in &p.builds {
            if a.unit != "release" || a.version != release || !a.passed {
                continue;
            }
            // Admission reports what is wrong with the package itself.
            let Ok(package) = self.work(p, "builder", id).await else {
                continue;
            };
            for row in package.record["packed"].as_array().into_iter().flatten() {
                let (unit, version) = (string(&row["unit"]), string(&row["version"]));
                let known = inputs.get(unit);
                if known.is_some_and(|known| {
                    known != version || p.packed_landing(unit, version, &a.platform)
                }) {
                    continue;
                }
                ensure!(
                    hgl_ai_kit::hub::is_head(version) && platform(row) == a.platform,
                    "packed {unit} has no version"
                );
                let artifact = self.packed_artifact(p, row).await?.with_context(|| {
                    format!(
                        "no landed artifact for packed work {}",
                        string(&row["build"])
                    )
                })?;
                let d = self
                    .schemas
                    .doc(
                        self.hub,
                        &format!("doc.builder.build.{artifact}"),
                        "doc.builder.build.v2",
                    )
                    .await?
                    .value;
                ensure!(
                    artifact_matches(&d, unit, version, &a.platform) && d["repo"] == self.repo,
                    "wrong packed input {unit} {artifact}"
                );
                p.check_evidence("builder", &artifact, &d)?;
                let input = self.landing(p, &d).await?;
                if place.is_none() {
                    place = Some(self.landing(p, &package.record).await?);
                }
                let release_place = place.flatten();
                // The hub drops its oldest events first.
                ensure!(
                    input.is_none_or(|input| release_place.is_some_and(|place| input <= place)),
                    "packed {unit} {version} landed after release {release}"
                );
                if let Some((other, _)) = p
                    .places
                    .as_ref()
                    .and_then(|places| places.landings.get(unit))
                    .into_iter()
                    .flatten()
                    .find(|(other, at)| {
                        *other != version
                            && release_place.is_some_and(|place| **at <= place)
                            && input.is_none_or(|input| **at > input)
                    })
                {
                    bail!("release {release} holds {unit} {other}, not the packed {version}");
                }
                recovered
                    .entry(unit.into())
                    .or_default()
                    .entry(version.into())
                    .or_default()
                    .insert(a.platform.clone());
                inputs.insert(unit.into(), version.into());
            }
        }
        if !inputs.is_empty() {
            p.release_inputs.insert(release.into(), inputs);
            p.recovered = recovered;
        }
        Ok(())
    }

    async fn packed(
        &self,
        plan: &Plan,
        op: &Operation,
        key: &str,
        build: &Value,
    ) -> Result<Vec<Work>> {
        let versions = plan
            .release_inputs
            .get(&op.version)
            .context("unknown package tree")?;
        ensure!(hgl_ai_kit::hub::is_head(&op.version), "bad release commit");
        let path = self
            .manifests
            .join(&op.version)
            .join("release/release.toml");
        let list: toml::Value =
            toml::from_str(&std::fs::read_to_string(path).context("missing release list")?)?;
        let list = json!(list);
        self.schemas.check("file.release.release.v1", &list)?;
        // The packager itself is not its own input.
        let mut expected = Set::new();
        for entry in list["release"].as_array().into_iter().flatten() {
            for row in entry["platform"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|r| r["name"] == key)
            {
                for unit in row["units"].as_array().into_iter().flatten() {
                    if unit != "release" {
                        expected.insert(string(unit));
                    }
                }
            }
        }
        let mut ids = Set::from([op.build.as_str()]);
        let mut repack = None;
        let mut inputs = Vec::new();
        for row in build["packed"]
            .as_array()
            .context("missing packed inputs")?
        {
            let unit = string(&row["unit"]);
            let id = string(&row["build"]);
            let version = versions.get(unit).context("unknown packed unit")?;
            ensure!(
                ids.insert(id)
                    && expected.remove(unit)
                    && row["version"] == *version
                    && platform(row) == key
                    && row["without"].is_null(),
                "wrong packed input {unit} {id}"
            );
            let artifact = self
                .packed_artifact(plan, row)
                .await?
                .with_context(|| format!("no landed artifact for packed work {id}"))?;
            let input = match self.work(plan, "builder", &artifact).await {
                Ok(input) => input,
                Err(e) => {
                    let mut r = e.downcast::<Replaced>()?;
                    // A new input never repairs the old package. Check for
                    // further missing inputs before waiting for a repack.
                    if let Some((latest, attempt)) = plan.latest_attempt(unit, version, key, None)
                        && latest != &artifact
                    {
                        if !attempt.passed {
                            // A producer's fresh attempt need not descend from
                            // our dispatch. Follow its not-run event, but never
                            // turn an ordinary failure into a retry.
                            ensure!(
                                plan.retries.contains_key(latest)
                                    || plan.retried.contains_key(latest)
                                    || plan.waiting.contains_key(latest),
                                "waiting for packed input {latest}"
                            );
                            r.id = latest.clone();
                        } else {
                            match self.work(plan, "builder", latest).await {
                                Ok(_) => {
                                    r.dependency = Dependency::Repack(op.build.clone());
                                    repack = Some(r);
                                    continue;
                                }
                                Err(next) => r = next.downcast::<Replaced>()?,
                            }
                        }
                    }
                    r.dependency = Dependency::Input(op.build.clone());
                    return Err(r.into());
                }
            };
            ensure!(
                artifact_matches(&input.record, unit, version, key)
                    && input.record["without"].is_null(),
                "invalid packed build {id}"
            );
            if artifact != id {
                let maker = input.maker();
                ensure!(
                    maker["id"] == id
                        && maker["host"] == input.record["reused"]["host"]
                        && maker["head"].is_string()
                        && ((maker["purpose"] == "gate" && maker["base_sha"].is_string())
                            || (maker["purpose"] == "ready" && maker["base_sha"].is_null())),
                    "invalid packed maker {id}"
                );
            }
            inputs.push(input);
        }
        ensure!(expected.is_empty(), "missing packed units {expected:?}");
        if let Some(r) = repack {
            return Err(r.into());
        }
        Ok(inputs)
    }

    pub async fn check(&self, p: &Plan, name: &str, entry: &Entry) -> Result<Checked> {
        let mut proof = Vec::new();
        let mut records = Map::new();
        for (key, id) in &entry.builds {
            let op = Operation {
                unit: name.into(),
                host: String::new(),
                version: entry.version.clone(),
                prior: String::new(),
                build: id.clone(),
            };
            let work = self.build(p, &op, key, &[]).await?;
            let run = entry.runs.get(key).context("missing release tests")?;
            // A package proves its exact inputs on this platform. Neither
            // another build of this version nor today's wanted version suffices.
            for input in &work.inputs {
                let b = &input.record;
                let artifact = string(&b["id"]);
                ensure!(
                    p.packed_landing(string(&b["unit"]), string(&b["version"]), key),
                    "no landing for packed artifact {artifact} on {key}"
                );
                ensure!(
                    !p.waiting_for(artifact, true),
                    "waiting for fresh proof of {artifact}"
                );
                let run = p.runs.get(artifact).with_context(|| {
                    format!("waiting for release tests of packed artifact {artifact}")
                })?;
                proof.push(self.verdict(p, run, input).await?);
            }
            proof.push(self.verdict(p, run, &work).await?);
            records.insert(key.clone(), work.record);
        }
        Ok(Checked {
            proof: digest(proof),
            records,
        })
    }

    async fn indexed_build(&self, p: &Plan, build: &str, a: &Artifact) -> Result<Work> {
        let op = Operation {
            unit: a.unit.clone(),
            version: a.version.clone(),
            host: String::new(),
            prior: String::new(),
            build: build.into(),
        };
        self.build(p, &op, &a.platform, &a.without).await
    }

    // The same proof walk identifies the prerequisite for a queued retry.
    // Only not-run attempts can be retried without a replacement marker.
    pub(crate) async fn retry_root(
        &self,
        p: &Plan,
        build: &str,
        run: Option<&String>,
    ) -> Result<Option<String>> {
        let a = p.builds.get(build).context("unknown retry build")?;
        if !a.passed {
            return Ok(Some(build.into()));
        }
        let work = self.indexed_build(p, build, a).await?;
        if let Some(id) = run {
            if !p.verdicts.contains_key(id) {
                return Ok(Some(id.clone()));
            }
            self.verdict(p, id, &work).await?;
        }
        Ok(None)
    }

    // Revalidate the selected parent and its dependency before asking
    // the owning service for an audited fresh attempt. Neither a retry
    // acceptance nor its reply can substitute for a result event.
    pub(crate) async fn fresh_request(&self, p: &Plan, id: &str, reason: &str) -> Result<Draft> {
        let cause = p
            .waiting
            .get(id)
            .filter(|s| *s != id)
            .context("no dependent wait")?;
        let build = if p.builds.contains_key(id) {
            id
        } else {
            p.runs
                .iter()
                .find(|(_, run)| *run == id)
                .map(|(b, _)| b.as_str())
                .context("superseded test")?
        };
        ensure!(
            self.selected_builds(p).await.contains(build),
            "superseded artifact"
        );
        let err = self
            .retry_root(p, build, p.runs.get(build))
            .await
            .err()
            .context("no replaced dependency")?;
        let r = err.downcast::<Replaced>()?;
        ensure!(r.id == *cause, "dependency changed");
        let body = json!({"way":"fresh","item":{"id":id},"reason":reason});
        let request = digest(("deploy-recover", self.repo, id, cause, reason));
        match r.dependency {
            Dependency::Repack(package) if package == id => {
                let work = self.work(p, "builder", id).await?;
                let host = string(&work.maker()["host"]);
                ensure!(hgl_ai_kit::hub::is_host(host), "invalid builder host");
                self.schemas.check("override.builder.v2", &body)?;
                Ok(Draft::new("req.builder.override", body)
                    .v(2)
                    .host(host)
                    .id(request))
            }
            Dependency::SideBuild(run) if run == id => {
                let latest = p.last_retry(cause)?;
                ensure!(latest != cause, "side build not retried");
                let side = self.work(p, "builder", latest).await?;
                let original = self
                    .schemas
                    .doc(
                        self.hub,
                        &format!("doc.builder.build.{cause}"),
                        "doc.builder.build.v2",
                    )
                    .await?;
                let b = &side.record;
                ensure!(
                    ["purpose", "unit", "head", "base_sha"]
                        .iter()
                        .all(|k| b[*k] == original.value[*k])
                        && platform(b) == platform(&original.value)
                        && (p.builds.contains_key(latest) || p.side_attempts.contains_key(latest)),
                    "missing or mismatched side build result"
                );
                self.schemas.check("override.tester.v2", &body)?;
                Ok(Draft::new("req.tester.override", body).v(2).id(request))
            }
            _ => bail!("dependency not ready"),
        }
    }

    async fn verdict(&self, p: &Plan, id: &str, build: &Work) -> Result<String> {
        ensure!(p.verdicts.contains_key(id), "waiting for verdict {id}");
        let run = self.work(p, "tester", id).await?;
        check_tested_build(&run.record, &build.record)?;
        let mut sides = Vec::new();
        // A gate and its artifact restatement can have different heads and
        // bases. Bind every run to its own build before accepting shared work.
        for source in run.sources {
            let tested = string(&source["build"]);
            if tested == build.record["id"] {
                check_tested_build(&source, &build.record)?;
            } else {
                // The tester's work is still in force. Retry the side
                // build and wait for a verdict with current provenance.
                let original = self.work(p, "builder", tested).await.map_err(|mut e| {
                    if let Some(r) = e.downcast_mut::<Replaced>() {
                        r.dependency = Dependency::SideBuild(id.into());
                    }
                    e
                })?;
                check_tested_build(&source, &original.record)?;
                ensure!(
                    original.maker()["id"] == build.maker()["id"],
                    "different artifact tested by {id}"
                );
                sides.push(original.chain);
            }
        }
        Ok(digest((&build.chain, run.chain, sides)))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Unprovided {
    pub version: String,
    pub contracts: Set<String>,
}

// The builder's words for a step its landed recipe leaves out on a target.
// The step has no other mark (units/builder/src/driver/schedule.rs).
const LEFT_OUT: &str = "left out by the landed recipe";

/// Every step of the full recipe ran whole, by the builder's own rule
/// (`Summary::ran_full`). Only its trigger, the landed recipe or the
/// override that the record names can leave one out.
fn complete(d: &Value) -> bool {
    let ran = |row: &Value| {
        row["status"] == "pass"
            && row["trigger_skip"].is_null()
            && (row["selection"].is_null()
                || matches!(string(&row["selection"]), "full" | "nightly"))
    };
    let left_out = |row: &Value| {
        row["status"] == "skipped"
            && row["selection"].is_null()
            && (!row["trigger_skip"].is_null()
                || row["reason"] == LEFT_OUT
                || (row["name"].is_string() && row["name"] == d["without"]))
    };
    d["steps"].as_array().is_some_and(|rows| {
        d["total_steps"]
            .as_u64()
            .is_none_or(|n| n == rows.len() as u64)
            && rows.iter().any(ran)
            && rows
                .iter()
                .all(|row| row["changed_paths"].is_null() && (ran(row) || left_out(row)))
    })
}

fn check_tested_build(run: &Value, build: &Value) -> Result<()> {
    ensure!(
        run["kind"] == "release"
            && run["build"] == build["id"]
            && run["head"].is_string()
            && (run["purpose"] == "ready" || run["base_sha"].is_string())
            && ["purpose", "unit", "head", "base_sha"]
                .iter()
                .all(|k| run[*k] == build[*k])
            && (run["builder"].is_null() || run["builder"] == build["host"])
            && (run["tree"].is_null() || build["tree"].is_null() || run["tree"] == build["tree"])
            && platform(run) == platform(build),
        "wrong release tests {}",
        string(&run["id"])
    );
    Ok(())
}

#[derive(Debug, thiserror::Error)]
#[error("{kind} work {current} replaced under {id}")]
pub struct Replaced {
    pub current: String,
    pub kind: String,
    pub id: String,
    dependency: Dependency,
}

#[derive(Debug)]
enum Dependency {
    Direct,
    Input(String),
    Repack(String),
    SideBuild(String),
}

impl Replaced {
    pub fn side_build(&self) -> bool {
        matches!(self.dependency, Dependency::SideBuild(_))
    }

    pub fn retry(&self) -> bool {
        !matches!(self.dependency, Dependency::Repack(_))
    }

    pub fn recover(&self, p: &mut Plan) {
        let refused = p.waiting.contains_key(&self.id);
        if self.retry() && !refused && !p.retried.contains_key(&self.id) {
            p.retries.insert(self.id.clone(), self.kind.clone());
            return;
        }
        // Keep following an accepted input retry until there is a
        // complete replacement. The next attempt can itself be not-run.
        let parent = match &self.dependency {
            Dependency::Input(package) if refused => package,
            Dependency::Repack(package) => package,
            Dependency::SideBuild(run) => run,
            _ => return,
        };
        p.waiting.insert(parent.clone(), self.id.clone());
    }
}

fn side_key(b: &Value) -> String {
    digest((
        platform(b),
        &b["purpose"],
        &b["unit"],
        &b["head"],
        &b["status"],
        counted_key(b, build_key(b)),
    ))
}

// Include the event's planned count whenever present. Removing or
// correcting it in the document cannot turn a short event into proof.
// Older writers and summaries without a count used the inner key.
fn counted_key(d: &Value, key: String) -> String {
    match d["total_steps"].as_u64() {
        Some(count) => digest((key, count)),
        None => key,
    }
}

fn verdict_key(d: &Value, word: &Value) -> String {
    verdict_key_with(d, word, (&d["tree"], &d["builder"], &d["steps"]))
}

// The v1 event cursor may already be past results hashed by the old
// writer. It used the set in this slot and fewer fields for the build.
fn verdict_key_with(d: &Value, word: &Value, details: impl Serialize) -> String {
    digest((
        word,
        &d["status"],
        &d["kind"],
        details,
        &d["build"],
        &d["recipe_rev"],
        &d["purpose"],
        &d["unit"],
        &d["head"],
        &d["base_sha"],
        &d["reused"],
        &d["full"],
        platform(d),
    ))
}

fn legacy_build_key(b: &Value) -> String {
    digest((
        &b["recipe_rev"],
        &b["reused"],
        &b["steps"],
        &b["without"],
        &b["packed"],
    ))
}

fn build_key(b: &Value) -> String {
    digest((
        &b["base_sha"],
        &b["host"],
        &b["tree"],
        &b["recipe_rev"],
        &b["reused"],
        &b["steps"],
        &b["without"],
        &b["packed"],
    ))
}
