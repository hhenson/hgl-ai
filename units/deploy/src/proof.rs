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
    // Unit to version to the landing that built it, where they differ. All
    // else here goes by the version once a build has named it. See `relate`.
    #[serde(skip_serializing_if = "Map::is_empty")]
    pub heads: Map<String, Map<String, String>>,
    pub wanted: Map<String, String>,
    // Unlike a roll request, only a landing changes the tree a package saw.
    pub main_versions: Map<String, String>,
    // What a release packs, of the units whose landing has no place, as an
    // older service left them. `inputs` has all of it.
    pub release_inputs: Map<String, Map<String, String>>,
    // The landing that asked for each artifact whose own record must prove
    // it. A look at the hub's events is dear, so it is kept. See `find_origins`.
    #[serde(skip_serializing_if = "Map::is_empty")]
    pub origins: Map<String, Origin>,
    pub builds: Map<String, Artifact>,
    // Builds known only by their release tests, as their own event was set
    // aside. They keep the order of those tests over a prune.
    #[serde(skip_serializing_if = "Map::is_empty")]
    pub unbuilt: Map<String, Artifact>,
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
    // Build or run to how often its retry was refused. The hub keeps each
    // answer under its request ID, so the count makes the next ID.
    #[serde(skip_serializing_if = "Map::is_empty")]
    pub refused_retries: Map<String, u32>,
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
    // Whether the service orders nothing by itself, and what it then would order, by unit.
    pub hold: Hold,
    // Absent until a round of this process has looked, and while nothing is held.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub would: Option<Map<String, Would>>,
    // The newest event at the service's start, while it still reads up to there.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unread: Option<u64>,
    // Signed orders from elsewhere. Our own carry a sequence instead.
    pub seen: Set<String>,
    // Absent only in a set that an older service wrote. See `load`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fences: Option<prune::Fences>,
    pub limits: limits::InForce,
    // Sequence of the newest order this service signed.
    pub orders: u64,
    pub flight: Option<Flight>,
    // The flight of a restored set, where the hosts have had later orders.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_flight: Option<String>,
    // Requests to end a flight, by ID.
    #[serde(skip_serializing_if = "Map::is_empty")]
    pub ends: Map<String, end::End>,
    // Host to the flight that was ended while it was gone, or that a restored set had
    // lost. Its agent has yet to give that order up.
    #[serde(skip_serializing_if = "Map::is_empty")]
    pub ended: Map<String, Flight>,
    pub blocked: Option<String>,
    // Units whose last order ended before the install. See `Cancelled`.
    #[serde(skip_serializing_if = "Map::is_empty")]
    pub cancelled: Map<String, Cancelled>,
    // Last admission failure for each unit, including while another rolls.
    #[serde(skip_serializing_if = "Map::is_empty")]
    pub stalled: Map<String, String>,
    // Unit to the version of the signed order that its `stalled` is about. Another order can
    // have its turn meanwhile. Without one it is about the wanted version.
    #[serde(skip_serializing_if = "Map::is_empty")]
    pub stalled_orders: Map<String, String>,
    // Unit to the command that gets it past what `blocked` or `stalled` says.
    #[serde(skip_serializing_if = "Map::is_empty")]
    pub ways: Map<String, String>,
    // Unit to the order whose rollback needs the pin command in ways.
    // Another host may already be rolling the same unit.
    #[serde(skip_serializing_if = "Map::is_empty")]
    pub pin_orders: Map<String, String>,
    // Of this round: the units that wait for a host, and the override that it tries.
    #[serde(skip)]
    pub no_way: Set<String>,
    #[serde(skip)]
    pub turn: Option<String>,
    // Of this round, see `stays`: the hosts with their units, installed versions and builds,
    // and unit, version and build to what its age is beside a wanted version.
    #[serde(skip)]
    pub running: Vec<(String, String, Option<String>, String)>,
    #[serde(skip)]
    pub ages: Map<(String, String, String), (String, Age)>,
    // Of this round, too: unit to the platforms of the hosts that run it.
    #[serde(skip)]
    pub targets: Map<String, Set<String>>,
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
    // Which landing came first on main. `places` cannot tell: see `Proof::find_installed`.
    #[serde(skip_serializing_if = "line::Line::is_empty")]
    pub line: line::Line,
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
    // Place to the time of the landing event there, in seconds.
    #[serde(skip_serializing_if = "Map::is_empty")]
    pub(crate) times: Map<u64, i64>,
    // Unit to the versions whose landing only a package's record gave so far.
    #[serde(skip_serializing_if = "Map::is_empty")]
    pub(crate) found: Map<String, Set<String>>,
    // Unit to its last roll by request, whatever landed since.
    #[serde(skip_serializing_if = "Map::is_empty")]
    pub(crate) rolls: Map<String, (String, u64)>,
    // Unit to the version that its last roll was to replace, where the request named one.
    // It bounds what the roll takes back, also once the request has ended.
    #[serde(skip_serializing_if = "Map::is_empty")]
    pub(crate) priors: Map<String, String>,
    // Unit to the place of its last roll that every host had. That roll and an earlier one
    // take no host back any more. Absent only in a set that an older service wrote.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) rolled: Option<Map<String, u64>>,
    // Of `Plan::wanted` and `Plan::main_versions`. See `settle`.
    wanted: Map<String, u64>,
    main_versions: Map<String, u64>,
    // Build or run to the event that gave its evidence.
    pub(crate) builds: Map<String, u64>,
    pub(crate) verdicts: Map<String, u64>,
    // Run to its first event or its dispatch. The latest one counts.
    pub(crate) runs: Map<String, u64>,
    // Runs that did not run. One that counts again needs its retry again.
    #[serde(skip_serializing_if = "Set::is_empty")]
    pub(crate) missed: Set<String>,
}
/// An installed version beside the wanted one.
#[derive(Clone, Debug)]
pub enum Age {
    Older,
    Newer,
    /// Nobody can tell yet, and no build of the wanted one is known.
    Unbuilt,
    /// Nobody can tell, and why.
    Unknown(String),
}
/// The landing event that an artifact's record names.
#[derive(Serialize, Deserialize, Debug)]
pub struct Origin {
    event: String,
    // Absent once the hub has dropped the event.
    #[serde(skip_serializing_if = "Option::is_none")]
    place: Option<u64>,
    // The event does not land this artifact.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    other: bool,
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
    // The version that it names, while `version` is still its landing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub names: Option<String>,
}
impl Artifact {
    fn same_place(&self, other: &Self) -> bool {
        self.unit == other.unit && self.version == other.version && self.platform == other.platform
    }
    // By its landing. `Plan::summary` knows the version of that.
    fn from_summary(b: &Value, seq: u64) -> Self {
        let named = b["version"].as_str();
        let head = b["head"].as_str().or(named).unwrap_or_default();
        Self {
            unit: string(&b["unit"]).into(),
            version: head.into(),
            names: named.filter(|v| *v != head).map(str::to_owned),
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
    // The newest event when it was taken. A roll by an override or a signed
    // order counts from there: a landing after it is still wanted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taken_at: Option<u64>,
    // The place of an ordinary request's roll, once it has set the target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub set_at: Option<u64>,
    // The version that was wanted before it, and the place of the roll that
    // wanted it. Without one it was the latest landing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instead_of: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instead_at: Option<u64>,
    // What that roll was to replace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instead_prior: Option<String>,
    // An order for this version has moved a host.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub adopted: bool,
    // The place of a signed order's build that was unknown, and that no
    // fence refused, when the order was taken.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub awaits: Option<String>,
    // Orders in a row for it that were interrupted on their host.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub interrupted: usize,
    // The newest event when an override last had its turn and could not go.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub put_back: u64,
}
pub(crate) fn is_zero<T: Default + PartialEq>(n: &T) -> bool {
    *n == T::default()
}
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Closed {
    pub id: String,
    pub unit: String,
    pub version: String,
    pub reason: String,
    pub at: String,
    // The place of its roll, where a later landing replaced it. That one can
    // turn out to be an earlier one, and the request is then carried out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roll: Option<u64>,
}
/// Nothing was installed and the build has not failed, so the unit can get
/// another order. It waits until each other unit has had its turn: one that
/// is cancelled each time would hold up all of them.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Cancelled {
    pub build: String,
    // The order's sequence. The unit cancelled longest ago goes first.
    pub order: u64,
    pub reason: String,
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
                p.finish_legacy();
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

    // Nobody noted whether these rolls were finished. One that is still asked for goes on.
    fn finish_legacy(&mut self) {
        let places = self.places.get_or_insert_default();
        let rolls = places.rolls.iter();
        let all = || rolls.map(|(unit, (_, at))| (unit.clone(), *at)).collect();
        places.rolled.get_or_insert_with(all);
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
            times: Map::new(),
            found: Map::new(),
            rolls: self
                .wanted
                .iter()
                .filter(|(unit, version)| self.main_versions.get(*unit) != Some(*version))
                .map(|(unit, version)| (unit.clone(), (version.clone(), at)))
                .collect(),
            priors: Map::new(),
            rolled: None,
            wanted: all(&mut self.wanted.keys()),
            main_versions: all(&mut self.main_versions.keys()),
            builds: all(&mut self.builds.keys().chain(self.side_attempts.keys())),
            verdicts: all(&mut self.verdicts.keys()),
            runs: all(&mut self.runs.values()),
            missed: Set::new(),
        });
    }

    /// Record a roll by request, or that there is none. It replaces the
    /// wanted version until a later landing or roll. `prior` is what it is to replace.
    pub(crate) fn set_roll(
        &mut self,
        unit: &str,
        roll: Option<(String, u64)>,
        prior: Option<String>,
    ) {
        self.set_prior(unit, prior.filter(|_| roll.is_some()));
        let places = self.places.get_or_insert_default();
        let before = match roll {
            Some(roll) => places.rolls.insert(unit.into(), roll),
            None => places.rolls.remove(unit),
        };
        // That one is no landing which an older service left.
        if before.is_some_and(|(version, _)| self.wanted.get(unit) == Some(&version)) {
            self.wanted.remove(unit);
            places.wanted.remove(unit);
        }
        self.settle(unit);
    }

    pub(crate) fn set_prior(&mut self, unit: &str, prior: Option<String>) {
        let priors = &mut self.places.get_or_insert_default().priors;
        match prior {
            Some(prior) => priors.insert(unit.into(), prior),
            None => priors.remove(unit),
        };
    }

    pub(crate) fn prior_of(&self, unit: &str) -> Option<&String> {
        self.places.as_ref()?.priors.get(unit)
    }

    pub(crate) fn roll_of(&self, unit: &str) -> Option<&(String, u64)> {
        self.places.as_ref()?.rolls.get(unit)
    }

    /// Note the rolls that every host with the unit has now. `hosts` are all that report.
    pub(crate) fn finish_rolls(&mut self, hosts: &Map<String, Host>) {
        let places = self.places.get_or_insert_default();
        for (unit, (version, at)) in &places.rolls {
            let mut records = hosts.values().filter_map(|h| h.units.get(unit)).peekable();
            if records.peek().is_some() && records.all(|r| r.installed.as_ref() == Some(version)) {
                let last = places.rolled.get_or_insert_default();
                let last = last.entry(unit.clone()).or_default();
                *last = (*last).max(*at);
            }
        }
    }

    /// A roll to this version is under way, and it can take a host back from the installed
    /// one: that is what it was to replace, or its request named none. The request set the
    /// target and waits, or it ended before every host has had the version.
    pub(crate) fn rolling(&self, unit: &str, version: &str, installed: &String) -> bool {
        let Some((_, at)) = self.roll_of(unit).filter(|(v, _)| v == version) else {
            return false;
        };
        let replaces = |prior: Option<&String>| prior.is_none_or(|prior| prior == installed);
        let own = |r: &&Roll| r.unit == unit && r.version == version && r.set_at.is_some();
        let mut asked = self.asks.values().filter(own).peekable();
        if asked.peek().is_some() {
            return asked.any(|r| replaces(r.prior.as_ref()));
        }
        let places = self.places.as_ref();
        let last = places.and_then(|p| p.rolled.as_ref()?.get(unit));
        last.is_none_or(|last| last < at) && replaces(self.prior_of(unit))
    }

    // The latest landing and what is wanted, from the landings and the last
    // roll. Nothing else writes these.
    fn settle(&mut self, unit: &str) {
        let places = self.places.get_or_insert_default();
        let landings = places.landings.get(unit);
        let known = |version: &String| landings.is_some_and(|all| all.contains_key(version));
        // Only its own event makes a landing wanted.
        let found = places.found.get(unit);
        let latest = |all: bool| {
            let landings = landings.into_iter().flatten();
            landings
                .filter(|(version, _)| all || found.is_none_or(|found| !found.contains(*version)))
                .map(|(version, at)| (*at, version.clone()))
                .max()
        };
        // An older service left no place for a landing. Its version stands
        // where the upgrade was.
        let old = |versions: &Map<String, String>, places: &Map<String, u64>| {
            let version = versions.get(unit).filter(|version| !known(version))?;
            Some((*places.get(unit)?, version.clone()))
        };
        let main = old(&self.main_versions, &places.main_versions);
        let roll = places.rolls.get(unit).map(|(v, at)| (*at, v.clone()));
        let left = old(&self.wanted, &places.wanted).filter(|_| roll.is_none());
        let landed = latest(false).max(main.clone()).max(left);
        let wanted = match (roll, landed) {
            (Some(roll), Some(landed)) if landed.0 > roll.0 => Some(landed),
            (roll, landed) => roll.or(landed),
        };
        for (now, versions, places) in [
            (
                latest(true).max(main),
                &mut self.main_versions,
                &mut places.main_versions,
            ),
            (wanted, &mut self.wanted, &mut places.wanted),
        ] {
            if let Some((at, version)) = now {
                versions.insert(unit.into(), version);
                places.insert(unit.into(), at);
            }
        }
    }

    /// A landing that was dropped came after what is wanted.
    pub(crate) fn in_doubt(&self, unit: &str) -> bool {
        let place = self.places.as_ref().and_then(|p| p.wanted.get(unit));
        place.is_some_and(|place| self.landing_gap(unit, *place, u64::MAX))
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
        // Old queues also lack an index for builds that never ran. An ID
        // starts with its UTC time, so it gives the attempt's place among
        // the sequenced ones: after each older attempt, before any newer.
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
                    let mut a = self.summary(b, 0);
                    a.seq = self
                        .builds
                        .iter()
                        .filter(|(old, o)| *old < id && o.same_place(&a))
                        .map(|(_, o)| o.seq)
                        .max()
                        .unwrap_or_default();
                    self.builds.insert(id.clone(), a);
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
            self.recover_run(&build, &to);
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
                self.recover_run(&build, &id);
            } else {
                self.retries.remove(&id);
            }
        }
        Ok(())
    }

    // Only the newest unresolved attempt of a build is active. No event
    // orders a recovered one, so compare the UTC times in the IDs. A verdict
    // does not settle it: the recovered attempt still needs fresh proof.
    fn recover_run(&mut self, build: &str, id: &str) {
        if self
            .runs
            .get(build)
            .is_some_and(|run| run.as_str() > id && !self.verdicts.contains_key(run))
        {
            self.displace(build, id);
            self.retries.remove(id);
            self.superseded_runs.insert(id.into());
        } else {
            self.select_run(build, id);
        }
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

    // The first event of a run ranks it. `unskip` can give that one after a
    // copy from a later place, and another run then counts.
    fn rank_run(&mut self, build: &str, id: &str, at: u64) {
        let places = self.places.get_or_insert_default();
        match places.runs.get_mut(id) {
            Some(place) if *place > at => *place = at,
            _ => return,
        }
        if self.runs.get(build).is_none_or(|run| run != id) {
            return;
        }
        let displaced = self.fences.as_ref().and_then(|f| f.displaced.get(build));
        let Some((_, next)) = displaced
            .into_iter()
            .flatten()
            .filter_map(|run| Some((*places.runs.get(run)?, run.clone())))
            .filter(|(place, _)| *place > at)
            .max()
        else {
            return;
        };
        let missed = places.missed.contains(&next);
        self.superseded_runs.remove(&next);
        self.select_run(build, &next);
        if let Some(runs) = self
            .fences
            .as_mut()
            .and_then(|f| f.displaced.get_mut(build))
        {
            runs.retain(|run| *run != next);
        }
        if missed && !self.retried.contains_key(&next) && !self.waiting.contains_key(&next) {
            self.retries.insert(next, "tester".into());
        }
    }

    /// The place of a landing, if the set knows it.
    pub(crate) fn landing(&self, unit: &str, version: &str) -> Option<u64> {
        let places = self.places.as_ref()?;
        places.landings.get(unit)?.get(version).copied()
    }

    /// The known landings of a unit up to a place, the latest first.
    pub(crate) fn landings_to(&self, unit: &str, end: u64) -> Vec<(&String, u64)> {
        let landings = self.places.as_ref().and_then(|p| p.landings.get(unit));
        let mut found: Vec<_> = landings
            .into_iter()
            .flatten()
            .map(|(version, at)| (version, *at))
            .filter(|(_, at)| *at <= end)
            .collect();
        found.sort_unstable_by_key(|(version, at)| std::cmp::Reverse((*at, *version)));
        found
    }

    // Work of a landing whose version is known goes by that version. Tests and
    // work that did not run name only the landing.
    pub(crate) fn summary(&self, b: &Value, seq: u64) -> Artifact {
        let mut a = Artifact::from_summary(b, seq);
        let version = self.version_at(&a.unit, &a.version);
        if version != a.version {
            (a.version, a.names) = (version.to_owned(), None);
        }
        a
    }

    /// The landing at which this version of the unit was built. Its
    /// manifests are of that commit.
    pub(crate) fn head<'a>(&'a self, unit: &str, version: &'a str) -> &'a str {
        let heads = self.heads.get(unit);
        heads
            .and_then(|heads| heads.get(version))
            .map_or(version, String::as_str)
    }

    /// The version of the unit at one of its landings.
    pub(crate) fn version_at<'a>(&'a self, unit: &str, head: &'a str) -> &'a str {
        let heads = self.heads.get(unit).into_iter().flatten();
        let mut versions = heads.filter(|(_, at)| *at == head);
        versions.next().map_or(head, |(version, _)| version)
    }

    // The builder takes the version from the unit's own history, so it can be
    // an earlier commit than the landing. A landing touches its unit, so no
    // two of them have the same version. The first build of a landing gives
    // it. False: this one contradicts that, or belongs to another landing.
    // Until its landing is known a build only keeps the name.
    fn names_version(&mut self, unit: &str, head: &str, version: &str) -> bool {
        if self.landing_known(unit, self.version_at(unit, head)) {
            return self.relate(unit, head, version);
        }
        match self.heads.get(unit).and_then(|heads| heads.get(version)) {
            Some(known) => known == head,
            None => !self.landing_known(unit, version),
        }
    }

    // For a landing that is known, or that comes next.
    fn relate(&mut self, unit: &str, head: &str, version: &str) -> bool {
        if let Some(known) = self.heads.get(unit).and_then(|heads| heads.get(version)) {
            return known == head;
        }
        if self.version_at(unit, head) != head {
            return false;
        }
        if head == version {
            return true;
        }
        let of = |a: &Artifact, version: &str| a.unit == unit && a.version == version;
        let built = |a: &Artifact| of(a, head) && a.passed && a.names.is_none();
        if self.landing_known(unit, version) || self.builds.values().any(built) {
            return false;
        }
        // Builds of the version at its own commit are of no landing.
        self.builds.retain(|id, a| {
            let other = of(a, version);
            if other {
                self.retries.remove(id);
            }
            !other
        });
        self.unbuilt.retain(|_, a| !of(a, version));
        let heads = self.heads.entry(unit.into()).or_default();
        heads.insert(version.into(), head.into());
        self.rename(unit, head, version);
        true
    }

    // Move all that the set has of a landing to the version.
    fn rename(&mut self, unit: &str, head: &str, version: &str) {
        fn shift<T>(all: Option<&mut Map<String, T>>, head: &str, version: &str) {
            if let Some(all) = all
                && let Some(value) = all.remove(head)
            {
                all.insert(version.into(), value);
            }
        }
        let change = |v: &mut String| {
            if v == head {
                *v = version.into();
            }
        };
        shift(self.landed.get_mut(unit), head, version);
        let places = self.places.get_or_insert_default();
        shift(places.landings.get_mut(unit), head, version);
        if let Some(found) = places.found.get_mut(unit)
            && found.remove(head)
        {
            found.insert(version.into());
        }
        if let Some((rolled, _)) = places.rolls.get_mut(unit) {
            change(rolled);
        }
        if unit == "release" {
            shift(Some(&mut self.release_inputs), head, version);
        }
        [&mut self.wanted, &mut self.main_versions]
            .into_iter()
            .chain(self.release_inputs.values_mut())
            .filter_map(|versions| versions.get_mut(unit))
            .for_each(change);
        // A signed order keeps the words that were signed, and so ends.
        let asks = self.asks.values_mut();
        for roll in asks.filter(|r| r.unit == unit && r.signed.is_none()) {
            change(&mut roll.version);
            roll.instead_of.as_mut().map(change);
        }
        for a in self.builds.values_mut().chain(self.unbuilt.values_mut()) {
            if a.unit == unit && a.version == head && a.names.as_ref().is_none_or(|v| v == version)
            {
                (a.version, a.names) = (version.into(), None);
            }
        }
        self.move_fences(unit, head, version);
    }

    // The one way in for a landing: with its platforms from its event or a
    // copy, also through `unskip`, or only its place from a package's record.
    // The first event gives the place.
    fn place_landing(&mut self, unit: &str, head: &str, at: u64, platforms: Option<&Value>) {
        // A build can come before its landing, and so can its name for it.
        if !self.landing_known(unit, self.version_at(unit, head)) {
            let builds = self.builds.values();
            let named = builds
                .filter(|a| a.unit == unit && a.version == head && a.names.is_some())
                .min_by_key(|a| a.seq)
                .and_then(|a| a.names.clone());
            if let Some(version) = named {
                self.relate(unit, head, &version);
            }
        }
        let version = &self.version_at(unit, head).to_owned();
        // Before the landing is known.
        self.fence_unlanded(unit, version);
        let places = self.places.get_or_insert_default();
        let landings = places.landings.entry(unit.into()).or_default();
        let new = !landings.contains_key(version);
        let place = landings.entry(version.clone()).or_insert(at);
        *place = at.min(*place);
        let landed = self.landed.get(unit);
        if let Some(platforms) = platforms {
            self.landed.entry(unit.into()).or_default().insert(
                version.clone(),
                serde_json::from_value(platforms.clone()).unwrap(),
            );
            if let Some(found) = places.found.get_mut(unit) {
                found.remove(version);
            }
        } else if new && landed.is_none_or(|landed| !landed.contains_key(version)) {
            let found = places.found.entry(unit.into()).or_default();
            found.insert(version.clone());
        }
        self.settle(unit);
    }

    /// What the known landings say that a release packs, where they can tell.
    /// The records of the package can.
    pub fn inputs(&self, release: &str) -> Map<String, String> {
        let old = self.release_inputs.get(release);
        let end = self.landing("release", release);
        let landings = self.places.iter().flat_map(|p| p.landings.keys());
        let units: Set<_> = landings
            .filter(|unit| *unit != "release")
            .chain(old.into_iter().flat_map(|old| old.keys()))
            .collect();
        let input = |unit: &str| {
            let old = old.and_then(|old| old.get(unit));
            let landings = self.landings_to(unit, end.unwrap_or(u64::MAX));
            let Some((latest, place)) = landings.first().copied() else {
                let gap = end.is_some_and(|end| self.landing_gap(unit, 0, end));
                return old.filter(|_| !gap);
            };
            // An older service left no place for the release, or for this.
            if old.map_or(end.is_none(), |old| {
                old != latest && (end.is_none() || self.landing(unit, old).is_none())
            }) {
                return None;
            }
            let gap = end.is_some_and(|end| self.landing_gap(unit, place, end));
            (!gap).then_some(latest)
        };
        units
            .into_iter()
            .filter_map(|unit| Some((unit.clone(), input(unit)?.clone())))
            .collect()
    }

    // The commit that health names: the last landing by its first place. One of
    // the kit or the contracts alone has no other place here.
    fn settle_main(&mut self, head: &str, new: Option<u64>) {
        let places = self.places.get_or_insert_default();
        if let Some(at) = new.filter(|at| places.main <= *at) {
            self.main = head.into();
            places.main = at;
        }
        let none = Set::new();
        let units = places.landings.iter();
        let landed = units.flat_map(|(unit, all)| {
            let found = places.found.get(unit).unwrap_or(&none);
            let own = all.iter().filter(|(version, _)| !found.contains(*version));
            own.map(move |(version, at)| (*at, unit, version))
        });
        let landed: Vec<_> = landed
            .map(|(at, unit, version)| {
                let heads = self.heads.get(unit);
                let head = heads.and_then(|heads| heads.get(version));
                (at, head.unwrap_or(version).clone())
            })
            .collect();
        // A copy of it can have come before its first event.
        let first = landed.iter().filter(|(_, of)| *of == self.main).min();
        places.main = first.map_or(places.main, |(at, _)| places.main.min(*at));
        if let Some((at, head)) = landed.into_iter().max().filter(|(at, _)| *at > places.main) {
            (places.main, self.main) = (at, head);
        }
    }

    // An older service left these, with no landing to derive them from.
    fn unplaced(&self, at: u64) -> Map<String, String> {
        let places = self.places.as_ref().map(|p| &p.main_versions);
        self.main_versions
            .iter()
            .filter(|(unit, version)| {
                let place = places.and_then(|p| p.get(*unit));
                self.landing(unit, version).is_none() && place.is_none_or(|place| *place <= at)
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
                let time = m.env.time.timestamp();
                places.times.insert(at, time);
                self.line.link(&b["merge"], time);
                let rows = b["units"].as_array().into_iter().flatten();
                let rows: Vec<_> = rows
                    .map(|row| (string(&row["unit"]), row))
                    .filter(|(unit, _)| !matches!(*unit, "kit" | "contracts"))
                    .collect();
                let dropped = |p: &Self, unit| p.dropped_landing(unit, head, at, time);
                let again = rows.iter().any(|(unit, _)| {
                    let first = self.landing(unit, self.version_at(unit, head));
                    first.is_some_and(|first| first < at) || dropped(self, unit)
                });
                let mut release = false;
                for (unit, row) in rows {
                    if dropped(self, unit) {
                        tracing::warn!(%unit, %head, "ignored a copy of a landing that is no longer kept");
                        continue;
                    }
                    self.place_landing(unit, head, at, Some(&row["platforms"]));
                    release |= unit == "release";
                }
                self.settle_main(head, (!again).then_some(at));
                let version = self.version_at("release", head).to_owned();
                if release && !self.release_inputs.contains_key(&version) {
                    let at = self.landing("release", &version).unwrap_or(at);
                    self.release_inputs.insert(version, self.unplaced(at));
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
                    && (m.env.kind == "evt.builder.not_run" || b["version"].is_string()) =>
            {
                let (unit, head) = (string(&b["unit"]), string(&b["head"]));
                let known = self.version_at(unit, head);
                let version = &b["version"].as_str().unwrap_or(known).to_owned();
                if !self.names_version(unit, head, version) {
                    tracing::warn!(build = %id, %unit, %head, %version, "ignored a build that names a wrong version");
                    return;
                }
                // The first event of an attempt ranks it, also after a copy.
                if let Some(a) = self.builds.get_mut(id) {
                    a.seq = a.seq.min(at);
                }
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
                // Its tests can be known since before this event.
                let seq = self.unbuilt.remove(id).map_or(seq, |a| a.seq.min(seq));
                let artifact = self.summary(b, seq);
                self.builds.insert(id.into(), artifact);
            }
            "evt.tester.verdict"
                if b["repo"] == repo && b["purpose"] == "artifact" && b["kind"] == "release" =>
            {
                let build = string(&b["build"]);
                self.rank_run(build, id, at);
                if self.late_build(build, b) || self.late_run(id, build) {
                    return;
                }
                self.note_unbuilt(build, b, at);
                let places = self.places.get_or_insert_default();
                if !advance(&mut places.verdicts, id, at) {
                    return;
                }
                places.missed.remove(id);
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
                        self.select_run_at(build, id, at);
                    }
                }
            }
            "evt.tester.not_run"
                if b["repo"] == repo && b["purpose"] == "artifact" && b["kind"] == "release" =>
            {
                let build = string(&b["build"]);
                self.rank_run(build, id, at);
                if self.verdicts.contains_key(id)
                    || self.retries.contains_key(id)
                    || self.retried.contains_key(id)
                    || self.waiting.contains_key(id)
                    || self.superseded_runs.contains(id)
                    || self.late_build(build, b)
                    || self.late_run(id, build)
                {
                    return;
                }
                self.note_unbuilt(build, b, at);
                let places = self.places.get_or_insert_default();
                places.missed.insert(id.into());
                if self.select_run_at(build, id, at) {
                    self.retries.insert(id.into(), "tester".into());
                }
            }
            "evt.bridge.drain" => {
                let (host, hold) = (string(&b["host"]), b["hold"].as_u64().unwrap());
                if self.late_drain(host, hold) {
                    return;
                }
                if let std::collections::btree_map::Entry::Vacant(entry) =
                    self.drains.entry(host.into()).or_default().entry(hold)
                {
                    entry.insert(b.clone());
                    if b["outcome"] == "stopped" {
                        self.note_stopped(host);
                    }
                }
            }
            "evt.scheduler.tick" => {
                if places.tick < at {
                    self.tick = m.env.id.clone();
                    places.tick = at;
                }
            }
            k if k.ends_with(".up") => {
                if let Some(host) = b["host"].as_str() {
                    if self.late_up(host, at) {
                        return;
                    }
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

    // Tests can be known before their build. Its version says when they go.
    fn note_unbuilt(&mut self, build: &str, b: &Value, at: u64) {
        if let Some(a) = self.builds.get_mut(build) {
            // Tests come after their build, whatever copy of it came first.
            a.seq = a.seq.min(at);
        } else {
            let first = Artifact {
                passed: false,
                evidence: String::new(),
                ..self.summary(b, at)
            };
            let a = self.unbuilt.entry(build.into()).or_insert(first);
            a.seq = a.seq.min(at);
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
        ensure!(
            explicit.is_some() || !self.build_gap(a),
            "waiting for a fresh artifact, a later one than {id} is no longer kept"
        );
        Ok((id, a))
    }

    /// The run that counts for a build. None of its verdict is judged here.
    fn tested(&self, build: &str) -> Result<&String> {
        let run = self
            .runs
            .get(build)
            .with_context(|| format!("waiting for release tests of {build}"))?;
        let place = self.places.as_ref().and_then(|p| p.runs.get(run));
        ensure!(
            place.is_none_or(|place| !self.run_gap(build, *place)),
            "waiting for fresh release tests of {build}, a later run than {run} is no longer kept"
        );
        Ok(run)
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
            // A recovered attempt shares the sequence of the one before it.
            .max_by_key(|(id, a)| (a.seq, *id))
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
            None => {
                let version = self.wanted.get(unit).context("target no longer wanted")?;
                ensure!(
                    !self.in_doubt(unit),
                    "a later landing of {unit} than {version} is no longer kept, \
                     roll it by request"
                );
                version
            }
        };
        let mut e = Entry {
            version: version.clone(),
            commit: Some(self.head(unit, version).into()),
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
            let run = self.tested(id)?;
            ensure!(
                self.verdicts.contains_key(run),
                "waiting for release tests of {id}"
            );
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
    pub files: files::Files<'a>,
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
        && d["head"].is_string()
        && d["base_sha"] == d["head"]
        && platform(d) == platform_key
}

impl Plan {
    // Built at the landing of its version. While the set has none for it, a
    // record can name any, and `check_origin` looks that landing up.
    fn at_landing(&self, d: &Value) -> bool {
        let (unit, version) = (string(&d["unit"]), string(&d["version"]));
        let head = self.head(unit, version);
        d["head"] == head
            || (head == version
                && !self.landing_known(unit, version)
                && !self.builds.contains_key(string(&d["id"])))
    }

    // Gate work and package inputs may predate the deploy index. Whenever
    // we did record a result, its document must still match that event.
    fn check_evidence(&self, kind: &str, id: &str, d: &Value) -> Result<()> {
        if kind == "builder" {
            if let Some(a) = self.builds.get(id) {
                let key = build_key(d);
                ensure!(
                    a.passed
                        && artifact_matches(
                            d,
                            &a.unit,
                            a.names.as_ref().unwrap_or(&a.version),
                            &a.platform,
                        )
                        && (a.names.is_some() && d["head"] == a.version || self.at_landing(d))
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

impl Plan {
    /// The landings taken so far show that this release packs the version.
    fn certain_input(&self, release: &str, unit: &str, version: &str, key: &str) -> bool {
        let landed = self.landed.get(unit).and_then(|v| v.get(version));
        self.inputs(release).get(unit).is_some_and(|v| v == version)
            && landed.is_some_and(|platforms| platforms.iter().any(|p| p == key))
    }

    /// The place of the landing that this exact artifact names, if the hub
    /// still had it. `find_origins` has read the event.
    fn origin(&self, repo: &str, d: &Value) -> Result<Option<u64>> {
        let id = string(&d["id"]);
        let event = asked_landing(d, repo)?;
        let origin = self
            .origins
            .get(id)
            .filter(|origin| origin.event == event)
            .with_context(|| format!("landing of packed artifact {id} not read yet"))?;
        ensure!(
            !origin.other,
            "packed artifact {id} names another landing than its own"
        );
        let (unit, version) = (string(&d["unit"]), string(&d["version"]));
        let place = self.landing(unit, version);
        // Its event is gone, but what was taken from it still counts.
        if origin.place.is_none() {
            let landed = self.landed.get(unit).and_then(|v| v.get(version));
            ensure!(
                landed.map_or(place.is_none(), |all| all.contains(&platform(d))),
                "no known landing of {unit} {version} for packed artifact {id} on {}",
                platform(d)
            );
        }
        Ok(place.into_iter().chain(origin.place).min())
    }

    /// A packed version that the landings do not show. The builder read it
    /// from the release tree. The artifact must name its landing, and every
    /// landing that is known must agree.
    fn check_origin(&self, repo: &str, package: &Value, input: &Value) -> Result<()> {
        let (unit, version) = (string(&input["unit"]), string(&input["version"]));
        let release = string(&package["version"]);
        let place = self.origin(repo, input)?;
        let end = match self.landing("release", release) {
            Some(end) => Some(end),
            None => self.origin(repo, package)?,
        };
        // The hub drops its oldest events first.
        ensure!(
            place.is_none_or(|place| end.is_some_and(|end| place <= end)),
            "packed {unit} {version} landed after release {release}"
        );
        let known = end.map_or_else(Vec::new, |end| self.landings_to(unit, end));
        if let Some((other, _)) = known
            .into_iter()
            .find(|(other, at)| *other != version && place.is_none_or(|place| *at > place))
        {
            bail!("release {release} holds {unit} {other}, not the packed {version}");
        }
        ensure!(
            !end.is_some_and(|end| self.landing_gap(unit, place.unwrap_or(0), end)),
            "a landing of {unit} near release {release} is no longer kept, \
             so the packed {version} is not certain"
        );
        Ok(())
    }
}

// The event that asked for this artifact, which must be its landing. A retry
// keeps what asked for the first attempt.
fn asked_landing<'a>(d: &'a Value, repo: &str) -> Result<&'a str> {
    let key = platform(d);
    let event = &d["asked"]["event"];
    let ask = &event["body"];
    ensure!(
        event["kind"] == "evt.lander.landed"
            && ask["purpose"] == "artifact"
            && ask["repo"] == repo
            && ask["unit"] == d["unit"]
            && ask["head"] == d["head"]
            && platform(ask) == key,
        "no landing for packed artifact {} on {key}",
        string(&d["id"])
    );
    Ok(string(&event["id"]))
}

// A release tree holds one version of each unit, whatever the platform.
fn one_tree<'a>(packages: impl IntoIterator<Item = &'a Value>) -> Result<()> {
    let mut tree = Map::new();
    for package in packages {
        for row in package["packed"].as_array().into_iter().flatten() {
            let (unit, version) = (string(&row["unit"]), string(&row["version"]));
            let (other, by) = *tree
                .entry(unit)
                .or_insert((version, string(&package["id"])));
            ensure!(
                other == version,
                "one release cannot pack both {unit} {other} in {by} and {version} in {}",
                string(&package["id"])
            );
        }
    }
    Ok(())
}

fn lands(m: &Message, repo: &str, unit: &str, head: &str, key: &str) -> bool {
    m.env.kind == "evt.lander.landed"
        && m.env.about.as_ref().and_then(|a| a.repo.as_deref()) == Some(repo)
        && m.body["merge"]["resulting_main"] == head
        && m.body["units"].as_array().into_iter().flatten().any(|row| {
            let platforms = row["platforms"].as_array();
            row["unit"] == unit && platforms.is_some_and(|p| p.contains(&json!(key)))
        })
}

impl Proof<'_> {
    // Restatements carry no independent proof. Follow them back to their
    // maker, even when the work there was for the gate rather than deploy.
    async fn work(&self, plan: &Plan, kind: &str, id: &str) -> Result<Work> {
        let (prefix, schema) = if kind == "builder" {
            ("doc.builder.build", "doc.builder.build.v2")
        } else {
            // The record does not say its version. The second accepts each
            // well-formed record of the first and refuses a wrong asker,
            // which the first takes for an unknown field.
            ("doc.tester.run", "doc.tester.run.v2")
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
            // An artifact needs all of its own steps in the work it reuses.
            let artifact = first.as_ref().unwrap_or(&d)["purpose"] == "artifact";
            if d["dirty"] == true || d["worktree"] == true || !complete(kind, artifact, &d) {
                let why = format!("incomplete work at {current}");
                return Err(Spoilt { id: id.into(), why }.into());
            }
            check_asker(&d)?;
            if kind == "tester" {
                let ask = &d["asked"]["event"];
                check_asker(ask)?;
                ensure!(
                    asker(&d).is_none_or(|seat| asker(ask) == Some(seat)),
                    "conflicting asker of {current}"
                );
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
            if from.is_none() && d["removed"] == true {
                let why = format!("removed {kind} {current}");
                return Err(Spoilt { id: id.into(), why }.into());
            }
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
                // Whole on both sides does not make them the same steps.
                ensure!(
                    outcomes(&d) == outcomes(initial),
                    "{id} states other steps than {current} ran"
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
                && plan.at_landing(d)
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
            .is_some_and(|d| {
                artifact_matches(&d.value, unit, version, &key) && plan.at_landing(&d.value)
            })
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

    /// Read the landings behind the packages of the releases in use, where the
    /// set did not see them. The builder keeps what asked for an artifact in
    /// its record. Only a landing event itself gives a place. A package that
    /// cannot be read is left out here: its own admission says why.
    pub(crate) async fn find_origins(&self, p: &mut Plan, packages: &Set<String>) {
        for id in packages {
            if p.builds.get(id).is_none_or(|a| !a.passed) {
                continue;
            }
            let Ok(package) = self.work(p, "builder", id).await else {
                continue;
            };
            let package = package.record;
            let release = string(&package["version"]);
            if p.landing("release", release).is_none() {
                self.find_origin(p, &package).await;
            }
            for row in package["packed"].as_array().into_iter().flatten() {
                let (unit, version) = (string(&row["unit"]), string(&row["version"]));
                if p.certain_input(release, unit, version, &platform(row)) {
                    continue;
                }
                let Ok(Some(artifact)) = self.packed_artifact(p, row).await else {
                    continue;
                };
                let key = format!("doc.builder.build.{artifact}");
                if let Ok(d) = self
                    .schemas
                    .doc(self.hub, &key, "doc.builder.build.v2")
                    .await
                {
                    self.find_origin(p, &d.value).await;
                }
            }
        }
    }

    /// Compare the landing of each installed version with that of the wanted one.
    ///
    /// Only what the landings say of `main` itself can do it. A place in the event stream
    /// can be that of a copy, or of a stream that was made again since, also the one that
    /// the builder recorded.
    pub(crate) async fn find_installed(&self, p: &mut Plan, hosts: impl Iterator<Item = &Host>) {
        p.ages.clear();
        for (unit, r) in hosts.flat_map(|h| &h.units) {
            let (Some(installed), Some(wanted)) = (&r.installed, p.wanted.get(unit).cloned())
            else {
                continue;
            };
            if wanted == *installed {
                continue;
            }
            let age = self.age(p, unit, (installed, &r.build), &wanted).await;
            let is_it = |a: &Artifact| a.unit == *unit && a.version == wanted;
            let age = age.unwrap_or_else(|e| match p.builds.values().any(is_it) {
                true => Age::Unknown(format!("{e:#}")),
                false => Age::Unbuilt,
            });
            let of = (unit.clone(), installed.clone(), r.build.clone());
            p.ages.insert(of, (wanted, age));
        }
    }

    async fn age(
        &self,
        p: &mut Plan,
        unit: &str,
        (installed, build): (&str, &str),
        wanted: &str,
    ) -> Result<Age> {
        let told = |p: &Plan| {
            let (from, to) = (p.head(unit, installed), p.head(unit, wanted));
            match (p.line.before(from, to), p.line.before(to, from)) {
                (true, false) => Some(Age::Older),
                (false, true) => Some(Age::Newer),
                _ => None,
            }
        };
        // Only its build says at which landing a version was built that the set does not know.
        // The manifests go by that too, so it is read first.
        let known = p.landing_known(unit, installed) || p.head(unit, installed) != installed;
        if known && let Some(age) = told(p) {
            return Ok(age);
        }
        // An older service kept no steps of main, and the hub can still have these landings.
        // Each can be enough without the other.
        let mut ends = vec![(build.to_owned(), installed)];
        let builds = p.builds.iter();
        let builds = builds.filter(|(_, a)| a.unit == unit && a.version == wanted && a.passed);
        ends.extend(builds.map(|(id, _)| (id.clone(), wanted)));
        let mut failed = None;
        for (build, version) in ends {
            if let Err(e) = self.link_landing(p, &build, unit, version).await {
                failed.get_or_insert(e);
            }
            if let Some(age) = told(p) {
                return Ok(age);
            }
        }
        let apart = || anyhow::anyhow!("the landings that were read do not connect the two");
        Err(failed.unwrap_or_else(apart))
    }

    // Take the landing behind this build as `ingest` does, and which version it gave.
    async fn link_landing(
        &self,
        p: &mut Plan,
        build: &str,
        unit: &str,
        version: &str,
    ) -> Result<()> {
        let key = format!("doc.builder.build.{build}");
        let doc = self.schemas.doc(self.hub, &key, "doc.builder.build.v2");
        let d = doc.await?.value;
        ensure!(
            d["id"] == build && d["unit"] == unit && d["version"] == version,
            "build {build} is of another version"
        );
        let (event, head) = (asked_landing(&d, self.repo)?, string(&d["head"]));
        if let Some(m) = self.hub.fetch(event).await?
            && lands(&m, self.repo, unit, head, &platform(&d))
        {
            p.line.link(&m.body["merge"], m.env.time.timestamp());
        }
        ensure!(
            p.relate(unit, head, version),
            "build {build} names a wrong version"
        );
        Ok(())
    }

    async fn find_origin(&self, p: &mut Plan, d: &Value) {
        let Ok(event) = asked_landing(d, self.repo) else {
            return;
        };
        let (id, unit) = (string(&d["id"]), string(&d["unit"]));
        let (head, version) = (string(&d["head"]), string(&d["version"]));
        if p.origins.get(id).is_none_or(|o| o.event != event) {
            let m = match self.hub.fetch(event).await {
                Ok(m) => m,
                Err(e) => {
                    tracing::warn!(error = %e, build = %id, "cannot read an artifact's landing");
                    return;
                }
            };
            let origin = Origin {
                event: event.to_owned(),
                place: m.as_ref().map(|m| m.place.seq),
                other: m.is_some_and(|m| !lands(&m, self.repo, unit, head, &platform(d))),
            };
            p.origins.insert(id.into(), origin);
        }
        let origin = &p.origins[id];
        let place = origin.place.filter(|_| !origin.other);
        // The build's own event can have been set aside.
        if (place.is_some() || p.landing_known(unit, head)) && !p.relate(unit, head, version) {
            tracing::warn!(build = %id, %unit, %head, %version, "a packed build names a wrong version");
        } else if let Some(place) = place {
            p.place_landing(unit, head, place, None);
        }
    }

    async fn packed(
        &self,
        plan: &Plan,
        op: &Operation,
        key: &str,
        build: &Value,
    ) -> Result<Vec<Work>> {
        ensure!(hgl_ai_kit::hub::is_head(&op.version), "bad release commit");
        let list = self
            .landed_file(plan, "release", &op.version, "release.toml")
            .await?;
        let list: toml::Value = toml::from_str(&list)?;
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
        let mut works = Vec::new();
        let inputs = plan.inputs(&op.version);
        for row in build["packed"]
            .as_array()
            .context("missing packed inputs")?
        {
            let unit = string(&row["unit"]);
            let id = string(&row["build"]);
            let version = string(&row["version"]);
            ensure!(
                ids.insert(id)
                    && expected.remove(unit)
                    && hgl_ai_kit::hub::is_head(version)
                    && platform(row) == key
                    && row["without"].is_null(),
                "wrong packed input {unit} {id}"
            );
            if let Some(known) = inputs.get(unit).filter(|known| *known != version) {
                bail!(
                    "wrong packed input {unit} {id}: release {} holds {unit} {known}, \
                     not the packed {version}",
                    op.version
                );
            }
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
                    && plan.at_landing(&input.record)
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
            // On every proof, as another landing can have been given since.
            if !plan.certain_input(&op.version, unit, version, key) {
                plan.check_origin(self.repo, build, &input.record)?;
            }
            works.push(input);
        }
        ensure!(expected.is_empty(), "missing packed units {expected:?}");
        if let Some(r) = repack {
            return Err(r.into());
        }
        Ok(works)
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
                    !p.waiting_for(artifact, true),
                    "waiting for fresh proof of {artifact}"
                );
                let run = p.tested(artifact)?;
                proof.push(self.verdict(p, run, input).await?);
            }
            proof.push(self.verdict(p, run, &work).await?);
            records.insert(key.clone(), work.record);
        }
        one_tree(records.values())?;
        Ok(Checked {
            proof: digest(proof),
            records,
        })
    }

    /// The version of each unit in this package.
    pub(crate) async fn packed_versions(&self, id: &str) -> Result<Map<String, String>> {
        let key = format!("doc.builder.build.{id}");
        let doc = self.schemas.doc(self.hub, &key, "doc.builder.build.v2");
        let package = doc.await?.value;
        one_tree([&package])?;
        let rows = package["packed"].as_array().into_iter().flatten();
        let of = |row: &Value| (string(&row["unit"]).into(), string(&row["version"]).into());
        Ok(rows.map(of).collect())
    }

    /// The packages that an override selects together, also those of the
    /// platforms that this order is not for.
    pub(crate) async fn check_together(&self, builds: &Map<String, String>) -> Result<()> {
        let mut packages = Vec::new();
        for id in builds.values() {
            let key = format!("doc.builder.build.{id}");
            let doc = self.schemas.doc(self.hub, &key, "doc.builder.build.v2");
            packages.push(doc.await?.value);
        }
        one_tree(&packages)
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
// The step has no other mark. An example of `doc.builder.build.v2` has them,
// and both units test against it.
const LEFT_OUT: &str = "left out by the landed recipe";

/// Every step of the full recipe ran whole, by the builder's own rule
/// (`Summary::ran_full`). Only its trigger, the landed recipe or the
/// override that the record names can leave a build's step out. The tester
/// has no row for a step that it does not run.
fn complete(kind: &str, artifact: bool, d: &Value) -> bool {
    let ran = |row: &Value| {
        row["status"] == "pass"
            && row["trigger_skip"].is_null()
            && (row["selection"].is_null()
                || matches!(string(&row["selection"]), "full" | "nightly"))
    };
    // An artifact runs as the full build of `main`, which has every step for
    // `main`. A gate or Ready build does not.
    let excluded = |row: &Value| match string(&row["trigger_skip"]) {
        "main-only" | "main-release-only" => !artifact,
        "release-only" | "trigger-mismatch" => true,
        _ => false,
    };
    let left_out = |row: &Value| {
        kind == "builder"
            && row["status"] == "skipped"
            && row["selection"].is_null()
            && (excluded(row)
                || row["trigger_skip"].is_null() && row["reason"] == LEFT_OUT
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

// Each step and how it ended. A summary can leave out the rest of a row.
fn outcomes(d: &Value) -> Vec<(&str, &str)> {
    let rows = d["steps"].as_array().into_iter().flatten();
    let mut all: Vec<_> = rows
        .map(|row| (string(&row["name"]), string(&row["status"])))
        .collect();
    all.sort_unstable();
    all
}

// The seat that asked, by name or by parts.
fn asker(d: &Value) -> Option<(&Value, &Value)> {
    let seat = (&d["notify"], &d["notify_parts"]);
    (!seat.0.is_null() || !seat.1.is_null()).then_some(seat)
}

// Only a role's work has an asker, and never two.
pub(crate) fn check_asker(d: &Value) -> Result<()> {
    if let Some((name, parts)) = asker(d) {
        ensure!(
            matches!(string(&d["purpose"]), "ready" | "iterate" | "custom")
                && (name.is_null() || parts.is_null()),
            "wrong asker of {}",
            string(&d["id"])
        );
    }
    Ok(())
}

// Release tests of a Ready build answer the ask that started the build.
fn check_ask(run: &Value, build: &Value) -> Result<()> {
    let event = &run["asked"]["event"];
    if run["purpose"] != "ready" {
        return Ok(());
    }
    let request = &build["asked"]["request"]["env"];
    let asked = Some((&request["seat"], &request["seat_parts"]));
    ensure!(
        asker(event) == asker(build)
            && (build.get("asked").is_none()
                || (event["ask"] == request["id"] && asker(event) == asked)),
        "tests {} answer another ask",
        string(&run["id"])
    );
    Ok(())
}

fn check_tested_build(run: &Value, build: &Value) -> Result<()> {
    check_ask(run, build)?;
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

/// The record was read, and its work proves nothing. Only new work helps.
#[derive(Debug, thiserror::Error)]
#[error("{why}")]
pub(crate) struct Spoilt {
    pub id: String,
    why: String,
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
    let key = digest((
        platform(b),
        &b["purpose"],
        &b["unit"],
        &b["head"],
        &b["status"],
        counted_key(b, build_key(b)),
    ));
    match &b["notify_parts"] {
        Value::Null => key,
        parts => digest((key, parts)),
    }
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

#[cfg(test)]
mod orders;
