//! Both deploy documents have a size limit. Keep what a decision can still
//! read, and a fence that refuses late copies of what was dropped.
use super::*;
use limits::Limits;
use proof::{Artifact, Closed, Proof, Roll};
use restart::Restart;

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Fences {
    // Version and platform to the newest build ID dropped there, or without
    // a platform for a version not in use. Build and run IDs start with their
    // UTC time, so they sort by age.
    builds: Map<String, String>,
    // The same to the latest place of an attempt dropped there. An event can
    // still rank a kept attempt before it, and that one then proves nothing.
    #[serde(skip_serializing_if = "Map::is_empty")]
    builds_at: Map<String, u64>,
    // Build to the runs that others displaced, in that order, and to the
    // newest one dropped from that list.
    pub(crate) displaced: Map<String, Vec<String>>,
    runs: Map<String, String>,
    #[serde(skip_serializing_if = "Map::is_empty")]
    runs_at: Map<String, u64>,
    // Host to the newest hold whose drain answer was dropped, and to the
    // older holds whose answer is still to come.
    drains: Map<String, u64>,
    awaited: Map<String, Set<u64>>,
    // A missing report retires only a host that has reported before.
    #[serde(skip_serializing_if = "Set::is_empty")]
    reported: Set<String>,
    // Last report still awaiting a reboot or its services, or a stopped
    // bridge answer received since that report. Clearing a hold is not completion.
    #[serde(skip_serializing_if = "Set::is_empty")]
    restarting: Set<String>,
    // Through this place, a retired host's up events belong to its old report.
    #[serde(skip_serializing_if = "Map::is_empty")]
    retired_up: Map<String, u64>,
    // Unit to the newest build ID dropped with no known landing.
    unlanded: Map<String, String>,
    #[serde(skip_serializing_if = "Map::is_empty")]
    unlanded_at: Map<String, u64>,
    // Unit to where landings were dropped: the first and the last place of
    // each group with no known landing of the unit or a release in between.
    #[serde(skip_serializing_if = "Map::is_empty")]
    landings: Map<String, Vec<(u64, u64)>>,
    // Unit to the time and the commit of the newest landing dropped.
    #[serde(skip_serializing_if = "Map::is_empty")]
    landed_until: Map<String, (i64, String)>,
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

fn raise_at(fences: &mut Map<String, u64>, key: &str, at: u64) {
    let fence = fences.entry(key.into()).or_default();
    *fence = at.max(*fence);
}

impl Fences {
    // `known` has the places that stay apart, and so do the newest `most` groups.
    fn drop_landings(&mut self, unit: &str, dropped: Vec<u64>, known: &Set<u64>, most: usize) {
        if dropped.is_empty() {
            return;
        }
        let groups = self.landings.entry(unit.into()).or_default();
        groups.extend(dropped.into_iter().map(|at| (at, at)));
        groups.sort_unstable();
        let old = groups.len().saturating_sub(most);
        let mut merged: Vec<(u64, u64)> = Vec::new();
        for (n, (first, last)) in groups.drain(..).enumerate() {
            match merged.last_mut() {
                Some(group)
                    if first <= group.1
                        || n < old && known.range(group.1..=first).next().is_none() =>
                {
                    group.1 = last.max(group.1);
                }
                _ => merged.push((first, last)),
            }
        }
        *groups = merged;
    }

    fn drop_build(&mut self, key: &str, id: &str, at: Option<u64>) {
        raise(&mut self.builds, key, id);
        if let Some(at) = at {
            raise_at(&mut self.builds_at, key, at);
        }
    }

    fn drop_unlanded(&mut self, unit: &str, id: &str, at: Option<u64>) {
        raise(&mut self.unlanded, unit, id);
        if let Some(at) = at {
            raise_at(&mut self.unlanded_at, unit, at);
        }
    }

    // The fences of a version follow it out of use, and then join those of
    // its unit: a copy of its landing can bring it back.
    fn retire(&mut self, live: &Set<(String, String)>, known: &Set<(String, String)>) {
        let builds = std::mem::take(&mut self.builds);
        let mut places = std::mem::take(&mut self.builds_at);
        for (key, id) in builds {
            let at = places.remove(&key);
            let Some((unit, rest)) = key.split_once('@') else {
                continue;
            };
            let version = rest.split('/').next().unwrap_or(rest);
            let of = (unit.to_owned(), version.to_owned());
            if live.contains(&of) {
                self.drop_build(&key, &id, at);
            } else if known.contains(&of) {
                self.drop_build(&place(unit, version, ""), &id, at);
            } else {
                self.drop_unlanded(unit, &id, at);
            }
        }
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
        .flat_map(|(host, h)| {
            let units = h.units.iter().chain(&h.left);
            units.map(move |(unit, r)| (host, unit, r))
        })
        .map(|(host, unit, r)| (r.newest(), Some((host, unit))))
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

/// The newest order that any host has taken.
pub(crate) fn newest_order(hosts: &Map<String, Host>) -> u64 {
    hosts.values().map(Host::newest).max().unwrap_or_default()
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
        let fences = self.fences.as_ref()?;
        let (version, _) = place.split_once('/')?;
        let (unit, landed) = version.split_once('@')?;
        let mut all = vec![
            fences.builds.get(place),
            fences.builds.get(&format!("{version}/")),
        ];
        if !self.landing_known(unit, landed) {
            all.push(fences.unlanded.get(unit));
        }
        let fence = all.into_iter().flatten().max()?;
        (id <= fence.as_str()).then_some(fence)
    }

    /// An attempt that was dropped at the same place ranks after this one.
    pub(crate) fn build_gap(&self, a: &Artifact) -> bool {
        let keys = [place_of(a), place(&a.unit, &a.version, "")];
        self.fences.as_ref().is_some_and(|f| {
            let mut dropped = keys.iter().filter_map(|key| f.builds_at.get(key));
            dropped.any(|dropped| *dropped > a.seq)
        })
    }

    /// A run of the build that was dropped ranks after this place.
    pub(crate) fn run_gap(&self, build: &str, at: u64) -> bool {
        let fences = self.fences.as_ref();
        fences.is_some_and(|f| f.runs_at.get(build).is_some_and(|dropped| *dropped > at))
    }

    /// A landing of the unit that was dropped can be after one place, and up
    /// to the other.
    pub(crate) fn landing_gap(&self, unit: &str, at: u64, end: u64) -> bool {
        let fences = self.fences.as_ref();
        let dropped = fences.and_then(|f| f.landings.get(unit));
        let mut dropped = dropped.into_iter().flatten();
        dropped.any(|(first, last)| *last > at && *first <= end)
    }

    /// A landing at this place that is a copy of one that was dropped, or of an
    /// older one: a copy has the time of the first event.
    pub(crate) fn dropped_landing(&self, unit: &str, head: &str, at: u64, time: i64) -> bool {
        let Some(fences) = &self.fences else {
            return false;
        };
        let last = fences.landings.get(unit).and_then(|all| all.last());
        !self.landing_known(unit, self.version_at(unit, head))
            && last.is_some_and(|(_, last)| at > *last)
            && fences
                .landed_until
                .get(unit)
                .is_some_and(|(until, newest)| time < *until || time == *until && head == newest)
    }

    fn known_build(&self, id: &str) -> bool {
        self.builds.contains_key(id)
            || self.unbuilt.contains_key(id)
            || self.build_dispatches.contains_key(id)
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
    fn settle_pins(&mut self, hosts: &Map<String, Host>, at: &str) {
        let mut settled = Vec::new();
        for (id, roll) in &self.asks {
            if let Some(signed) = &roll.signed
                && roll.awaits.is_none()
                && let Some(host) = hosts.get(&signed.order.operation.host)
            {
                settled.push((id.clone(), self.awaits(&signed.order.operation, Some(host))));
            }
        }
        for (id, place) in settled {
            match place {
                Ok(place) => {
                    if let Some(roll) = self.asks.get_mut(&id) {
                        roll.awaits = place;
                    }
                }
                Err(e) => self.close(&id, &e.to_string(), at),
            }
        }
    }

    /// An unknown build that is no newer than one dropped at its place. Its
    /// event is ignored, so say why: the unit only shows that it waits.
    pub(crate) fn late_build(&self, id: &str, b: &Value) -> bool {
        let place = place_of(&self.summary(b, 0));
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

    /// Keep the fences of a landing under the version that its build names.
    pub(crate) fn move_fences(&mut self, unit: &str, head: &str, version: &str) {
        let Some(fences) = &mut self.fences else {
            return;
        };
        let from = format!("{unit}@{head}/");
        let old: Vec<_> = fences.builds.keys().cloned().collect();
        for key in old {
            if let Some(platform) = key.strip_prefix(&from)
                && let Some(id) = fences.builds.remove(&key)
            {
                let at = fences.builds_at.remove(&key);
                fences.drop_build(&place(unit, version, platform), &id, at);
            }
        }
    }

    // An unknown landing came after some results of the unit without one were
    // dropped. A failure can be among them, so only a newer build counts.
    pub(crate) fn fence_unlanded(&mut self, unit: &str, version: &str) {
        if self.landing_known(unit, version) {
            return;
        }
        let fences = self.fences.get_or_insert_default();
        if let Some(newest) = fences.unlanded.get(unit).cloned() {
            let at = fences.unlanded_at.get(unit).copied();
            fences.drop_build(&place(unit, version, ""), &newest, at);
        }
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

    pub(crate) fn late_up(&self, host: &str, at: u64) -> bool {
        self.fences
            .as_ref()
            .and_then(|f| f.retired_up.get(host))
            .is_some_and(|end| at <= *end)
    }

    pub(crate) fn note_stopped(&mut self, host: &str) {
        if let Some(fences) = &mut self.fences
            && fences.reported.contains(host)
        {
            fences.restarting.insert(host.into());
        }
    }

    /// An unknown answer to a hold no newer than one dropped for its host.
    /// The agent has finished that restart and would act on it again.
    pub(crate) fn late_drain(&self, host: &str, hold: u64) -> bool {
        self.drains
            .get(host)
            .is_none_or(|answers| !answers.contains_key(&hold))
            && self.fences.as_ref().is_some_and(|f| {
                f.drains.get(host).is_some_and(|fence| hold <= *fence)
                    && f.awaited.get(host).is_none_or(|ids| !ids.contains(&hold))
            })
    }

    /// Whether this request was taken before, as far back as the history goes.
    pub(crate) fn took_request(&self, id: &str) -> bool {
        let fences = self.fences.as_ref();
        self.seen.contains(id) || fences.is_some_and(|f| f.requests.contains_key(id))
    }

    /// Queue a request once. False means that it was taken before. `time` is
    /// the sender's and orders the history. The wait starts `now`, by our clock.
    pub(crate) fn take_request(
        &mut self,
        id: &str,
        time: String,
        now: String,
        mut roll: Roll,
    ) -> Result<bool> {
        let limits = self.limits.values;
        if self.took_request(id) {
            return Ok(false);
        }
        if self.asks.len() >= limits.asks {
            self.close_retried(&now);
        }
        let fences = self.fences.get_or_insert_default();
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
                "signed order history is full, limit signed is {}, \
                 use `hgl-ai deploy override roll UNIT@VERSION --reason TEXT`",
                limits.signed
            );
            self.seen.insert(id.into());
        } else {
            ensure!(
                time > fences.requests_before,
                "request is older than the request history, limit requests is {}",
                limits.requests
            );
            fences.requests.insert(id.into(), time.clone());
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
        roll.since = now;
        roll.taken_at = Some(self.seq);
        self.asks.insert(id.into(), roll);
        Ok(true)
    }

    /// End a request without its roll: say why in deploy status, and want
    /// again what was wanted before it, or what landed since. A later roll can
    /// have replaced the version already, or another request can want it too.
    /// A request that moved some host must not turn back by itself.
    pub(crate) fn close(&mut self, id: &str, reason: &str, at: &str) {
        let Some(roll) = self.end(id, reason, at) else {
            return;
        };
        let same = |r: &Roll| r.unit == roll.unit && r.version == roll.version;
        let last = self.roll_of(&roll.unit);
        let last = last.filter(|(version, _)| *version == roll.version);
        let Some(at) = last.map(|(_, at)| *at) else {
            return;
        };
        // The last roll keeps its place and the prior version that its own request named,
        // whichever of those for this version ends first.
        if roll.set_at != Some(at) || roll.adopted {
            return;
        }
        // This one moved no host. Its roll gives way to the last one before it, as if it had
        // never been: that of a request that still waits, or the one it found, whose request
        // can have ended.
        let others = self.asks.values().filter(|r| same(r));
        let others = others.filter_map(|r| Some((r.set_at?, &r.version, &r.prior)));
        let found = roll.instead_of.as_ref().zip(roll.instead_at);
        let found = found.map(|(version, at)| (at, version, &roll.instead_prior));
        let before = others.chain(found).max_by_key(|(at, ..)| *at);
        let (before, prior) = before
            .map(|(at, version, prior)| ((version.clone(), at), prior.clone()))
            .unzip();
        self.set_roll(&roll.unit, before, prior.flatten());
    }

    fn end(&mut self, id: &str, reason: &str, at: &str) -> Option<Roll> {
        let roll = self.asks.remove(id)?;
        tracing::warn!(%id, unit = %roll.unit, version = %roll.version, %reason, "roll given up");
        self.closed.push(Closed {
            id: id.into(),
            unit: roll.unit.clone(),
            version: roll.version.clone(),
            reason: reason.into(),
            at: at.into(),
            roll: None,
        });
        self.trim_closed();
        Some(roll)
    }

    /// An ordinary request sets the target of its unit, once. Another one
    /// that waits can have put the present target there, and it can end first.
    pub(crate) fn set_target(&mut self, id: &str) {
        let Some(ask) = self.asks.get(id).filter(|ask| ask.set_at.is_none()) else {
            return;
        };
        let (unit, version) = (ask.unit.clone(), ask.version.clone());
        let wanted = self.wanted.get(&unit);
        let mut others = self.asks.values().filter(|r| {
            r.unit == unit && Some(&r.version) == wanted && r.set_at.is_some() && !r.adopted
        });
        let (instead_of, instead_at, instead_prior) = match (others.next(), self.roll_of(&unit)) {
            (Some(other), _) => (
                other.instead_of.clone(),
                other.instead_at,
                other.instead_prior.clone(),
            ),
            (_, Some((version, at))) => {
                let prior = self.prior_of(&unit).cloned();
                (Some(version.clone()), Some(*at), prior)
            }
            _ => (wanted.cloned(), None, None),
        };
        let (at, prior) = (self.seq, ask.prior.clone());
        if let Some(ask) = self.asks.get_mut(id) {
            ask.set_at = Some(at);
            (ask.instead_of, ask.instead_at) = (instead_of, instead_at);
            ask.instead_prior = instead_prior;
        }
        self.set_roll(&unit, Some((version, at)), prior);
    }

    /// An order of `request`, if any, moved its host. A request for that
    /// version ends once every host has the build. Until then its wait starts
    /// again. This holds for each one that waits, not only for the one that
    /// gave the order. One that names its builds waits for those alone.
    pub(crate) fn rolled(
        &mut self,
        op: &Operation,
        request: Option<&str>,
        hosts: &Map<String, Host>,
        at: &str,
    ) {
        self.keep_target(op, request, hosts);
        self.finish_rolls(hosts);
        let same = |r: &Roll| r.unit == op.unit && r.version == op.version;
        let met: Vec<_> = self
            .asks
            .iter()
            .filter(|(_, r)| same(r) && self.met(r, hosts))
            // An ordinary one that has yet to set the target must still do so.
            .filter(|(id, r)| {
                let ordinary = r.signed.is_none() && r.force.is_none();
                !ordinary || r.set_at.is_some() || request == Some(id.as_str())
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in met {
            self.asks.remove(&id);
        }
        let own = |r: &Roll| match &r.signed {
            Some(signed) => signed.order.operation == *op,
            None => r.force.is_none() || r.builds.values().any(|build| *build == op.build),
        };
        for r in self.asks.values_mut().filter(|r| same(r) && own(r)) {
            r.adopted = true;
            r.since = at.into();
            r.interrupted = 0;
        }
    }

    // Want what an override or a signed order rolled, or the next tick undoes
    // it. A signed order is for one host and so cannot change what is wanted
    // on another. `Fleet::refusal` asks for a pin there.
    fn keep_target(&mut self, op: &Operation, request: Option<&str>, hosts: &Map<String, Host>) {
        let Some(roll) = request.and_then(|id| self.asks.get(id)) else {
            return;
        };
        let everywhere = || {
            let mut records = hosts.values().filter_map(|h| h.units.get(&op.unit));
            records.all(|r| r.installed.as_ref() == Some(&op.version))
        };
        if (roll.force.is_some() || roll.signed.is_some() && everywhere())
            && let Some(at) = roll.taken_at
            && self.roll_of(&op.unit).is_none_or(|(_, last)| *last <= at)
        {
            let prior = roll.prior.clone();
            self.set_roll(&op.unit, Some((op.version.clone(), at)), prior);
        }
    }

    /// An order of this request ended before the install, and nothing refused
    /// it. True if the request can give another one: a signed one names a
    /// single order, and one that never gets through holds up the others.
    pub(crate) fn order_again(&mut self, id: &str) -> bool {
        let most = self.limits.interruptions;
        let Some(roll) = self.asks.get_mut(id).filter(|r| r.signed.is_none()) else {
            return false;
        };
        roll.interrupted += 1;
        roll.interrupted < most
    }

    fn met(&self, r: &Roll, hosts: &Map<String, Host>) -> bool {
        if let Some(signed) = &r.signed {
            let op = &signed.order.operation;
            let host = hosts.get(&op.host).and_then(|h| h.units.get(&op.unit));
            return host.is_some_and(|record| {
                record.installed.as_ref() == Some(&op.version) && record.build == op.build
            });
        }
        let builds = if r.force.is_some() {
            Some(&r.builds)
        } else {
            let entry = self.release.units.get(&r.unit);
            entry
                .filter(|entry| entry.version == r.version)
                .map(|entry| &entry.builds)
        };
        builds.is_some_and(|builds| {
            hosts.values().all(|h| {
                h.units.get(&r.unit).is_none_or(|record| {
                    record.installed.as_ref() == Some(&r.version)
                        && builds.get(&h.platform) == Some(&record.build)
                })
            })
        })
    }

    /// The list is as long as the setting says, while the set has room.
    pub(crate) fn trim_closed(&mut self) {
        let mut extra = self.closed.len().saturating_sub(self.requests.closed);
        if let Ok(size) = size(&*self) {
            let mut over = size.saturating_sub(Limits::bytes(self.limits.pressure));
            for (n, closed) in self.closed.iter().enumerate() {
                let bytes = self::size(closed).unwrap_or_default() + 1;
                if n >= extra {
                    if over == 0 {
                        break;
                    }
                    extra = n + 1;
                }
                over = over.saturating_sub(bytes);
            }
        }
        self.closed.drain(..extra);
    }

    // A retried build never satisfies the order that pinned it.
    fn close_retried(&mut self, at: &str) {
        let retried = |id: &String| self.retried.contains_key(id);
        let ended: Vec<_> = self
            .asks
            .iter()
            .filter_map(|(id, r)| {
                let signed = r.signed.as_ref().map(|s| &s.order.operation.build);
                let build = r.builds.values().chain(signed).find(|id| retried(id))?;
                Some((
                    id.clone(),
                    format!("{build} was replaced, name a new build"),
                ))
            })
            .collect();
        for (id, reason) in ended {
            self.close(&id, &reason, at);
        }
    }

    /// A host has taken an order that this set never gave: the set was restored. Its overrides
    /// can all have been carried out since, and an override goes over a pin. The one of the
    /// flight ends with that.
    pub(crate) fn drop_old_overrides(&mut self, newest: u64, at: &str) {
        let flight = self.flight.as_ref().and_then(|f| f.request.clone());
        let old = self.asks.iter().filter(|(_, r)| r.force.is_some());
        let old = old.filter(|(id, _)| Some(*id) != flight.as_ref());
        let old: Vec<_> = old.map(|(id, _)| id.clone()).collect();
        for id in old {
            let why = "the set was restored, and this override can have been carried out since. \
                       Ask again if it was not";
            self.close(&id, why, at);
        }
        // Once, or a new override would end so, too.
        self.orders = newest;
        self.old_flight = self.flight.as_ref().map(|f| f.id().into());
    }

    /// End the requests that can never roll, and those that waited too long.
    /// Only between flights: a request with an order under way has begun.
    pub(crate) fn close_requests(&mut self, hosts: &Map<String, Host>, now: hgl_ai_kit::Time) {
        let at = utc_stamp(now);
        let (rolls, wanted) = (self.places.as_ref().map(|p| &p.rolls), &self.wanted);
        self.closed.retain(|c| {
            let roll = rolls.and_then(|rolls| rolls.get(&c.unit));
            c.roll.is_none()
                || wanted.get(&c.unit) != Some(&c.version)
                || roll.is_none_or(|(version, at)| *version != c.version || c.roll != Some(*at))
        });
        self.close_retried(&at);
        let limit = self.requests.wait();
        let mut ended = Vec::new();
        for (id, r) in &mut self.asks {
            let landed = self
                .landed
                .get(&r.unit)
                .is_some_and(|versions| versions.contains_key(&r.version));
            if !landed {
                ended.push((id.clone(), format!("{} has not landed", r.version)));
            } else if r.force.is_some()
                && let Some(host) = hosts.values().find(|host| {
                    host.units.contains_key(&r.unit) && !r.builds.contains_key(&host.platform)
                })
            {
                // The host came after the operator chose the builds.
                ended.push((
                    id.clone(),
                    format!("it names no build for the host on {}", host.platform),
                ));
            } else if let Some(since) = hgl_ai_kit::clock::parse_stamp(&r.since) {
                if limit.is_some_and(|limit| now - since > limit) {
                    let stalled = self.stalled.get(&r.unit).or(self.blocked.as_ref());
                    let why = stalled.map_or("no reason", String::as_str);
                    ended.push((
                        id.clone(),
                        format!("waited for {}: {why}", self.requests.wait),
                    ));
                }
            } else {
                // An older service took it. Its time starts now.
                r.since.clone_from(&at);
            }
        }
        for (id, reason) in ended {
            self.close(&id, &reason, &at);
        }
        // One that has yet to set the target is too late if another version
        // landed since it was taken.
        let late: Vec<_> = self
            .asks
            .iter()
            .filter(|(_, r)| r.signed.is_none() && r.force.is_none() && r.set_at.is_none())
            .filter_map(|(id, r)| {
                self.wanted.get(&r.unit).filter(|now| **now != r.version)?;
                let places = self.places.as_ref()?;
                let found = places.found.get(&r.unit);
                let own = |version: &String| found.is_none_or(|found| !found.contains(version));
                let landings = self.landings_to(&r.unit, u64::MAX);
                let (last, place) = landings.into_iter().find(|(version, _)| own(version))?;
                (*last != r.version && place > r.taken_at?)
                    .then(|| (id.clone(), format!("{last} landed later")))
            })
            .collect();
        for (id, reason) in late {
            self.end(&id, &reason, &at);
        }
        // The roll of a request stands until a later landing or roll. Its
        // place stays, as that landing can turn out to be an earlier one.
        let replaced: Vec<_> = self
            .asks
            .iter()
            .filter(|(_, r)| r.set_at.is_some())
            .filter_map(|(id, r)| {
                let wanted = self.wanted.get(&r.unit).filter(|now| **now != r.version)?;
                Some((
                    id.clone(),
                    r.set_at,
                    format!("{wanted} landed or was asked for later"),
                ))
            })
            .collect();
        for (id, roll, reason) in replaced {
            self.end(&id, &reason, &at);
            if let Some(closed) = self.closed.last_mut().filter(|c| c.id == id) {
                closed.roll = roll;
            }
        }
    }

    // A package keeps every version that its release tree packs. The first
    // event of a landing can still come and put another one before it, so
    // `landings` of them stay: of a unit, and of a unit before each release in use.
    fn live_versions(&self, hosts: &Map<String, Host>) -> Set<(String, String)> {
        let mut live = Set::new();
        let mut add = |unit: &str, version: &str| {
            live.insert((unit.to_owned(), version.to_owned()));
        };
        for (unit, version) in self.wanted.iter().chain(&self.main_versions) {
            add(unit, version);
        }
        // A landing after the last roll can turn out to be an earlier one.
        for (unit, (version, _)) in self.places.iter().flat_map(|p| &p.rolls) {
            add(unit, version);
        }
        for (unit, entry) in &self.release.units {
            add(unit, &entry.version);
        }
        for roll in self.asks.values() {
            add(&roll.unit, &roll.version);
            if let Some(before) = &roll.instead_of {
                add(&roll.unit, before);
            }
        }
        for f in self.flight.iter().chain(self.ended.values()) {
            add(&f.op().unit, &f.op().version);
            add(&f.op().unit, &f.op().prior);
        }
        for (unit, r) in hosts.values().flat_map(|h| &h.units) {
            for version in [&r.installed, &r.prior, &r.work].into_iter().flatten() {
                add(unit, version);
            }
        }
        for (unit, o) in hosts.values().flat_map(|h| &h.observed) {
            add(unit, &o.version);
        }
        let units: Vec<_> = self.places.iter().flat_map(|p| p.landings.keys()).collect();
        let most = self.limits.landings;
        let latest = |unit: &str, end: u64| {
            let landings = self.landings_to(unit, end).into_iter().take(most);
            let of = |(version, _): (&String, u64)| (unit.to_owned(), version.clone());
            landings.map(of).collect::<Vec<_>>()
        };
        for unit in &units {
            live.extend(latest(unit, u64::MAX));
            // It is wanted once the last roll is withdrawn.
            let found = self.places.as_ref().and_then(|p| p.found.get(*unit));
            let own = |version: &String| found.is_none_or(|found| !found.contains(version));
            let mut landings = self.landings_to(unit, u64::MAX).into_iter();
            let last = landings.find(|(version, _)| own(version));
            live.extend(last.map(|(version, _)| ((*unit).clone(), version.clone())));
        }
        let mut packed = Vec::new();
        for (_, release) in live.iter().filter(|(unit, _)| unit == "release") {
            packed.extend(self.inputs(release));
            if let Some(end) = self.landing("release", release) {
                for unit in units.iter().filter(|unit| **unit != "release") {
                    packed.extend(latest(unit, end));
                }
            }
        }
        live.extend(packed);
        live
    }

    // The builds that a host has, or that an order or the release set names.
    fn used_builds<'a>(&'a self, hosts: &'a Map<String, Host>) -> impl Iterator<Item = &'a String> {
        let records = hosts.values().flat_map(|h| h.units.values());
        let hosts = records.flat_map(|r| std::iter::once(&r.build).chain(&r.prior_build));
        let flights = self.flight.iter().chain(self.ended.values());
        let flights = flights.flat_map(|f| [&f.op().build, &f.prior_build]);
        let asks = self.asks.values().flat_map(|roll| {
            let signed = roll.signed.iter().map(|s| &s.order.operation.build);
            roll.builds.values().chain(signed)
        });
        let entries = self.release.units.values();
        let release = entries.flat_map(|entry| entry.builds.values());
        hosts.chain(flights).chain(asks).chain(release)
    }

    // A landing or its results can still come for a version in neither list.
    pub(crate) fn landing_known(&self, unit: &str, version: &str) -> bool {
        let landed = self.landed.get(unit);
        landed.is_some_and(|versions| versions.contains_key(version))
            || self.landing(unit, version).is_some()
    }

    // The versions that landed and are in use, and the last landings of each
    // unit. A result without a landing is then one whose landing is to come.
    fn known_landings(&self, live: &Set<(String, String)>) -> Set<(String, String)> {
        let mut known = Set::new();
        for (unit, versions) in self.places.iter().flat_map(|p| &p.landings) {
            let mut last: Vec<_> = versions.iter().map(|(v, at)| (*at, v)).collect();
            last.sort_unstable_by(|a, b| b.cmp(a));
            for (n, (_, version)) in last.into_iter().enumerate() {
                let of = (unit.clone(), version.clone());
                if n < self.limits.attempts || live.contains(&of) {
                    known.insert(of);
                }
            }
        }
        for (unit, versions) in &self.landed {
            let of = versions.keys().map(|v| (unit.clone(), v.clone()));
            known.extend(of.filter(|of| live.contains(of)));
        }
        known
    }

    // `holds` includes stopped answers still set aside, even after a report returns.
    fn drop_drains(&mut self, hosts: &Map<String, Host>, holds: &Map<String, Set<u64>>) {
        let all = self.fences.get_or_insert_default();
        let fences = &mut all.drains;
        for (name, answers) in &mut self.drains {
            if !hosts.contains_key(name) && all.restarting.contains(name) {
                continue;
            }
            let extra = answers.len().saturating_sub(self.limits.values.restarts);
            let old: Vec<_> = answers.keys().take(extra).copied().collect();
            for id in old {
                if hosts.get(name).is_none_or(|h| {
                    !h.services.contains("bridge")
                        || h.restarts.get(&id).is_some_and(Restart::finished)
                }) {
                    answers.remove(&id);
                    let fence = fences.entry(name.clone()).or_default();
                    *fence = id.max(*fence);
                }
            }
        }
        // The answer to an older hold can have been set aside.
        all.awaited.clear();
        for (host, fence) in fences {
            let restarts = hosts.get(host).map(|h| &h.restarts);
            let open: Set<_> = holds
                .get(host)
                .into_iter()
                .flatten()
                .copied()
                .filter(|id| id <= fence)
                .filter(|id| {
                    let restart = restarts.and_then(|restarts| restarts.get(id));
                    !restart.is_some_and(Restart::finished)
                })
                .collect();
            if !open.is_empty() {
                all.awaited.insert(host.clone(), open);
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
    // Startup can prune before the cursor has passed an event set aside
    // by the kit. Count skipped starts only for their own host's retirement.
    // A skipped stopped answer still needs its boot evidence and a way
    // past the drain fence, even if the report returns before unskip.
    async fn skipped_events(
        &self,
        p: &Plan,
        hosts: &Map<String, Host>,
        holds: &mut Map<String, Set<u64>>,
    ) -> Result<Map<String, u64>> {
        let mut through: Map<_, _> = p
            .fences
            .iter()
            .flat_map(|f| &f.reported)
            .filter(|name| !hosts.contains_key(*name))
            .map(|name| (name.clone(), p.seq))
            .collect();
        let awaiting = p.fences.as_ref().is_some_and(|f| !f.awaited.is_empty());
        let dropping = p
            .drains
            .values()
            .any(|answers| answers.len() > p.limits.values.restarts);
        if through.is_empty() && !awaiting && !dropping {
            return Ok(through);
        }
        for key in self.hub.doc_keys("doc.deploy.aside.").await? {
            let Some(doc) = self.hub.doc_get(&key).await? else {
                continue;
            };
            if !doc.value["skip"].is_string()
                || doc.value["unskip"]["given"] == true
                || doc.value["place"]["stream"] != hgl_ai_kit::hub::EVENTS
            {
                continue;
            }
            let message = &doc.value["message"];
            let env = &message["env"];
            let body = &message["body"];
            let Some(host) = body["host"].as_str() else {
                continue;
            };
            if string(&env["kind"]).ends_with(".up")
                && let Some(end) = through.get_mut(host)
                && let Some(at) = doc.value["place"]["seq"].as_u64()
            {
                *end = (*end).max(at);
            }
            if env["kind"] == "evt.bridge.drain"
                && env["v"] == 2
                && body["outcome"] == "stopped"
                && env["sender"] == format!("bridge.{host}")
                && let Some(id) = body["hold"].as_u64()
                && !p.late_drain(host, id)
                && !p
                    .drains
                    .get(host)
                    .is_some_and(|answers| answers.contains_key(&id))
            {
                holds.entry(host.into()).or_default().insert(id);
            }
        }
        Ok(through)
    }

    /// Drop landings and results that no version in use needs. The caller
    /// has read every host: a version is in use while any host reports it.
    pub(crate) async fn prune(&self, p: &mut Plan, hosts: &Map<String, Host>) -> Result<()> {
        p.settle_pins(hosts, &stamp(self.hub));
        let mut live = p.live_versions(hosts);
        // What a host has or an order names, and the one that would roll. Another
        // package proves nothing, and each one is read at each tick.
        let mut packages = Set::new();
        for (unit, version) in live.iter().filter(|(unit, _)| unit == "release") {
            let builds = p.builds.values();
            let of = builds.filter(|a| a.unit == *unit && a.version == *version);
            let platforms: Set<_> = of.map(|a| &a.platform).collect();
            for platform in platforms {
                let last = p.latest_attempt(unit, version, platform, None);
                packages.extend(last.map(|(id, _)| id.clone()));
            }
        }
        packages.extend(p.used_builds(hosts).cloned());
        packages.retain(|id| p.builds.get(id).is_some_and(|a| a.unit == "release"));
        self.find_origins(p, &packages).await;
        live.extend(p.live_versions(hosts));
        let in_use = |a: &Artifact| live.contains(&(a.unit.clone(), a.version.clone()));
        let mut walk = Walk::default();
        for id in p.used_builds(hosts) {
            walk.build(p, id);
        }
        for entry in p.release.units.values() {
            for id in entry.runs.values() {
                walk.todo.push(("tester", id.clone()));
            }
        }
        let mut places = Map::<_, Vec<_>>::new();
        let mut unlanded = Map::<_, Vec<_>>::new();
        for (id, a) in p.builds.iter().chain(&p.unbuilt) {
            if !in_use(a) {
                // Their landing can have been set aside.
                if !p.landing_known(&a.unit, &a.version) {
                    unlanded.entry(&a.unit).or_default().push((id, a));
                }
                continue;
            }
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
        for attempts in unlanded.values_mut() {
            attempts.sort_by_key(|(_, a)| std::cmp::Reverse(a.seq));
            for (id, _) in attempts.iter().take(most) {
                walk.build(p, id);
            }
        }
        self.walk(p, &mut walk).await?;
        let mut holds = Map::new();
        if let Some(rules) = self.hub.doc_get(RULES).await? {
            let reported = p.fences.iter().flat_map(|f| &f.reported);
            for host in hosts
                .keys()
                .chain(reported.filter(|h| !hosts.contains_key(*h)))
            {
                holds.insert(host.clone(), restart::holds(&rules.value, host)?);
            }
        }

        let through = self.skipped_events(p, hosts, &mut holds).await?;
        // Nothing below can fail, so the plan is never left half pruned.
        let mut fences = p.fences.take().unwrap_or_default();
        // Keep early up events until the first report. A missing host can
        // still owe a signed order, its recovery, or a restart.
        let ordered: Set<_> = p
            .asks
            .values()
            .filter_map(|r| r.signed.as_ref().map(|s| &s.order.operation.host))
            .chain(p.flight.iter().map(|f| &f.op().host))
            .chain(p.ended.keys())
            .collect();
        for (name, host) in hosts {
            let pending = host.restarts.values().any(|r| !r.finished())
                || host.services.contains("bridge")
                    && p.drains.get(name).is_some_and(|answers| {
                        answers.iter().any(|(id, answer)| {
                            answer["outcome"] == "stopped"
                                && !host.restarts.get(id).is_some_and(Restart::finished)
                        })
                    });
            if pending {
                fences.restarting.insert(name.clone());
            } else {
                fences.restarting.remove(name);
            }
        }
        fences.reported.retain(|host| {
            if hosts.contains_key(host)
                || fences.restarting.contains(host)
                || ordered.contains(host)
                || holds.get(host).is_some_and(|ids| !ids.is_empty())
            {
                return true;
            }
            // An older up can still be set aside even if none arrived.
            p.up.remove(host);
            raise_at(&mut fences.retired_up, host, through[host]);
            false
        });
        fences.reported.extend(hosts.keys().cloned());
        fences
            .displaced
            .retain(|build, _| walk.keep.contains(build));
        for (build, runs) in &mut fences.displaced {
            // A late one was displaced last and still is the oldest.
            let runs_at = p.places.as_ref().map(|p| &p.runs);
            runs.sort_by_key(|run| runs_at.and_then(|at| at.get(run)).copied());
            for run in runs.drain(..runs.len().saturating_sub(most)) {
                raise(&mut fences.runs, build, &run);
                if let Some(at) = runs_at.and_then(|at| at.get(&run)) {
                    raise_at(&mut fences.runs_at, build, *at);
                }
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
        let known = p.known_landings(&live);
        for (id, a) in p.builds.iter().chain(&p.unbuilt) {
            if keep.contains(id) {
                continue;
            }
            // A marked build is no attempt that another one ranks against.
            let at = a.without.is_empty().then_some(a.seq);
            fences.drop_build(&place_of(a), id, at);
            // Its retry can be dispatched and still unanswered.
            if let Some(next) = p.retried.get(id).filter(|next| !keep.contains(*next)) {
                let at = p
                    .build_dispatches
                    .get(next)
                    .copied()
                    .filter(|_| at.is_some());
                fences.drop_build(&place_of(a), next, at);
            }
        }
        fences.retire(&live, &known);
        fences.runs.retain(|build, _| keep.contains(build));
        fences.runs_at.retain(|build, _| keep.contains(build));
        let landings = p.places.iter().flat_map(|p| &p.landings);
        let releases = p.places.iter().filter_map(|p| p.landings.get("release"));
        let releases: Set<_> = releases.flat_map(|all| all.values().copied()).collect();
        for (unit, versions) in landings {
            let (mut kept, mut dropped) = (releases.clone(), Vec::new());
            let times = p.places.as_ref().map(|p| &p.times);
            for (version, at) in versions {
                if known.contains(&(unit.clone(), version.clone())) {
                    kept.insert(*at);
                } else {
                    dropped.push(*at);
                    if let Some(time) = times.and_then(|times| times.get(at)) {
                        let last = (*time, p.head(unit, version).to_owned());
                        let until = fences.landed_until.entry(unit.clone()).or_default();
                        *until = last.max(std::mem::take(until));
                    }
                }
            }
            fences.drop_landings(unit, dropped, &kept, p.limits.dropped);
        }
        p.fences = Some(fences);
        p.builds.retain(|id, _| keep.contains(id));
        p.unbuilt.retain(|id, _| keep.contains(id));
        p.origins.retain(|id, _| keep.contains(id));
        p.runs
            .retain(|build, run| keep.contains(build) && keep.contains(run));
        p.verdicts.retain(|id, _| keep.contains(id));
        p.superseded_runs.retain(|id| keep.contains(id));
        p.retries.retain(|id, _| keep.contains(id));
        p.refused_retries.retain(|id, _| keep.contains(id));
        p.build_dispatches.retain(|id, _| keep.contains(id));
        p.side_attempts.retain(|id, _| keep.contains(id));
        p.waiting.retain(|id, _| keep.contains(id));
        p.retried = links;
        for (unit, versions) in &mut p.landed {
            versions.retain(|version, _| live.contains(&(unit.clone(), version.clone())));
        }
        let kept: Vec<_> = p.builds.values().chain(p.unbuilt.values()).collect();
        for (unit, versions) in &mut p.heads {
            versions.retain(|version, _| {
                let of = (unit.clone(), version.clone());
                live.contains(&of)
                    || known.contains(&of)
                    || kept
                        .iter()
                        .any(|a| a.unit == *unit && a.version == *version)
            });
        }
        p.heads.retain(|_, versions| !versions.is_empty());
        let used = live.iter().map(|(unit, version)| p.head(unit, version));
        let used = used.map(String::from).collect();
        p.line.prune(&used);
        let places = p.places.get_or_insert_default();
        for (unit, versions) in &mut places.landings {
            versions.retain(|version, _| known.contains(&(unit.clone(), version.clone())));
        }
        let kept: Set<_> = places.landings.values().flat_map(|v| v.values()).collect();
        places.times.retain(|at, _| kept.contains(at));
        for (unit, versions) in &mut places.found {
            versions.retain(|version| known.contains(&(unit.clone(), version.clone())));
        }
        places.found.retain(|_, versions| !versions.is_empty());
        places.missed.retain(|id| keep.contains(id));
        for places in [&mut places.builds, &mut places.verdicts, &mut places.runs] {
            places.retain(|id, _| keep.contains(id));
        }
        p.release_inputs
            .retain(|version, _| live.contains(&("release".into(), version.clone())));
        p.drop_drains(hosts, &holds);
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
        p.trim_closed();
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

    /// Or its manifest could go, which each roll of another unit reads.
    #[test]
    fn a_version_that_is_only_observed_is_in_use() {
        let observed = Observed {
            version: "3".repeat(40),
            place: "program hgl-ai-roles".into(),
        };
        let host = Host {
            observed: Map::from([("roles".into(), observed)]),
            ..Default::default()
        };
        let live = plan().live_versions(&Map::from([("demo".into(), host)]));
        assert_eq!(live, Set::from([("roles".into(), "3".repeat(40))]));
    }

    #[test]
    fn a_request_older_than_the_history_is_refused() {
        let mut p = plan();
        let time = |n: usize| format!("20261218T{n:06}Z");
        for n in 1..=limits().requests + 5 {
            assert!(
                p.take_request(&format!("r{n}"), time(n), time(n), roll())
                    .unwrap(),
                "{n}"
            );
            assert!(
                !p.take_request(&format!("r{n}"), time(n), time(n), roll())
                    .unwrap()
            );
            p.asks.clear();
        }
        assert_eq!(p.fences.as_ref().unwrap().requests.len(), limits().requests);
        for n in 1..=5 {
            assert!(
                p.take_request(&format!("r{n}"), time(n), time(n), roll())
                    .is_err()
            );
        }
        assert!(
            !p.take_request("r6", time(6), time(6), roll()).unwrap() && p.asks.is_empty(),
            "a request in the history is taken once"
        );
    }

    #[test]
    fn the_wait_starts_by_our_own_clock() {
        let mut p = plan();
        let (sent, now) = ("20270101T000000Z", "20261218T000000Z");
        p.take_request("r", sent.into(), now.into(), roll())
            .unwrap();
        assert_eq!(p.asks["r"].since, now);
        assert_eq!(p.fences.as_ref().unwrap().requests["r"], sent);
    }

    #[test]
    fn a_request_restores_what_no_other_request_put_there() {
        let version = |n: u32| format!("{n:040}");
        // The last one takes the place of the first, or wants the same.
        for (last, order) in [
            (3, ["a", "b"]),
            (3, ["b", "a"]),
            (2, ["a", "b"]),
            (2, ["b", "a"]),
        ] {
            let mut p = plan();
            p.main_versions.insert("builder".into(), version(1));
            p.places.get_or_insert_default();
            p.set_roll("builder", Some((version(1), 5)), None);
            for (id, n) in [("b", 2), ("a", last)] {
                p.seq += 10;
                let version = version(n);
                p.asks.insert(id.into(), Roll { version, ..roll() });
                p.set_target(id);
                assert_eq!(p.asks[id].instead_of, Some(format!("{:040}", 1)));
            }
            // It is set once, whatever tick comes next.
            p.seq += 10;
            p.set_target("a");
            assert_eq!(p.roll_of("builder"), Some(&(version(last), 20)));
            p.close(order[0], "late", "now");
            if last == 2 {
                assert_eq!(p.wanted["builder"], version(2), "the other one waits");
            }
            p.close(order[1], "late", "now");
            assert_eq!(p.wanted["builder"], version(1), "{last} {order:?}");
            assert_eq!(p.roll_of("builder"), Some(&(version(1), 5)));
        }
    }

    fn landing(at: u64, head: &str, second: u32) -> Message {
        let env = json!({"id":format!("e{at}"),"kind":"evt.lander.landed","v":1,
            "time":format!("20261218T0000{second:02}Z"),"sender":"lander","about":{"repo":"r"}});
        Message {
            env: serde_json::from_value(env).unwrap(),
            body: json!({"merge":{"resulting_main":head},
                "units":[{"unit":"builder","platforms":["linux-x86_64"]}]}),
            place: hgl_ai_kit::Place::new("EVT", at),
        }
    }

    #[test]
    fn a_landing_published_again_is_not_the_newest_for_health() {
        let mut p = plan();
        p.ingest(&landing(1, "a", 1), "r");
        p.ingest(&landing(2, "b", 2), "r");
        p.ingest(&landing(3, "a", 1), "r");
        assert_eq!((p.main.as_str(), p.wanted["builder"].as_str()), ("b", "b"));
        // Given again at its place, the newest one stays the newest.
        p.ingest(&landing(2, "b", 2), "r");
        assert_eq!(p.main, "b");
    }

    #[test]
    fn a_place_that_becomes_known_late_is_not_in_doubt() {
        let mut fences = Fences::default();
        fences.drop_landings("builder", vec![5, 40, 50], &Set::new(), 16);
        let p = Plan {
            fences: Some(fences),
            ..Default::default()
        };
        // X at 20 is the last one before the release at 30.
        assert!(!p.landing_gap("builder", 20, 30));
        assert!(p.landing_gap("builder", 20, 40));
        // The older ones join, and the newest stay apart.
        let mut fences = p.fences.unwrap();
        fences.drop_landings("builder", vec![60], &Set::new(), 2);
        assert_eq!(fences.landings["builder"], [(5, 40), (50, 50), (60, 60)]);
        fences.drop_landings("builder", vec![30], &Set::new(), 2);
        assert_eq!(fences.landings["builder"], [(5, 40), (50, 50), (60, 60)]);
    }

    #[test]
    fn a_request_whose_landing_proves_older_is_no_longer_listed_as_ended() {
        let mut p = plan();
        let now = "2026-12-18T00:00:00Z".parse().unwrap();
        let (old, new) = ("2".repeat(40), "3".repeat(40));
        p.ingest(&landing(1, &old, 1), "r");
        p.seq = 10;
        let mut ask = roll();
        ask.since = utc_stamp(now);
        p.asks.insert("ask".into(), ask);
        p.set_target("ask");
        // A copy comes before the skipped first event.
        p.ingest(&landing(12, &new, 0), "r");
        p.close_requests(&Map::new(), now);
        assert_eq!((p.closed.len(), &p.wanted["builder"]), (1, &new));
        p.close_requests(&Map::new(), now);
        assert_eq!(p.closed.len(), 1);
        p.ingest(&landing(3, &new, 0), "r");
        p.close_requests(&Map::new(), now);
        assert_eq!((p.closed.len(), &p.wanted["builder"]), (0, &old));
    }

    #[test]
    fn the_landing_that_a_request_would_fall_back_to_stays_in_use() {
        let mut p = plan();
        for (at, head) in [(1, "a"), (40, "l")] {
            p.ingest(&landing(at, head, at as u32), "r");
        }
        let places = p.places.as_mut().unwrap();
        // Two later ones are known from the records of packages alone.
        for (at, version) in [(50, "x"), (60, "y")] {
            let landings = places.landings.get_mut("builder").unwrap();
            landings.insert(version.into(), at);
            let found = places.found.entry("builder".into()).or_default();
            found.insert(version.into());
        }
        p.set_roll("builder", Some(("a".into(), 70)), None);
        let live = p.live_versions(&Map::new());
        assert!(live.contains(&("builder".into(), "l".into())), "{live:?}");
        p.set_roll("builder", None, None);
        assert_eq!(p.wanted["builder"], "l");
    }

    #[test]
    fn a_request_that_names_its_builds_waits_for_those_alone() {
        let op = |host: &str, build: &str| Operation {
            host: host.into(),
            unit: "builder".into(),
            prior: "1".repeat(40),
            version: "2".repeat(40),
            build: build.into(),
        };
        let signed = |host: &str| Roll {
            signed: Some(SignedOrder {
                order: proto::Order {
                    id: host.into(),
                    operation: op(host, "b1"),
                },
                signer: String::new(),
                signature: String::new(),
            }),
            ..roll()
        };
        let forced = |build: &str| Roll {
            force: Some("tests".into()),
            builds: Map::from([("linux-x86_64".into(), build.into())]),
            ..roll()
        };
        let mut p = plan();
        for (id, ask) in [
            ("absent", signed("x")),
            ("other-build", forced("b2")),
            ("same-build", forced("b1")),
            ("ordinary", roll()),
        ] {
            let since = "before".into();
            p.asks.insert(id.into(), Roll { since, ..ask });
        }
        // One host still has to take it.
        let mut host = Host::default();
        host.units.insert("builder".into(), Record::default());
        let hosts = Map::from([("z".into(), host)]);
        p.rolled(&op("y", "b1"), None, &hosts, "now");
        let again: Vec<_> = p.asks.iter().filter(|(_, r)| r.since == "now").collect();
        let again: Vec<_> = again.into_iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!((again, p.asks.len()), (vec!["ordinary", "same-build"], 4));
    }

    #[test]
    fn the_list_of_ended_requests_leaves_room_in_the_set() {
        let mut p = plan();
        p.requests.closed = usize::MAX;
        let reason = "x".repeat(4096);
        for n in 0..400 {
            p.asks.insert(n.to_string(), roll());
            p.close(&n.to_string(), &reason, "now");
        }
        assert!(size(&p).unwrap() <= Limits::bytes(limits().pressure));
        assert!(p.closed.len() > 100 && p.closed.last().unwrap().id == "399");
        p.requests.closed = 3;
        p.trim_closed();
        assert_eq!(p.closed.len(), 3);
    }

    #[test]
    fn a_landing_after_dropped_results_counts_only_newer_builds() {
        let id = |n: u32| format!("{RUN}{n:02}-abcdef");
        let mut p = plan();
        let fences = p.fences.as_mut().unwrap();
        fences.unlanded.insert("builder".into(), id(5));
        p.fence_unlanded("builder", "v");
        let event = json!({"unit":"builder","version":"v","platform":"linux","arch":"x86_64"});
        assert!(p.late_build(&id(5), &event) && !p.late_build(&id(6), &event));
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
            assert!(
                p.take_request(&format!("s{n}"), time(), time(), signed())
                    .unwrap()
            );
            p.asks.clear();
        }
        assert!(p.take_request("more", time(), time(), signed()).is_err());
        assert!(!p.take_request("old0", time(), time(), roll()).unwrap());
        assert!(!p.take_request("s0", time(), time(), signed()).unwrap());
    }

    #[test]
    fn an_override_still_has_room_when_ordinary_rolls_fill_the_queue() {
        let mut p = plan();
        let time = || "20261218T000001Z".to_owned();
        for n in 0..limits().asks {
            p.take_request(&format!("r{n}"), time(), time(), roll())
                .unwrap();
        }
        assert!(p.take_request("more", time(), time(), roll()).is_err());
        let force = Roll {
            force: Some("o".into()),
            ..roll()
        };
        assert!(p.take_request("o", time(), time(), force).unwrap());
        // The order for a retried build makes room. It could never roll.
        let pinned = "20261218-161000-2b3c4d";
        p.asks.get_mut("r0").unwrap().builds = Map::from([("linux-x86_64".into(), pinned.into())]);
        p.asks.remove("o");
        p.retried
            .insert(pinned.into(), "20261218-161001-2b3c4d".into());
        assert!(p.take_request("more", time(), time(), roll()).unwrap());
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
        host.restarts
            .insert(3, Restart::Waiting(boot.clone().into()));
        // The set goes first. The agent would act on an answer again.
        host.drop_restarts(&Set::new(), p.drains.get("demo"));
        assert_eq!(host.restarts.len(), 40);
        let hosts = Map::from([("demo".to_owned(), host)]);
        p.drop_drains(&hosts, &Map::new());
        assert_eq!(p.drains["demo"].len(), limits().restarts + 1);
        assert!(p.drains["demo"].contains_key(&3));
        // A copy of a dropped answer would start the restart again.
        assert!(p.late_drain("demo", 0) && p.late_drain("demo", 23));
        assert!(!p.late_drain("demo", 3) && !p.late_drain("demo", 40));
        let mut host = hosts.into_values().next().unwrap();
        host.drop_restarts(&Set::from([5]), p.drains.get("demo"));
        let left: Vec<_> = host.restarts.keys().copied().collect();
        assert_eq!(left[..3], [3, 5, 24]);
        assert_eq!(left.len(), limits().restarts + 2);
    }

    #[test]
    fn an_answer_that_is_still_awaited_is_no_copy() {
        let mut host = Host::default();
        let mut p = plan();
        let answers = p.drains.entry("demo".into()).or_default();
        for id in 2..30 {
            answers.insert(id, json!({"outcome":"stopped"}));
            host.restarts.insert(id, Restart::Done);
        }
        let hosts = Map::from([("demo".to_owned(), host)]);
        // The rules still ask for 1. The host has finished 2 already.
        let holds = Map::from([("demo".to_owned(), Set::from([1, 2]))]);
        p.drop_drains(&hosts, &holds);
        let p: Plan = serde_json::from_value(json!(p)).unwrap();
        assert!(!p.late_drain("demo", 1));
        assert!(p.late_drain("demo", 2) && p.late_drain("demo", 0));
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

    fn proof<'a>(hub: &'a dyn Hub, schemas: &'a Schemas) -> Proof<'a> {
        Proof {
            hub,
            schemas,
            repo: "hgl-ai",
            files: files::Files {
                archive: None,
                taken: None,
                keep: false,
            },
        }
    }

    fn up(host: &str, at: u64) -> Message {
        let mut event = landing(at, "a", 1);
        event.env.kind = "evt.bridge.up".into();
        event.env.sender = format!("bridge.{host}");
        event.body = json!({"host":host,"boot":"20261218T010000Z"});
        event
    }

    async fn set_aside(hub: &dyn Hub, event: &Message) {
        hub.doc_create(
            &format!("doc.deploy.aside.{}", event.env.id),
            json!({"message":event.to_json(), "place":event.place, "skip":"skip-event"}),
        )
        .await
        .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn startup_retires_a_skipped_start_beyond_the_saved_cursor() {
        let (memory, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        let hub = memory.connect("deploy");
        let schemas = Schemas::built().unwrap();
        let proof = proof(&hub, &schemas);
        let mut p = plan();
        p.ingest(&up("other", 3), proof.repo);
        let hosts = Map::from([("gone".into(), Host::default())]);
        proof.prune(&mut p, &hosts).await.unwrap();
        p.save(&hub, Revision(0)).await.unwrap();
        let skipped = up("gone", 4);
        set_aside(&hub, &skipped).await;
        // Startup runs reduce before consuming another event. Only the
        // aside knows the skipped place, and the report is already gone.
        let (mut p, rev) = Plan::load(&hub).await.unwrap();
        proof.reduce(&mut p).await.unwrap();
        assert_eq!(p.seq, 3);
        p.save(&hub, rev).await.unwrap();
        let (mut p, _) = Plan::load(&hub).await.unwrap();
        p.ingest(&skipped, proof.repo);
        proof.reduce(&mut p).await.unwrap();
        assert!(!p.up.contains_key("gone"));
        p.ingest(&up("gone", 5), proof.repo);
        assert_eq!(p.up["gone"]["bridge"]["seq"], 5);
    }

    #[tokio::test(start_paused = true)]
    async fn retirement_rejects_replay_but_allows_a_first_report_and_a_new_boot() {
        let (memory, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        let hub = memory.connect("deploy");
        let schemas = Schemas::built().unwrap();
        let proof = proof(&hub, &schemas);
        let mut p = plan();
        let old = up("gone", 3);
        p.ingest(&old, proof.repo);
        // Only "gone" has delivered its up. The other host's older up was skipped.
        let hosts = Map::from([
            ("gone".into(), Host::default()),
            ("delayed".into(), Host::default()),
        ]);
        proof.prune(&mut p, &hosts).await.unwrap();
        proof.prune(&mut p, &Map::new()).await.unwrap();
        let mut p: Plan = serde_json::from_value(json!(p)).unwrap();
        p.ingest(&old, proof.repo);
        p.ingest(&up("delayed", 1), proof.repo);
        p.ingest(&up("first", 2), proof.repo);
        proof.prune(&mut p, &Map::new()).await.unwrap();
        assert!(!p.up.contains_key("gone"));
        assert!(!p.up.contains_key("delayed"));
        assert_eq!(p.up["first"]["bridge"]["seq"], 2);
        p.ingest(&up("gone", 4), proof.repo);
        p.ingest(&up("delayed", 5), proof.repo);
        let hosts = Map::from([
            ("first".into(), Host::default()),
            ("gone".into(), Host::default()),
            ("delayed".into(), Host::default()),
        ]);
        proof.prune(&mut p, &hosts).await.unwrap();
        assert_eq!(p.up["first"]["bridge"]["seq"], 2);
        assert_eq!(p.up["gone"]["bridge"]["seq"], 4);
        assert_eq!(p.up["delayed"]["bridge"]["seq"], 5);
    }

    #[tokio::test(start_paused = true)]
    async fn an_answered_clear_needs_up_until_the_returning_agent_finishes() {
        answered_clear(false, false).await;
        answered_clear(true, false).await;
        answered_clear(true, true).await;
    }

    async fn answered_clear(skipped: bool, returns_before_unskip: bool) {
        let (memory, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        let hub = memory.connect("deploy");
        let schemas = Schemas::built().unwrap();
        let proof = proof(&hub, &schemas);
        let rules = memory.connect("rules");
        let rev = rules
            .doc_create(
                RULES,
                json!({"dispatch_hold":{"holds":[
                    {"host":"demo","restart":true,"id":7}
                ]}}),
            )
            .await
            .unwrap();
        let mut p = plan();
        let mut host = Host::default();
        host.services.insert("bridge".into());
        if returns_before_unskip {
            // Enough finished drains to drop a newer answer while 7 is awaited.
            let answers = p.drains.entry("demo".into()).or_default();
            for id in 9..=9 + limits().restarts as u64 {
                answers.insert(id, json!({"outcome":"stopped"}));
                host.restarts.insert(id, Restart::Done);
            }
        }
        let mut hosts = Map::from([("demo".into(), host)]);
        proof.prune(&mut p, &hosts).await.unwrap();
        if returns_before_unskip {
            assert!(p.late_drain("demo", 9));
            assert!(!p.late_drain("demo", 7));
        }
        // The report can disappear before either the answer or the new boot.
        proof.prune(&mut p, &Map::new()).await.unwrap();
        let mut answer = landing(2, "a", 1);
        answer.env.kind = "evt.bridge.drain".into();
        answer.env.v = 2;
        answer.env.sender = "bridge.demo".into();
        answer.body = json!({"host":"demo","hold":7,"outcome":"stopped","boot":"20261218T000000Z"});
        if skipped {
            set_aside(&hub, &answer).await;
        } else {
            p.ingest(&answer, proof.repo);
        }
        rules.doc_update(RULES, json!({}), rev).await.unwrap();
        p.ingest(&up("demo", 3), proof.repo);
        let mut p: Plan = serde_json::from_value(json!(p)).unwrap();
        proof.prune(&mut p, &Map::new()).await.unwrap();
        assert!(p.fences.as_ref().unwrap().reported.contains("demo"));
        hosts.get_mut("demo").unwrap().boot = "20261218T010000Z".into();
        if skipped {
            // Only unskip delivers the answer, after the new boot's up and a prune.
            assert!(!p.late_drain("demo", 7));
            if returns_before_unskip {
                proof.prune(&mut p, &hosts).await.unwrap();
                p = serde_json::from_value(json!(p)).unwrap();
                assert!(!p.late_drain("demo", 7));
            }
            assert!(!p.drains.get("demo").is_some_and(|a| a.contains_key(&7)));
            p.ingest(&answer, proof.repo);
            assert_eq!(p.drains["demo"][&7], answer.body);
            if returns_before_unskip {
                proof.prune(&mut p, &hosts).await.unwrap();
                assert!(!p.fences.as_ref().unwrap().awaited.contains_key("demo"));
            } else {
                proof.prune(&mut p, &Map::new()).await.unwrap();
            }
        }
        let host = hosts.get_mut("demo").unwrap();
        let options: Options = serde_json::from_value(json!({
            "repo":proof.repo, "host":"demo", "hub":"unused", "credential":"unused"
        }))
        .unwrap();
        assert!(
            restart::step(&hub, host, &p, &options)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(host.restarts[&7], Restart::Done);
        // The report itself can also name unfinished work after a clear,
        // even when no bridge answer names that restart.
        host.restarts
            .insert(8, Restart::Waiting("20261218T000000Z".to_owned().into()));
        proof.prune(&mut p, &hosts).await.unwrap();
        proof.prune(&mut p, &Map::new()).await.unwrap();
        assert!(p.up.contains_key("demo"));
        let host = hosts.get_mut("demo").unwrap();
        assert!(
            restart::step(&hub, host, &p, &options)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(host.restarts[&8], Restart::Done);
        proof.prune(&mut p, &hosts).await.unwrap();
        p.ingest(&answer, proof.repo);
        proof.prune(&mut p, &Map::new()).await.unwrap();
        assert!(!p.up.contains_key("demo"));
    }

    #[tokio::test(start_paused = true)]
    async fn only_retired_hosts_without_restart_holds_lose_up_evidence() {
        let (memory, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        let hub = memory.connect("deploy");
        let rules = memory.connect("rules");
        let rev = rules
            .doc_create(
                RULES,
                json!({"dispatch_hold":{"holds":[
                    {"host":"held","restart":true,"id":7}
                ]}}),
            )
            .await
            .unwrap();
        let schemas = Schemas::built().unwrap();
        let proof = proof(&hub, &schemas);
        let mut p = plan();
        for name in ["early", "gone", "held", "ordered"] {
            p.up.insert(
                name.into(),
                Map::from([("builder".into(), json!({"seq":1}))]),
            );
        }
        let hosts = Map::from([
            ("gone".into(), Host::default()),
            ("held".into(), Host::default()),
            ("ordered".into(), Host::default()),
        ]);
        proof.prune(&mut p, &hosts).await.unwrap();
        assert_eq!(p.up.len(), 4);
        let mut p: Plan = serde_json::from_value(serde_json::to_value(p).unwrap()).unwrap();
        let mut request = roll();
        request.signed = Some(
            serde_json::from_value(json!({"order":{
                "id":"pending","host":"ordered","unit":"builder","version":request.version,
                "prior":"1".repeat(40),"build":"20261218-160000-000000"
            }}))
            .unwrap(),
        );
        p.asks.insert("pending".into(), request);
        proof.prune(&mut p, &Map::new()).await.unwrap();
        assert!(!p.up.contains_key("gone"));
        assert!(p.up.contains_key("held"));
        assert!(p.up.contains_key("ordered"));
        p.asks.clear();
        rules.doc_update(RULES, json!({}), rev).await.unwrap();
        proof.prune(&mut p, &Map::new()).await.unwrap();
        assert!(!p.up.contains_key("held"));
        assert!(!p.up.contains_key("ordered"));
        assert!(p.up.contains_key("early"));
        assert!(p.fences.unwrap().reported.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_long_retry_chain_keeps_only_its_end() {
        let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        let hub = hub.connect("deploy");
        let schemas = Schemas::built().unwrap();
        let proof = proof(&hub, &schemas);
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
                    names: None,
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
