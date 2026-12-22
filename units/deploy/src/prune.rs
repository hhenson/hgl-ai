//! Both deploy documents have a size limit. Keep what a decision can still
//! read, and a fence that refuses late copies of what was dropped.
use super::*;
use limits::Limits;
use proof::{Artifact, Proof, Roll};
use restart::Restart;

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Fences {
    // Version and platform to the newest build ID dropped there. Build and
    // run IDs start with their UTC time, so they sort by age.
    builds: Map<String, String>,
    // Build to the runs that others displaced, in that order, and to the
    // newest one dropped from that list.
    displaced: Map<String, Vec<String>>,
    runs: Map<String, String>,
    // Request ID to its time, and the time of the newest one dropped.
    requests: Map<String, String>,
    requests_before: String,
    // Requests of every kind that an older service left in `seen`. They stay
    // there, as nothing tells the signed ones apart, but use up no room.
    legacy: usize,
}

fn raise(fences: &mut Map<String, String>, key: &str, id: &str) {
    let fence = fences.entry(key.into()).or_default();
    if fence.as_str() < id {
        *fence = id.into();
    }
}

/// `SEQUENCE-DIGEST`. The digest alone was the ID before orders had a sequence.
pub(crate) fn order_id(sequence: u64, digest: &str) -> String {
    format!("{sequence:012}-{digest}")
}

pub(crate) fn sequence(id: &str) -> Option<u64> {
    let (n, digest) = id.split_once('-')?;
    (n.len() >= 12 && n.bytes().all(|c| c.is_ascii_digit()) && is_digest(digest))
        .then(|| n.parse().ok())?
}

fn is_digest(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

/// This service issued it. Such an order is only ever valid as the flight.
pub(crate) fn own_order(id: &str) -> bool {
    is_digest(id) || sequence(id).is_some()
}

pub(crate) fn size(v: impl Serialize) -> Result<usize> {
    Ok(serde_json::to_vec(&v)?.len())
}

/// The next order's sequence. It is above every host's journal, also in a
/// restored set.
pub(crate) fn next_order(p: &Plan, hosts: &Map<String, Host>) -> Result<u64> {
    let (newest, source) = hosts
        .iter()
        .flat_map(|(host, h)| h.units.iter().map(move |(unit, r)| (host, unit, r)))
        .map(|(host, unit, r)| (r.journal.newest(), Some((host, unit))))
        .chain([(p.orders, None)])
        .max()
        .unwrap_or_default();
    newest.checked_add(1).with_context(|| match source {
        Some((host, unit)) => format!(
            "order sequence exhausted by the journal of {unit} in {}",
            host_key(host)
        ),
        None => format!("order sequence exhausted in {SET}"),
    })
}

fn place(unit: &str, version: &str, platform: &str) -> String {
    format!("{unit}@{version}/{platform}")
}
fn place_of(a: &Artifact) -> String {
    place(&a.unit, &a.version, &a.platform)
}

impl Plan {
    // An older service left displaced runs without the build they tested.
    // Fence every tested build against all of them. A fresh run that this
    // holds back is asked for again once its predecessor is replaced.
    pub(crate) fn fence_legacy(&mut self) {
        if self.fences.is_some() {
            return;
        }
        let current: Set<_> = self.runs.values().collect();
        let newest = self
            .verdicts
            .keys()
            .chain(&self.superseded_runs)
            .filter(|run| !current.contains(run))
            .max();
        let mut fences = Fences::default();
        if let Some(newest) = newest {
            for build in self.runs.keys() {
                raise(&mut fences.runs, build, newest);
            }
        }
        // `own_order` refuses these.
        self.seen.retain(|id| !own_order(id));
        fences.legacy = self.seen.len();
        self.fences = Some(fences);
    }

    pub(crate) fn displace(&mut self, build: &str, run: &str) {
        let runs = self
            .fences
            .get_or_insert_default()
            .displaced
            .entry(build.into())
            .or_default();
        runs.retain(|id| id != run);
        runs.push(run.into());
    }

    /// The newest build dropped at a place, if an unknown one is no newer.
    fn build_fence(&self, id: &str, place: &str) -> Option<&str> {
        if self.known_build(id) {
            return None;
        }
        let fence = self.fences.as_ref()?.builds.get(place)?;
        (id <= fence.as_str()).then_some(fence)
    }

    fn known_build(&self, id: &str) -> bool {
        self.builds.contains_key(id) || self.build_dispatches.contains_key(id)
    }

    /// The place where a signed order awaits its build, or None if the build
    /// is known or the target has no report. Refuse a build that a fence
    /// covers. Without a report, that is a fence of any platform.
    pub(crate) fn awaits(&self, op: &Operation, target: Option<&Host>) -> Result<Option<String>> {
        if self.known_build(&op.build) {
            return Ok(None);
        }
        let at = target
            .filter(|host| !host.platform.is_empty())
            .map(|host| place(&op.unit, &op.version, &host.platform));
        let fence = match &at {
            Some(at) => self.build_fence(&op.build, at),
            None => {
                let version = place(&op.unit, &op.version, "");
                let fences = self.fences.iter().flat_map(|f| f.builds.keys());
                fences
                    .filter(|at| at.starts_with(&version))
                    .find_map(|at| self.build_fence(&op.build, at))
            }
        };
        if let Some(fence) = fence {
            bail!(
                "build {} is no longer kept, {fence} was dropped after it",
                op.build
            );
        }
        Ok(at)
    }

    // A target can report only after its order was taken. Fix the place of
    // the build before a fence can pass it. If one has, the build is ignored
    // when it comes, and the order would hold up every other roll.
    fn settle_pins(&mut self, hosts: &Map<String, Host>) {
        let mut asks = std::mem::take(&mut self.asks);
        asks.retain(|id, roll| {
            let Some(op) = roll.signed.as_ref().map(|s| &s.order.operation) else {
                return true;
            };
            let Some(host) = hosts.get(&op.host).filter(|_| roll.awaits.is_none()) else {
                return true;
            };
            match self.awaits(op, Some(host)) {
                Ok(at) => roll.awaits = at,
                Err(e) => {
                    tracing::warn!(order = %id, "dropped a waiting order: {e}");
                    return false;
                }
            }
            true
        });
        self.asks = asks;
    }

    /// An unknown build that is no newer than one dropped at its place. Its
    /// event is ignored, so say why: the unit only shows that it waits.
    pub(crate) fn late_build(&self, id: &str, b: &Value) -> bool {
        let place = place_of(&Artifact::from_summary(b, 0));
        let Some(fence) = self.build_fence(id, &place) else {
            return false;
        };
        // An order awaits it here since before the fence passed it.
        if self.asks.values().any(|r| {
            r.awaits.as_ref() == Some(&place)
                && r.signed
                    .as_ref()
                    .is_some_and(|s| s.order.operation.build == id)
        }) {
            return false;
        }
        tracing::warn!(build = %id, %fence, %place, "ignored a build no newer than a dropped one");
        true
    }

    /// An unknown run that is no newer than one dropped for its build.
    pub(crate) fn late_run(&self, id: &str, build: &str) -> bool {
        if self.verdicts.contains_key(id)
            || self.retries.contains_key(id)
            || self.superseded_runs.contains(id)
            || self.runs.get(build).is_some_and(|run| run == id)
        {
            return false;
        }
        let fence = self.fences.as_ref().and_then(|f| f.runs.get(build));
        let Some(fence) = fence.filter(|fence| id <= fence.as_str()) else {
            return false;
        };
        tracing::warn!(run = %id, %fence, %build, "ignored a run no newer than a dropped one");
        true
    }

    /// Queue a request once. False means that it was taken before.
    pub(crate) fn take_request(&mut self, id: &str, time: String, roll: Roll) -> Result<bool> {
        let limits = self.limits.values;
        let fences = self.fences.get_or_insert_default();
        if self.seen.contains(id) || fences.requests.contains_key(id) {
            return Ok(false);
        }
        if self.asks.len() >= limits.asks {
            // A retried build never satisfies the order that pinned it.
            let retried = &self.retried;
            self.asks.retain(|_, r| {
                !r.builds.values().any(|b| retried.contains_key(b))
                    && r.signed
                        .as_ref()
                        .is_none_or(|s| !retried.contains_key(&s.order.operation.build))
            });
        }
        let (room, key) = if roll.force.is_some() {
            (limits.asks + limits.overrides, "asks + overrides")
        } else {
            (limits.asks, "asks")
        };
        ensure!(
            self.asks.len() < room,
            "too many rolls are waiting, limit {key} is {room}"
        );
        if roll.signed.is_some() {
            ensure!(
                self.seen.len() < limits.signed + fences.legacy,
                "signed order history is full, limit signed is {}, use deploy override roll",
                limits.signed
            );
            self.seen.insert(id.into());
        } else {
            ensure!(
                time > fences.requests_before,
                "request is older than the request history, limit requests is {}",
                limits.requests
            );
            fences.requests.insert(id.into(), time);
            while fences.requests.len() > limits.requests {
                let (oldest, time) = fences
                    .requests
                    .iter()
                    .min_by_key(|(id, time)| (*time, *id))
                    .map(|(id, time)| (id.clone(), time.clone()))
                    .context("empty request history")?;
                fences.requests.remove(&oldest);
                fences.requests_before = time;
            }
        }
        self.asks.insert(id.into(), roll);
        Ok(true)
    }

    // A package keeps every version that its release tree packs.
    fn live_versions(&self, hosts: &Map<String, Host>) -> Set<(String, String)> {
        let mut live = Set::new();
        let mut add = |unit: &str, version: &str| {
            live.insert((unit.to_owned(), version.to_owned()));
        };
        for (unit, version) in self.wanted.iter().chain(&self.main_versions) {
            add(unit, version);
        }
        for (unit, entry) in &self.release.units {
            add(unit, &entry.version);
        }
        for roll in self.asks.values() {
            add(&roll.unit, &roll.version);
        }
        if let Some(f) = &self.flight {
            add(&f.op().unit, &f.op().version);
            add(&f.op().unit, &f.op().prior);
        }
        for (unit, r) in hosts.values().flat_map(|h| &h.units) {
            for version in [&r.installed, &r.prior, &r.work].into_iter().flatten() {
                add(unit, version);
            }
        }
        let packed: Vec<_> = live
            .iter()
            .filter(|(unit, _)| unit == "release")
            .filter_map(|(_, version)| self.release_inputs.get(version))
            .flatten()
            .map(|(unit, version)| (unit.clone(), version.clone()))
            .collect();
        live.extend(packed);
        live
    }

    fn drop_drains(&mut self, hosts: &Map<String, Host>) {
        for (name, answers) in &mut self.drains {
            let extra = answers.len().saturating_sub(self.limits.values.restarts);
            let old: Vec<_> = answers.keys().take(extra).copied().collect();
            for id in old {
                if hosts.get(name).is_none_or(|h| {
                    !h.services.contains("bridge")
                        || h.restarts.get(&id).is_some_and(Restart::finished)
                }) {
                    answers.remove(&id);
                }
            }
        }
    }
}

// Work whose evidence a proof can still read.
#[derive(Default)]
struct Walk {
    todo: Vec<(&'static str, String)>,
    keep: Set<String>,
    links: Map<String, String>,
}
impl Walk {
    // A build that can be rolled or packed, with its release tests.
    fn build(&mut self, p: &Plan, id: &str) {
        // A legacy host report can lack its build.
        if !build_id(id) {
            return;
        }
        self.todo.push(("builder", id.into()));
        if let Some(run) = p.runs.get(id) {
            self.todo.push(("tester", run.clone()));
        }
    }
}

impl Proof<'_> {
    /// Drop landings and results that no version in use needs. The caller
    /// has read every host: a version is in use while any host reports it.
    pub(crate) async fn prune(&self, p: &mut Plan, hosts: &Map<String, Host>) -> Result<()> {
        p.settle_pins(hosts);
        let live = p.live_versions(hosts);
        let in_use = |a: &Artifact| live.contains(&(a.unit.clone(), a.version.clone()));
        let mut walk = Walk::default();
        for r in hosts.values().flat_map(|h| h.units.values()) {
            walk.build(p, &r.build);
            if let Some(id) = &r.prior_build {
                walk.build(p, id);
            }
        }
        if let Some(f) = &p.flight {
            walk.build(p, &f.op().build);
            walk.build(p, &f.prior_build);
        }
        for roll in p.asks.values() {
            for id in roll.builds.values() {
                walk.build(p, id);
            }
            if let Some(s) = &roll.signed {
                walk.build(p, &s.order.operation.build);
            }
        }
        for entry in p.release.units.values() {
            for id in entry.builds.values() {
                walk.build(p, id);
            }
            for id in entry.runs.values() {
                walk.todo.push(("tester", id.clone()));
            }
        }
        let mut places = Map::<_, Vec<_>>::new();
        for (id, a) in p.builds.iter().filter(|(_, a)| in_use(a)) {
            places.entry(place_of(a)).or_default().push((id, a));
            // Without a sequence nothing shows that it was superseded.
            if a.seq == 0 && p.retries.contains_key(id) {
                walk.build(p, id);
            }
        }
        let most = p.limits.attempts;
        for attempts in places.values_mut() {
            attempts.sort_by_key(|(_, a)| std::cmp::Reverse(a.seq));
            let (_, a) = attempts[0];
            if let Some((id, _)) = p.latest_attempt(&a.unit, &a.version, &a.platform, None) {
                walk.build(p, id);
            }
            let passed = attempts.iter().filter(|(_, a)| a.passed).take(most);
            for (id, _) in attempts.iter().take(most).chain(passed) {
                walk.build(p, id);
            }
        }
        self.walk(p, &mut walk).await?;

        // Nothing below can fail, so the plan is never left half pruned.
        let mut fences = p.fences.take().unwrap_or_default();
        fences
            .displaced
            .retain(|build, _| walk.keep.contains(build));
        for (build, runs) in &mut fences.displaced {
            for run in runs.drain(..runs.len().saturating_sub(most)) {
                raise(&mut fences.runs, build, &run);
            }
            for run in runs {
                walk.keep.insert(run.clone());
                if let Some(next) = p.retried.get(run) {
                    let last = p.last_retry(run).unwrap_or(next);
                    walk.keep.insert(last.into());
                    walk.links.insert(run.clone(), last.into());
                }
            }
        }
        let Walk { keep, links, .. } = walk;
        for (id, a) in p.builds.iter().filter(|(_, a)| in_use(a)) {
            if !keep.contains(id) {
                raise(&mut fences.builds, &place_of(a), id);
                // Its retry can be dispatched and still unanswered.
                if let Some(next) = p.retried.get(id).filter(|next| !keep.contains(*next)) {
                    raise(&mut fences.builds, &place_of(a), next);
                }
            }
        }
        fences.builds.retain(|key, _| {
            live.iter()
                .any(|(unit, version)| key.starts_with(&format!("{unit}@{version}/")))
        });
        fences.runs.retain(|build, _| keep.contains(build));
        p.fences = Some(fences);
        p.builds.retain(|id, _| keep.contains(id));
        p.runs
            .retain(|build, run| keep.contains(build) && keep.contains(run));
        p.verdicts.retain(|id, _| keep.contains(id));
        p.superseded_runs.retain(|id| keep.contains(id));
        p.retries.retain(|id, _| keep.contains(id));
        p.build_dispatches.retain(|id, _| keep.contains(id));
        p.side_attempts.retain(|id, _| keep.contains(id));
        p.waiting.retain(|id, _| keep.contains(id));
        p.retried = links;
        for (unit, versions) in &mut p.landed {
            versions.retain(|version, _| live.contains(&(unit.clone(), version.clone())));
        }
        p.release_inputs
            .retain(|version, _| live.contains(&("release".into(), version.clone())));
        p.drop_drains(hosts);
        Ok(())
    }

    // Follow the links that `work`, `verdict` and `packed` follow. Evidence
    // for a maker stays while anything restates it: without the entry its
    // document would no longer be compared with its event.
    async fn walk(&self, p: &Plan, walk: &mut Walk) -> Result<()> {
        while let Some((kind, id)) = walk.todo.pop() {
            if !build_id(&id) || !walk.keep.insert(id.clone()) {
                continue;
            }
            if let Some(cause) = p.waiting.get(&id) {
                // Only a replaced build makes other work wait.
                let kind = if *cause == id { kind } else { "builder" };
                walk.todo.push((kind, cause.clone()));
            }
            if let Some(next) = p.retried.get(&id) {
                // Only the last attempt of a chain can still have a result.
                let last = p.last_retry(&id).unwrap_or(next).to_owned();
                walk.todo.push((kind, last.clone()));
                walk.links.insert(id.clone(), last);
            }
            let prefix = if kind == "builder" {
                "doc.builder.build"
            } else {
                "doc.tester.run"
            };
            let Some(d) = self.hub.doc_get(&format!("{prefix}.{id}")).await? else {
                continue;
            };
            let d = d.value;
            if let Some(from) = d["reused"]["from"].as_str() {
                walk.todo.push((kind, from.into()));
            }
            if kind == "tester" {
                walk.todo.push(("builder", string(&d["build"]).into()));
                continue;
            }
            for row in d["packed"].as_array().into_iter().flatten() {
                if let Some(input) = self.packed_artifact(p, row).await? {
                    walk.build(p, &input);
                }
            }
        }
        Ok(())
    }

    /// Every host with a report. Deleting its report retires a host.
    pub(crate) async fn hosts(&self) -> Result<Map<String, Result<Host>>> {
        let mut hosts = Map::new();
        for key in self.hub.doc_keys("doc.deploy.host.").await? {
            let host = key
                .strip_prefix("doc.deploy.host.")
                .context("invalid host key")?;
            hosts.insert(host.to_owned(), self.host(&key).await);
        }
        Ok(hosts)
    }

    /// Between ticks: at the start, and once the set is large.
    pub(crate) async fn reduce(&self, p: &mut Plan) -> Result<()> {
        let hosts = self
            .hosts()
            .await?
            .into_iter()
            .map(|(name, host)| {
                let host = host.with_context(|| format!("unreadable host report for {name}"))?;
                Ok((name, host))
            })
            .collect::<Result<_>>()?;
        self.prune(p, &hosts).await
    }

    pub(crate) async fn relieve(&self, p: &mut Plan) -> Result<()> {
        if size(&*p)? > Limits::bytes(p.limits.pressure)
            && let Err(e) = self.reduce(p).await
        {
            // The save decides. Until the hub refuses it there is room.
            tracing::warn!(error = %e, "cannot prune the deploy set");
        }
        Ok(())
    }
}

impl Host {
    pub(crate) fn prune(&mut self, p: &Plan) -> Result<()> {
        for (unit, r) in &mut self.units {
            r.prune(unit, p);
        }
        self.make_room()?;
        if size(&*self)? <= round::ADMIT_LIMIT {
            for r in self.units.values_mut() {
                // This stop came before any work. There is room again.
                if r.state == State::Broken
                    && r.reason.as_deref() == Some(proto::DEPLOY_HISTORY_FULL)
                {
                    r.state = State::Idle;
                    r.reason = None;
                }
            }
        }
        Ok(())
    }

    /// Retire the oldest finished orders of a large report. An older agent
    /// does not know the journal's fences, so after a rollback of deploy it
    /// refuses only the orders whose outcome is still here.
    pub(crate) fn make_room(&mut self) -> Result<()> {
        if size(&*self)? <= Limits::bytes(self.limits.retire) {
            return Ok(());
        }
        let rest = Limits::bytes(self.limits.rest);
        let mut finished = Vec::new();
        for (unit, r) in &mut self.units {
            // Recovery of an order under way still reads its outcome.
            if matches!(r.state, State::Idle | State::Broken) {
                r.journal.forget_refusals();
                for (sequence, id, outcome) in r.journal.finished() {
                    // At most this much goes: `dirty` can hold the ID too.
                    let bytes = size(outcome)? + 2 * id.len() + 8;
                    finished.push((sequence, unit.clone(), id.to_owned(), bytes));
                }
            }
        }
        finished.sort();
        let mut finished = finished.into_iter().peekable();
        while finished.peek().is_some() {
            let mut excess = size(&*self)?.saturating_sub(rest);
            if excess == 0 {
                break;
            }
            while excess > 0
                && let Some((_, unit, id, bytes)) = finished.next()
            {
                let r = self.units.get_mut(&unit).context("missing unit")?;
                r.journal.retire(&id);
                excess = excess.saturating_sub(bytes);
            }
        }
        Ok(())
    }

    /// Drop finished restarts that neither the rules nor the set still name.
    pub(crate) fn drop_restarts(&mut self, holds: &Set<u64>, answers: Option<&Map<u64, Value>>) {
        let extra = self.restarts.len().saturating_sub(self.limits.restarts);
        let old: Vec<_> = self
            .restarts
            .iter()
            .take(extra)
            .filter(|(id, r)| {
                r.finished() && !holds.contains(id) && answers.is_none_or(|a| !a.contains_key(id))
            })
            .map(|(id, _)| *id)
            .collect();
        for id in old {
            self.restarts.remove(&id);
        }
    }
}

impl Record {
    /// Keep failures that the plan could still select.
    pub(crate) fn prune(&mut self, unit: &str, p: &Plan) {
        // No landing yet: the set cannot say which versions are gone.
        let Some(landed) = p.landed.get(unit) else {
            return;
        };
        let used = [&self.deploy.installed, &self.deploy.prior];
        self.deploy
            .failed
            .retain(|v, _| landed.contains_key(v) || used.iter().any(|u| u.as_ref() == Some(v)));
        self.failed_builds.retain(|id| {
            p.builds.contains_key(id) || *id == self.build || self.prior_build.as_ref() == Some(id)
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUN: &str = "20261218-1722";

    fn limits() -> Limits {
        Limits::default()
    }

    fn plan() -> Plan {
        Plan {
            fences: Some(Fences::default()),
            ..Default::default()
        }
    }
    fn roll() -> Roll {
        Roll {
            unit: "builder".into(),
            version: "2".repeat(40),
            ..Default::default()
        }
    }

    #[test]
    fn only_an_id_that_deploy_issued_has_its_shape() {
        let digest = digest("order");
        let id = order_id(41, &digest);
        assert!(hgl_ai_kit::hub::is_id(&id));
        assert_eq!(sequence(&id), Some(41));
        assert!(own_order(&id) && own_order(&digest));
        for other in ["signed-roll", "01JFH6F00000000000000000R1", "41-ab", ""] {
            assert!(!own_order(other), "{other}");
        }
        assert!(!own_order(&hgl_ai_kit::hub::new_id()));
        assert_eq!(sequence(&format!("+{id}")), None);
    }

    #[test]
    fn a_request_older_than_the_history_is_refused() {
        let mut p = plan();
        let time = |n: usize| format!("20261218T{n:06}Z");
        for n in 1..=limits().requests + 5 {
            assert!(
                p.take_request(&format!("r{n}"), time(n), roll()).unwrap(),
                "{n}"
            );
            assert!(!p.take_request(&format!("r{n}"), time(n), roll()).unwrap());
            p.asks.clear();
        }
        assert_eq!(p.fences.as_ref().unwrap().requests.len(), limits().requests);
        for n in 1..=5 {
            assert!(p.take_request(&format!("r{n}"), time(n), roll()).is_err());
        }
        assert!(
            !p.take_request("r6", time(6), roll()).unwrap() && p.asks.is_empty(),
            "a request in the history is taken once"
        );
    }

    #[test]
    fn requests_of_an_older_service_leave_room_for_signed_orders() {
        let order = SignedOrder {
            order: proto::Order {
                id: "signed".into(),
                operation: Operation {
                    host: "demo".into(),
                    unit: "builder".into(),
                    prior: "1".repeat(40),
                    version: "2".repeat(40),
                    build: "20261218-161000-2b3c4d".into(),
                },
            },
            signer: String::new(),
            signature: String::new(),
        };
        let signed = || Roll {
            signed: Some(order.clone()),
            ..roll()
        };
        let time = || "20261218T000001Z".to_owned();
        let mut p = Plan {
            seen: (0..limits().signed + 5)
                .map(|n| format!("old{n}"))
                .collect(),
            ..Default::default()
        };
        p.seen.insert(digest("an order of its own"));
        p.fence_legacy();
        assert_eq!(p.seen.len(), limits().signed + 5);
        let mut p: Plan = serde_json::from_value(json!(p)).unwrap();
        for n in 0..limits().signed {
            assert!(p.take_request(&format!("s{n}"), time(), signed()).unwrap());
            p.asks.clear();
        }
        assert!(p.take_request("more", time(), signed()).is_err());
        assert!(!p.take_request("old0", time(), roll()).unwrap());
        assert!(!p.take_request("s0", time(), signed()).unwrap());
    }

    #[test]
    fn an_override_still_has_room_when_ordinary_rolls_fill_the_queue() {
        let mut p = plan();
        let time = || "20261218T000001Z".to_owned();
        for n in 0..limits().asks {
            p.take_request(&format!("r{n}"), time(), roll()).unwrap();
        }
        assert!(p.take_request("more", time(), roll()).is_err());
        let force = Roll {
            force: Some("o".into()),
            ..roll()
        };
        assert!(p.take_request("o", time(), force).unwrap());
        // The order for a retried build makes room. It could never roll.
        let pinned = "20261218-161000-2b3c4d";
        p.asks.get_mut("r0").unwrap().builds = Map::from([("linux-x86_64".into(), pinned.into())]);
        p.asks.remove("o");
        p.retried
            .insert(pinned.into(), "20261218-161001-2b3c4d".into());
        assert!(p.take_request("more", time(), roll()).unwrap());
        assert!(!p.asks.contains_key("r0"));
    }

    #[test]
    fn an_awaited_build_passes_a_fence_only_at_the_place_that_was_checked() {
        let version = "2".repeat(40);
        let id = |n: u32| format!("20261218-1610{n:02}-2b3c4d");
        let at = |platform: &str| place("builder", &version, platform);
        let op = |n: u32| Operation {
            host: "demo".into(),
            unit: "builder".into(),
            prior: "1".repeat(40),
            version: version.clone(),
            build: id(n),
        };
        let host = |platform: &str| Host {
            platform: platform.into(),
            ..Default::default()
        };
        let mut p = plan();
        let fence = |p: &mut Plan, platform: &str, n: u32| {
            raise(
                &mut p.fences.as_mut().unwrap().builds,
                &at(platform),
                &id(n),
            );
        };
        fence(&mut p, "macos-arm64", 5);
        let linux = host("linux-x86_64");
        assert_eq!(
            p.awaits(&op(3), Some(&linux)).unwrap(),
            Some(at("linux-x86_64"))
        );
        // Any place may be the build's while the target has no platform.
        for target in [None, Some(&host(""))] {
            assert!(p.awaits(&op(3), target).is_err());
            assert_eq!(p.awaits(&op(6), target).unwrap(), None);
        }
        let mut waiting = roll();
        waiting.awaits = p.awaits(&op(3), Some(&linux)).unwrap();
        waiting.signed = Some(SignedOrder {
            order: Order {
                id: "signed".into(),
                operation: op(3),
            },
            signer: String::new(),
            signature: String::new(),
        });
        p.asks.insert("signed".into(), waiting);
        fence(&mut p, "linux-x86_64", 9);
        let event = |platform: &str, arch: &str| json!({"unit":"builder","version":version,"platform":platform,"arch":arch});
        assert!(!p.late_build(&id(3), &event("linux", "x86_64")));
        assert!(p.late_build(&id(3), &event("macos", "aarch64")));
        assert!(p.late_build(&id(4), &event("linux", "x86_64")));
    }

    #[test]
    fn an_older_set_fences_every_run_that_it_displaced() {
        let id = |n: u32| format!("{RUN}{n:02}-abcdef");
        let mut p = Plan::default();
        p.runs.insert("build".into(), id(1));
        for n in [1, 2, 3] {
            p.verdicts.insert(id(n), "pass".into());
        }
        p.fence_legacy();
        for n in [2, 3] {
            assert!(!p.late_run(&id(n), "build"), "still known");
            p.verdicts.remove(&id(n));
            assert!(p.late_run(&id(n), "build"));
        }
        assert!(!p.late_run(&id(4), "build") && !p.late_run(&id(2), "other"));
        assert!(!p.late_run(&id(1), "build"));
    }

    #[test]
    fn finished_restarts_go_once_neither_side_names_them() {
        let boot = "20261218T000000Z".to_owned();
        let mut host = Host::default();
        host.services.insert("bridge".into());
        let mut p = plan();
        let answers = p.drains.entry("demo".into()).or_default();
        for id in 0..40 {
            answers.insert(id, json!({"outcome":"stopped"}));
            host.restarts.insert(id, Restart::Done);
        }
        host.restarts.insert(3, Restart::Waiting(boot.clone()));
        // The set goes first. The agent would act on an answer again.
        host.drop_restarts(&Set::new(), p.drains.get("demo"));
        assert_eq!(host.restarts.len(), 40);
        let hosts = Map::from([("demo".to_owned(), host)]);
        p.drop_drains(&hosts);
        assert_eq!(p.drains["demo"].len(), limits().restarts + 1);
        assert!(p.drains["demo"].contains_key(&3));
        let mut host = hosts.into_values().next().unwrap();
        host.drop_restarts(&Set::from([5]), p.drains.get("demo"));
        let left: Vec<_> = host.restarts.keys().copied().collect();
        assert_eq!(left[..3], [3, 5, 24]);
        assert_eq!(left.len(), limits().restarts + 2);
    }

    #[test]
    fn a_start_clears_only_a_stop_for_a_full_history() {
        let outcome = |state: &str| agent::Outcome {
            state: state.into(),
            signer: Some("install/U".into()),
            ..Default::default()
        };
        let record = |state, reason: Option<&str>| Record {
            deploy: DeployRecord {
                state,
                reason: reason.map(String::from),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut host = Host::default();
        for (unit, state, reason) in [
            ("builder", State::Broken, Some(proto::DEPLOY_HISTORY_FULL)),
            ("tester", State::Broken, Some("rollback failed")),
            ("rules", State::Verifying, None),
        ] {
            let mut r = record(state, reason);
            r.journal.results.insert("order".into(), outcome("x"));
            host.units.insert(unit.into(), r);
        }
        let mut full = Host::default();
        let mut r = record(State::Broken, Some(proto::DEPLOY_HISTORY_FULL));
        r.failed
            .insert("2".repeat(40), "x".repeat(round::ADMIT_LIMIT));
        full.units.insert("builder".into(), r);

        host.prune(&plan()).unwrap();
        assert_eq!(host.units["builder"].state, State::Idle);
        assert_eq!(host.units["builder"].reason, None);
        assert_eq!(host.units["tester"].state, State::Broken);
        for r in host.units.values() {
            assert!(r.journal.results.contains_key("order"), "there is room");
        }
        full.prune(&plan()).unwrap();
        assert_eq!(full.units["builder"].state, State::Broken);
        // Once the plan knows the unit's versions, the failure goes too.
        let mut p = plan();
        p.landed.insert("builder".into(), Map::new());
        full.prune(&p).unwrap();
        assert_eq!(full.units["builder"].state, State::Idle);
    }

    #[test]
    fn a_large_report_retires_its_oldest_finished_orders() {
        let outcome = || agent::Outcome {
            state: "x".repeat(400),
            signer: Some("install/U".into()),
            ..Default::default()
        };
        let own = |n: u64| order_id(n, &digest(n));
        let mut host = Host::default();
        for (unit, state) in [
            ("builder", State::Idle),
            ("rules", State::Verifying),
            ("tester", State::Broken),
        ] {
            let r = Record {
                deploy: DeployRecord {
                    state,
                    ..Default::default()
                },
                ..Default::default()
            };
            host.units.insert(unit.into(), r);
        }
        let add = |host: &mut Host, unit: &str, id: String| {
            let journal = &mut host.units.get_mut(unit).unwrap().journal;
            journal.dirty.insert(id.clone());
            journal.results.insert(id, outcome());
        };
        // The orders of an older service, then ours, in turn on two units.
        for n in 0..50 {
            add(&mut host, "builder", digest(n));
        }
        add(&mut host, "rules", own(1));
        let retire = Limits::bytes(limits().retire);
        let rest = Limits::bytes(limits().rest);
        let mut n = 1;
        while size(&host).unwrap() <= retire - 1024 {
            n += 1;
            add(&mut host, ["builder", "tester"][n as usize % 2], own(n));
        }
        let before = json!(host);
        host.make_room().unwrap();
        assert_eq!(json!(host), before, "there is room");
        for _ in 0..4 {
            n += 1;
            add(&mut host, ["builder", "tester"][n as usize % 2], own(n));
        }
        host.make_room().unwrap();
        let bytes = size(&host).unwrap();
        assert!(bytes <= rest && bytes > rest - 1024, "{bytes}");
        // Recovery reads the outcome of an order under way.
        assert!(host.units["rules"].journal.results.contains_key(&own(1)));
        let journal = |n: u64| &host.units[["builder", "tester"][n as usize % 2]].journal;
        let kept = |n: &u64| journal(*n).results.contains_key(&own(*n));
        let oldest = (2..=n).find(kept).unwrap();
        assert!(oldest > 2 && (oldest..=n).all(|n| kept(&n)), "{oldest}");
        for n in 2..=n {
            assert!(journal(n).taken(&own(n)), "{n}");
            assert_eq!(journal(n).dirty.contains(&own(n)), kept(&n));
        }
        assert!(!journal(n).taken(&own(n + 2)));
        let builder = &host.units["builder"].journal;
        for n in 0..50 {
            let id = digest(n);
            assert!(builder.taken(&id) && !builder.results.contains_key(&id));
        }
    }

    #[test]
    fn an_exhausted_order_sequence_names_its_source() {
        let mut host = Host::default();
        for (unit, newest) in [("builder", 7), ("tester", u64::MAX)] {
            let mut r = Record::default();
            r.journal
                .results
                .insert(order_id(newest, &digest(unit)), Default::default());
            host.units.insert(unit.into(), r);
        }
        let mut hosts = Map::from([("bad".to_owned(), host), ("good".into(), Host::default())]);
        let mut p = plan();
        p.orders = 9;
        let error = next_order(&p, &hosts).unwrap_err().to_string();
        assert!(error.contains("tester in doc.deploy.host.bad"), "{error}");
        hosts.get_mut("bad").unwrap().units.remove("tester");
        assert_eq!(next_order(&p, &hosts).unwrap(), 10);
        p.orders = 2;
        assert_eq!(next_order(&p, &hosts).unwrap(), 8);
        p.orders = u64::MAX;
        let error = next_order(&p, &hosts).unwrap_err().to_string();
        assert!(error.contains(SET), "{error}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_long_retry_chain_keeps_only_its_end() {
        let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        let hub = hub.connect("deploy");
        let schemas = Schemas::open(PathBuf::from("../../contracts")).unwrap();
        let proof = Proof {
            hub: &hub,
            schemas: &schemas,
            repo: "hgl-ai",
            manifests: std::path::Path::new(""),
        };
        let version = "2".repeat(40);
        let id = |n: u64| format!("20261218-{n:06}-abcdef");
        let mut p = plan();
        p.wanted.insert("builder".into(), version.clone());
        p.landed.insert(
            "builder".into(),
            Map::from([(version.clone(), vec!["linux-x86_64".into()])]),
        );
        for n in 0..1000 {
            p.builds.insert(
                id(n),
                Artifact {
                    unit: "builder".into(),
                    version: version.clone(),
                    platform: "linux-x86_64".into(),
                    without: vec![],
                    passed: n == 0,
                    evidence: String::new(),
                    seq: n + 1,
                },
            );
            p.retried.insert(id(n), id(n + 1));
        }
        p.build_dispatches.insert(id(1000), 1001);
        proof.prune(&mut p, &Map::new()).await.unwrap();
        assert_eq!(p.builds.len(), limits().attempts + 1);
        assert_eq!(p.retried[&id(0)], id(1000));
        assert_eq!(p.retried.len(), limits().attempts + 1);
        assert_eq!(p.build_dispatches[&id(1000)], 1001);
        assert_eq!(p.last_retry(&id(0)).unwrap(), id(1000));
        let event = |n| {
            json!({"id":id(n),"unit":"builder","version":version,
                   "platform":"linux","arch":"x86_64"})
        };
        assert!(p.late_build(&id(5), &event(5)));
        for n in [0, 999, 1000, 1001] {
            assert!(!p.late_build(&id(n), &event(n)), "{n}");
        }
    }
}
