//! The gate of one change: its unit, its requests and the statements that
//! answer them. A request's ids follow from the ask, both commits and the
//! work it replaces, so a restart asks the same request again.
use crate::{
    builds::{Change, DispatchPass, Want, is_service, platform as stated},
    evidence::{Target, earlier},
    journal::{TrainJobs, Work, current_visit},
    landing::Staged,
    past::{AskedOn, Base, Past},
    queue::LandAsk,
    redact::redact,
    standing::{self, Status, Unmet, blocked, ends, fails},
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{Draft, Hub, HubError, Message, Time};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

mod failure;
pub(crate) use failure::TrainFailure;

/// The reserved unit whose directory is the root (contracts/README.md).
pub const REPOSITORY: &str = "repository";
/// `kit/`. Each unit builds against it, so its gate has every unit too.
pub const KIT: &str = "kit";
/// `contracts/`.
pub const CONTRACTS: &str = "contracts";
/// The one unit that packs the artifacts of others (`required::packs_nothing`).
pub const RELEASE: &str = "release";
/// The targets that no directory under `units/` has the name of.
const RESERVED: [&str; 3] = [REPOSITORY, KIT, CONTRACTS];

/// Whether this is a directory under `units/`, which alone can be deployed.
pub fn is_unit(target: &str) -> bool {
    !RESERVED.contains(&target)
}

/// The kit and the contracts have no recipe of their own: `main` holds a
/// reviewed plan for each (units/builder/README.md).
pub fn is_area(target: &str) -> bool {
    matches!(target, KIT | CONTRACTS)
}

/// The owner's rows that choose the gate of a path: `units` of the repository.
pub fn rows<'a>(file: &'a Value, repo: &str) -> &'a Value {
    &file["github"]["gate"][repo]["units"]
}

/// By the settings this repository has no `units/`.
pub fn whole(rows: &Value) -> bool {
    rows.as_object()
        .is_some_and(|rows| rows.len() == 1 && rows.contains_key(REPOSITORY))
}

/// The settings say that there are no units, and git has this one.
pub fn out_of_date(repo: &str, unit: &str) -> anyhow::Error {
    let why = format!(
        "the landing settings are out of date: github.gate.{repo}.units has only the row \
         {REPOSITORY}, and {unit} exists: add a row for each unit"
    );
    fails(1, why)
}

/// The release test recipe of a target, as a Git object name. A change of the
/// kit or the contracts is tested by the plan of `main`, never by its own.
pub fn tests_file(repo: &str, unit: &str, staged: &Staged) -> String {
    tests_file_at(repo, unit, &staged.main, &staged.merge)
}

pub fn tests_file_at(repo: &str, unit: &str, main: &str, merge: &str) -> String {
    match unit {
        REPOSITORY => format!("{merge}:tests.toml"),
        KIT | CONTRACTS => format!("{main}:units/builder/plans/{repo}/{unit}/tests.toml"),
        unit => format!("{merge}:units/{unit}/tests.toml"),
    }
}

/// The paths that a change of this target can have (`tier::check_scope`).
pub fn scope(unit: &str, rows: &Value) -> Vec<String> {
    match unit {
        REPOSITORY => vec![crate::tier::WHOLE.into()],
        KIT => {
            let units = rows.as_object().into_iter().flat_map(|rows| rows.keys());
            let locks = units
                .filter(|unit| is_unit(unit))
                .map(|unit| format!("units/{unit}/Cargo.lock"));
            let mut scope: Vec<_> = [format!("{KIT}/")].into_iter().chain(locks).collect();
            scope.sort();
            scope
        }
        CONTRACTS => vec![format!("{CONTRACTS}/")],
        unit => vec![format!("units/{unit}/")],
    }
}

fn kit_dependency(path: &str) -> bool {
    matches!(path, "kit/Cargo.toml" | "kit/Cargo.lock")
}

fn unit_lock(path: &str) -> bool {
    path.strip_prefix("units/")
        .and_then(|rest| rest.strip_suffix("/Cargo.lock"))
        .is_some_and(|unit| !unit.is_empty() && !unit.contains('/'))
}

/// The kit's dependencies, with the locks of the units that have them
/// (`only_dependencies` in units/checks/src/change.rs).
fn refresh(paths: &BTreeSet<String>) -> bool {
    paths.iter().any(|p| kit_dependency(p))
        && paths.iter().all(|p| kit_dependency(p) || unit_lock(p))
}

/// The units that these paths of one step of `main` touch, which can be several. The
/// lock of a unit does not count in a step that touches the kit, whatever else is in it:
/// the builder makes no version of the unit of it (`version_at` in units/builder/src/lane.rs).
pub fn units(paths: &BTreeSet<String>) -> BTreeSet<String> {
    let kit = paths.iter().any(|p| p.split('/').next() == Some(KIT));
    let paths = paths.iter().filter(|p| !(kit && unit_lock(p)));
    let plain = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-';
    let below = paths.filter_map(|p| p.strip_prefix("units/"));
    below
        .filter_map(|rest| rest.split_once('/'))
        .map(|(unit, _)| unit)
        .filter(|unit| is_unit(unit) && unit.bytes().all(plain))
        .map(String::from)
        .collect()
}

/// One change, one target (V6). The owner's rows choose it, never the change.
/// What else it has to prove is `required::targets`.
/// A fault of the settings leaves the ask waiting: they are read at each look.
pub fn unit_of(repo: &str, rows: &Value, paths: &BTreeSet<String>) -> Result<String> {
    if rows.as_object().is_none_or(|rows| rows.is_empty()) {
        let why = format!(
            "the landing settings have no unit for this repository: set \
             github.gate.{repo}.units.UNIT.verdicts, with the unit {REPOSITORY} if it has no units/"
        );
        return Err(fails(1, why));
    }
    let whole = whole(rows);
    let covered = |path: &str| {
        rows.get(REPOSITORY).is_some_and(|row| match &row["paths"] {
            Value::Array(listed) => listed
                .iter()
                .filter_map(Value::as_str)
                .any(|p| !p.is_empty() && path.starts_with(p)),
            listed => listed.is_null(),
        })
    };
    let refresh = refresh(paths);
    let mut units = BTreeSet::new();
    for path in paths {
        let unit = match path.split_once('/') {
            _ if whole => None,
            Some(("units", rest)) => match rest.split_once('/') {
                Some((unit, _)) if !is_unit(unit) => {
                    return Err(blocked(format!("units/{unit}/ has a reserved name")));
                }
                Some(_) if refresh => Some(KIT),
                unit => unit.map(|(unit, _)| unit),
            },
            Some((area, _)) if is_area(area) => {
                // The owner opens it, once its builds and tests are served.
                if rows.get(area).is_none() {
                    let why = format!(
                        "no gate yet for {area}/: the landing settings have no row {area}: {path}"
                    );
                    return Err(blocked(why));
                }
                Some(area)
            }
            _ => None,
        };
        units.insert(match unit {
            Some(unit) => unit,
            None if covered(path) => REPOSITORY,
            None => return Err(blocked(format!("no gate covers {path}"))),
        });
    }
    let mut units = units.into_iter();
    let unit = units.next().context("the change touches no path")?;
    if units.next().is_some() {
        return Err(blocked("the change crosses units"));
    }
    Ok(unit.into())
}

/// As the tester names the recipe it ran (units/tester/src/lane.rs `digest`).
pub fn recipe_rev(text: &[u8]) -> u64 {
    let digest = Sha256::digest(text);
    u64::from_be_bytes(digest[..8].try_into().expect("eight bytes")) >> 1
}

/// The kit's answer for a unit that a request reached after its `until`
/// (kit/src/service.rs).
pub const LATE: &str = "late: received after its until";

/// The builder's answer to a gate request. The hub keeps it for the request's
/// id, so a request that was not taken is sent again under another, from `again`
/// on: whatever wakes the lander before that, a short fault can still last.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Told {
    Accepted,
    /// It was too late for the builder, which never saw it.
    Late {
        again: Time,
    },
    /// The builder can also say this for a short fault of its own.
    Refused {
        why: String,
        again: Time,
    },
}

/// By the id of the gate request, with the ask that it is for.
pub type Asked = BTreeMap<String, (String, Told)>;

/// What is saved of a gate before this request for it leaves. `saved` has the gates so far.
/// `ahead` is the staged merge that the ask is to stand on, with the requests under it.
pub fn asked_on(
    ask: &LandAsk,
    request: &Draft,
    saved: &[AskedOn],
    ahead: Option<&(String, Vec<String>)>,
) -> Result<AskedOn> {
    let text = |key: &str| {
        let text = request.body[key].as_str().map(str::to_owned);
        text.with_context(|| format!("a gate request without {key}"))
    };
    let (unit, main) = (text("unit")?, text("base")?);
    let platform = stated(&request.body);
    let on = match ahead.filter(|(base, _)| *base == main) {
        Some((_, on)) => on.clone(),
        // Asked for again on the base that it has.
        None => {
            let mut rows = saved.iter();
            let row = rows.find(|r| r.is_of(&ask.request, &unit, &platform) && r.main == main);
            row.map_or_else(Vec::new, |row| row.on.clone())
        }
    };
    Ok(AskedOn {
        request: ask.request.clone(),
        unit,
        platform,
        main,
        on,
        pending: false,
    })
}

pub struct Gate<'a> {
    pub ask: &'a LandAsk,
    /// The life of the task that the entry names ([crate::queue::Queue::life]).
    pub life: Option<u64>,
    pub staged: &'a Staged,
    pub unit: &'a str,
    /// The revision of the staged merge's `tests.toml`.
    pub test_recipe: u64,
    /// Read for the unit `repository` alone.
    pub change: Option<&'a Change>,
    pub originals: &'a [&'a Message],
    /// The EVT boundary used to identify the gate request.
    pub after: u64,
    /// Receiver visit identity for timed single gates.
    pub visit: Option<&'a str>,
    /// Receiver move time and shared sequence floor for evidence eligibility.
    pub moved: Option<(Time, u64)>,
    pub asked: &'a Asked,
    /// The gates on earlier `main`s. `None`: only one on the staged main counts.
    pub past: Option<&'a Past<'a>>,
    /// Pre-fetched recorded build IDs of the ask, shared across targets. A lander that did not
    /// hear the replies finds the retry that the builder took by them.
    pub recorded: Option<&'a BTreeSet<String>>,
}

/// That a gate is of a shared train.
#[derive(Clone, Copy)]
pub(crate) struct OfTrain<'a> {
    /// Automatic attempts of saved requests, by request ID.
    pub(crate) retries: &'a BTreeMap<String, Vec<String>>,
    /// Work that was not run is asked for once more after this wait, each time.
    pub(crate) again: chrono::Duration,
    /// Of a repository with units.
    pub(crate) units: bool,
}

pub enum State {
    Pass(Work),
    /// Send this request.
    Open(Box<Draft>),
    /// Send this request again. The builder took it, and its reply did not arrive.
    Unheard(Box<Draft>),
    /// The builder did not take the last request, for this reason. The next is
    /// not due yet.
    Held(String),
    /// The builder took this build, and has not answered.
    Building(String),
    /// Built, and the tests have not answered.
    Testing(String),
}

impl Gate<'_> {
    pub(crate) fn request_visit(&self) -> String {
        request_visit(self.after, self.visit)
    }

    fn target<'a>(&'a self, main: &'a str) -> Target<'a> {
        Target {
            repo: &self.ask.repo,
            pr: self.ask.pr,
            issue: self.ask.task(),
            head: &self.ask.head,
            main,
        }
    }

    /// The earlier main of a gate, if that counts on the staged one. One that cannot be
    /// compared does not, so a gate on the main of now can go ahead. The checks of an
    /// attempt fail on it ([Past::require]).
    async fn earlier_main(&self, main: &str) -> Option<Base> {
        let past = self.past.filter(|_| main != self.staged.main)?;
        past.counts(main).await.unwrap_or_else(|e| {
            let why = redact(&format!("{e:#}"));
            tracing::warn!(main, %why, "an earlier gate cannot be compared");
            None
        })
    }

    /// `units`: of a unit train, which leaves out no step by path. Nor may a train whose
    /// comparison does not show the builder each path that a member's branch touches.
    fn request(&self, main: &str, platform: &str, after: &str, units: bool) -> Result<Draft> {
        builder_request(
            self.ask,
            (self.request_visit(), self.life),
            main,
            self.unit,
            platform,
            after,
            units || self.unit != REPOSITORY || self.change.is_some_and(Change::hides_path),
        )
    }

    /// [begun_in_another_life] on the staged main. It needs [Self::recorded].
    pub(crate) async fn begun_in_another_life(
        &self,
        hub: &dyn Hub,
        platform: &str,
    ) -> Result<bool> {
        let Some(ids) = self.recorded else {
            return Ok(false);
        };
        let pair = (self.unit, platform);
        let visit = (self.request_visit(), self.life);
        begun_in_another_life(hub, ids, self.ask, &self.staged.main, pair, visit).await
    }

    fn statements<'a>(&'a self, unit: &'a str, kind: &'a str) -> impl Iterator<Item = &'a Value> {
        self.events(unit, kind).map(|m| &m.body)
    }

    fn events<'a>(
        &'a self,
        unit: &'a str,
        kind: &'a str,
    ) -> impl DoubleEndedIterator<Item = &'a Message> {
        let (after, moved) = self
            .moved
            .map_or((self.after, None), |(at, floor)| (floor, Some(at)));
        self.originals
            .iter()
            .copied()
            .filter(move |m| is_service(&m.env.sender, unit) && m.env.kind == kind)
            .filter(move |m| current_visit(m, self.originals, after, moved))
    }

    /// A pass of this head on this main, or on an earlier one that still counts
    /// ([Past]), whoever asked for it. The newest
    /// that still stands: the records behind both statements are read. If none
    /// does, why the newest pass of each build was refused, with the newest refusal first.
    /// `train`: only what that unit train sent proves its gate.
    async fn pass(
        &self,
        hub: &dyn Hub,
        platform: &str,
        train: Option<&TrainJobs>,
    ) -> Result<Result<(Work, DispatchPass), Refusals>> {
        let mut refused = Refusals::default();
        let shared = train.is_some() || self.change.is_some_and(Change::is_train);
        // A replacement builder can state the same build ID. An older statement
        // that disagrees with the durable record must not hide the current one.
        let pairs = self
            .events("tester", "evt.tester.verdict")
            .rev()
            .flat_map(|verdict| {
                self.events("builder", "evt.builder.built")
                    .rev()
                    .filter(move |built| built.body["id"] == verdict.body["build"])
                    // The other pairs and tips of a train are no refused work of this one.
                    .filter(move |built| {
                        let b = &built.body;
                        !shared
                            || (b["unit"] == self.unit
                                && b["head"] == self.ask.head
                                && stated(b) == platform)
                    })
                    .map(move |built| (built, verdict))
            });
        for (built, verdict) in pairs {
            let id = built.body["id"].as_str().unwrap_or_default().to_owned();
            refused.newest.get_or_insert_with(|| id.clone());
            // The builder alone can name the recipe it holds from main. Its
            // statement and its record have to agree on it.
            let Some(build_recipe) = built.body["recipe_rev"].as_u64() else {
                refused
                    .reasons
                    .entry(id)
                    .or_insert_with(|| "its build names no recipe".into());
                continue;
            };
            let on = built.body["base_sha"].as_str().unwrap_or_default();
            let base = self.earlier_main(on).await;
            let (main, tree) = match &base {
                Some(base) => (&base.main, &base.tree),
                None => (&self.staged.main, &self.staged.tree),
            };
            // Without its tree it cannot be told what an earlier one was built from.
            if base.is_some() && built.body["tree"] != *tree {
                refused
                    .reasons
                    .entry(id)
                    .or_insert_with(|| "its build states another tree".into());
                continue;
            }
            let packed = BTreeMap::new();
            let want = Want {
                target: self.target(main),
                unit: self.unit,
                platform,
                tree,
                build_recipe,
                test_recipe: self.test_recipe,
                packed: &packed,
                change: self.change,
            };
            let judged = match train {
                Some(jobs) => want.train_verdict(hub, built, verdict, jobs).await,
                None => want.verdict_state(hub, built, verdict).await,
            };
            match judged {
                Ok(pass) => {
                    return Ok(Ok((
                        Work {
                            build: built.place.seq,
                            verdict: verdict.place.seq,
                            build_recipe,
                            test_recipe: self.test_recipe,
                            packed,
                            base,
                        },
                        pass,
                    )));
                }
                // Unread is not refuted: the next look reads it again.
                Err(e) if e.is::<HubError>() => {
                    return Err(e.context("a pass of this gate is unread"));
                }
                Err(e) => {
                    refused.reasons.entry(id).or_insert_with(|| e.to_string());
                }
            }
        }
        Ok(Err(refused))
    }

    /// The newest build of this gate from before the branch's present visit, and
    /// why it does not count.
    pub fn earlier(&self, platform: &str) -> Option<String> {
        let (after, moved) = self
            .moved
            .map_or((self.after, None), |(at, floor)| (floor, Some(at)));
        let of = |m: &&&Message| {
            let b = &m.body;
            is_service(&m.env.sender, "builder")
                && m.env.kind == "evt.builder.built"
                && b["repo"] == self.ask.repo
                && b["head"] == self.ask.head
                && b["base_sha"] == self.staged.main
                && b["unit"] == self.unit
                && stated(b) == platform
                && !crate::evidence::in_visit(m, after, moved)
        };
        let built = self.originals.iter().rev().find(of)?;
        let id = built.body["id"].as_str()?;
        let at = built.place.seq;
        let why = if at <= after {
            earlier(after)
        } else if built.accepted_at().is_none() {
            "missing its hub storage time".into()
        } else {
            "from before the branch's present visit (receiver branch move)".into()
        };
        Some(format!("build {id} at EVT {at} is {why}"))
    }

    /// What already decides on the staged main: a pass, or as `Err` a failure of the work
    /// that was last asked for. `None`: nothing does yet, and nothing is asked for.
    pub async fn decided(&self, hub: &dyn Hub, platform: &str) -> Result<Option<Work>> {
        let refusals = match self.pass(hub, platform, None).await? {
            Ok((work, _)) => return Ok(Some(work)),
            Err(refusals) => refusals,
        };
        let asked = |past: &Past<'_>| {
            let main = past.asked_on(&self.ask.request, self.unit, platform)?;
            Some(main.to_owned())
        };
        let Some(main) = self.past.and_then(asked) else {
            return Ok(None);
        };
        let base = self.earlier_main(&main).await;
        if base.is_none() && main != self.staged.main {
            return Ok(None);
        }
        let tree = base.as_ref().map(|base| base.tree.as_str());
        let at = (&*main, tree);
        match self.work(hub, platform, at, &refusals, None).await {
            Err(e) if e.is::<HubError>() || is_end(&e) => Err(e),
            _ => Ok(None),
        }
    }

    /// `Err` ends the ask: the gate failed, or was not run.
    pub async fn state(&self, hub: &dyn Hub, platform: &str) -> Result<State> {
        match self.pass(hub, platform, None).await? {
            Ok((work, _)) => Ok(State::Pass(work)),
            Err(refusals) => self.pending(hub, platform, &refusals, None).await,
        }
    }

    /// One pair of a train. It keeps the revisions of every producer behind the pass. As
    /// `Err`, why each pass was refused. `jobs`: only what this unit train sent proves it.
    pub(crate) async fn train_pass(
        &self,
        hub: &dyn Hub,
        platform: &str,
        jobs: Option<&TrainJobs>,
    ) -> Result<Result<(Work, DispatchPass), Refusals>> {
        ensure!(self.past.is_none(), "a train needs its own gate");
        self.pass(hub, platform, jobs).await
    }

    /// What a pair without a pass waits for. `train`: the shared train that it is of.
    pub(crate) async fn pending(
        &self,
        hub: &dyn Hub,
        platform: &str,
        refusals: &Refusals,
        train: Option<OfTrain<'_>>,
    ) -> Result<State> {
        // Asked for on an earlier main, it stays there for as long as that counts.
        let on = |past: &Past<'_>| {
            let main = past.asked_on(&self.ask.request, self.unit, platform)?;
            Some(main.to_owned())
        };
        if let Some(main) = self.past.and_then(on)
            && let Some(base) = self.earlier_main(&main).await
        {
            let at = (&*base.main, Some(base.tree.as_str()));
            let state = self.work(hub, platform, at, refusals, train).await;
            // What neither proves the gate nor ends the ask is asked for anew.
            let anew = |e: &anyhow::Error| !e.is::<HubError>() && !is_end(e);
            if !state.as_ref().is_err_and(anew) {
                return state;
            }
        }
        let at = (&*self.staged.main, None);
        self.work(hub, platform, at, refusals, train).await
    }

    /// Where the work stands that was asked for on this main. `tree`: what a build on an
    /// earlier one has to state, also for its failure to count.
    async fn work(
        &self,
        hub: &dyn Hub,
        platform: &str,
        (main, tree): (&str, Option<&str>),
        refusals: &Refusals,
        train: Option<OfTrain<'_>>,
    ) -> Result<State> {
        let units = train.is_some_and(|t| t.units);
        // Not of a request that is itself at fault: that would not run either.
        let later = |m: &Message| {
            let of = train.filter(|_| m.body["not_run_cause"] != "invalid-request")?;
            let reason = m.body["reason"].as_str().unwrap_or("no reason given");
            let why = match m.body["id"].as_str() {
                Some(id) => format!("{id}: not run: {reason}"),
                None => format!("not run: {reason}"),
            };
            Some((m.env.time + of.again, why))
        };
        let retries = train.map(|t| t.retries);
        let train = train.is_some();
        let mut after = String::new();
        let mut seen = BTreeSet::new();
        let mut refused = false;
        let mut held = None;
        let mut no_more_retries = false;
        loop {
            let mut request = self.request(main, platform, &after, units)?;
            let mut id = request.body["id"].as_str().expect("build id").to_owned();
            ensure!(seen.insert(id.clone()), "gate work replaced in a circle");
            let has_event = |id: &str| {
                let mut not_run = self.statements("builder", "evt.builder.not_run");
                let mut built = self.statements("builder", "evt.builder.built");
                not_run.any(|b| b["id"] == id) || built.any(|b| b["id"] == id)
            };
            let sent = request.id.as_ref().and_then(|id| self.asked.get(id));
            if let Some(recorded_ids) = self.recorded
                && sent.is_none()
                && !has_event(&id)
                && !recorded(hub, &id).await?
                && !no_more_retries
            {
                let found = find_recorded_retry(
                    hub,
                    recorded_ids,
                    self.ask,
                    main,
                    (self.unit, platform),
                    (self.request_visit(), &seen),
                    self.life,
                )
                .await?;
                match found {
                    Some((retry_id, retry_req)) => {
                        ensure!(
                            seen.insert(retry_id.clone()),
                            "gate work replaced in a circle"
                        );
                        id = retry_id;
                        request = retry_req;
                    }
                    None => no_more_retries = true,
                }
            }
            // A damaged negative answer cannot authorize another train
            // build. IdTaken can, even if the foreign build has events.
            let sent = request.id.as_ref().and_then(|id| self.asked.get(id));
            // Without any answer, it may be such an IdTaken that got lost.
            let unproved = match sent {
                None => train,
                Some((_, told)) => train && !matches!(told, Told::Accepted),
            };
            let owned = if unproved {
                let original = request.id.as_deref().context("missing train request")?;
                hub.doc_get(&format!("{BUILD}.{id}")).await?.map(|doc| {
                    doc.value["id"] == id
                        && owns_gate(
                            &doc.value,
                            &self.ask.repo,
                            &self.ask.head,
                            main,
                            (self.unit, platform),
                            &id,
                            original,
                        )
                })
            } else {
                None
            };
            // Of a unit train, an event without a record is not its own either.
            let ours = owned.unwrap_or(!(units && unproved));
            // The next lander request always chains from the saved job, even when
            // another builder attempt of that same request supplied the event.
            after = id.clone();
            let unrun = |build: &str| {
                self.events("builder", "evt.builder.not_run")
                    .find(|m| m.body["id"] == build)
            };
            let mut retry = false;
            if ours && let Some(first) = unrun(&id) {
                let mut last = first;
                if let Some(attempts) = request.id.as_ref().and_then(|key| retries?.get(key)) {
                    for attempt in attempts {
                        if let Some(m) = unrun(attempt) {
                            if m.place.seq > last.place.seq {
                                last = m;
                            }
                        } else {
                            ensure!(!retry, "multiple automatic attempts of one gate request");
                            id.clone_from(attempt);
                            retry = true;
                        }
                    }
                }
                if !retry {
                    held = Some(
                        later(last).ok_or_else(|| not_run("build", platform, &last.body, train))?,
                    );
                    continue;
                }
            }
            let matches = |b: &Value| ours && b["id"] == id;
            let Some(b) = self
                .statements("builder", "evt.builder.built")
                .find(|b| matches(b))
            else {
                if retry || owned == Some(true) && sent.is_some() {
                    return Ok(State::Building(id));
                }
                match sent.map(|(_, told)| told) {
                    None => {
                        // The builder records a build before it replies.
                        let exists = if unproved {
                            owned.is_some()
                        } else {
                            recorded(hub, &id).await?
                        };
                        if exists {
                            return Ok(State::Unheard(Box::new(request)));
                        }
                        let now = hub.clock().now();
                        return Ok(match held {
                            Some((again, why)) if now < again => State::Held(why),
                            _ => State::Open(Box::new(request)),
                        });
                    }
                    Some(Told::Accepted) => return Ok(State::Building(id)),
                    Some(Told::Late { again }) => held = Some((*again, LATE.to_owned())),
                    // Said twice, it is about the request.
                    Some(Told::Refused { why, .. }) if refused => {
                        return Err(unasked(platform, "build", why));
                    }
                    Some(Told::Refused { why, again }) => {
                        refused = true;
                        held = Some((*again, why.clone()));
                    }
                }
                continue;
            };
            ensure!(stated(b) == platform, "a gate built on another platform");
            ensure!(
                tree.is_none_or(|tree| b["base_sha"] == *main && b["tree"] == *tree),
                "the build {id} states another main or tree"
            );
            if build_replaced(hub, &id).await? {
                continue;
            }
            if b["status"] != "pass" {
                if train {
                    let failure = self.failure(hub, platform, &request, b, None, units);
                    return Err(failure.await?.into());
                }
                return Err(failed("build", platform, &id));
            }
            if let Some(v) = self
                .statements("tester", "evt.tester.verdict")
                .filter(|v| v["build"] == id)
                .last()
            {
                let run = v["id"].as_str().context("a verdict names no run")?;
                if run_replaced(hub, run).await? {
                    continue;
                }
                if v["word"] != "pass" {
                    if train {
                        let failure = self.failure(hub, platform, &request, b, Some(v), units);
                        return Err(failure.await?.into());
                    }
                    return Err(failed("tests", platform, run));
                }
                let own = refusals
                    .reasons
                    .get(&id)
                    .map_or("no reason known", String::as_str);
                if train {
                    let (id, why) = refusals.newest().unwrap_or((&id, own));
                    anyhow::bail!("the pass {id} does not prove this gate: {why}");
                }
                anyhow::bail!("{platform}: the pass {id} does not prove this gate: {own}");
            }
            let mut unrun = None;
            let told = self.events("tester", "evt.tester.not_run");
            for m in told.filter(|m| m.body["build"] == id) {
                if unrun.is_none() && tests_of_gate(hub, &m.body).await? {
                    unrun = Some(m);
                }
            }
            if let Some(m) = unrun {
                held = Some(later(m).ok_or_else(|| not_run("tests", platform, &m.body, train))?);
                continue;
            }
            return Ok(State::Testing(id));
        }
    }
}

#[derive(Default)]
pub(crate) struct Refusals {
    newest: Option<String>,
    reasons: BTreeMap<String, String>,
}

impl Refusals {
    pub(crate) fn newest(&self) -> Option<(&str, &str)> {
        let id = self.newest.as_deref()?;
        Some((id, self.reasons.get(id)?.as_str()))
    }
}

const BUILD: &str = "doc.builder.build";
const RUN: &str = "doc.tester.run";

/// Whether this record is of the tests that a build starts by itself, or of a repeat of them
/// that the tester made. Nobody asked for either.
pub(crate) fn automatic_release(r: &Value) -> bool {
    r["kind"] == "release"
        && gate_release(r)
        && r["asked"]["event"]["kind"] == "evt.builder.built"
        && r["asked"]["event"]["build"] == r["build"]
        && r["asked"]["request"].is_null()
        && (r["retry_of"].is_null() || r["automatic_retry"] == true)
}

// Older peers can omit purpose. Explicit evidence of a separate ask rules it out.
fn gate_release(r: &Value) -> bool {
    r["purpose"]
        .as_str()
        .is_none_or(|purpose| purpose == "gate")
        && r["notify"].is_null()
        && r["notify_parts"].is_null()
        && r["replaces"].is_null()
}

/// Whether these tests that were not run are those of the gate. A role can have asked for
/// tests of its own on the same build. A peer can tell of a run that has no record here.
async fn tests_of_gate(hub: &dyn Hub, told: &Value) -> Result<bool> {
    let run = told["id"].as_str().unwrap_or_default();
    Ok(match hub.doc_get(&format!("{RUN}.{run}")).await? {
        Some(doc) => doc.value["build"] == told["build"] && automatic_release(&doc.value),
        None => gate_release(told) && matches!(told["kind"].as_str(), None | Some("release")),
    })
}

/// Automatic retries retain the original request and get a new build ID.
pub(crate) fn owns_gate(
    build: &Value,
    repo: &str,
    head: &str,
    base: &str,
    (unit, platform): (&str, &str),
    original: &str,
    request: &str,
) -> bool {
    let asked = &build["asked"]["request"];
    let body = &asked["body"];
    asked["env"]["id"] == request
        && asked["env"]["sender"] == "lander"
        && asked["env"]["kind"] == "req.builder.run"
        && body["repo"] == repo
        && body["head"] == head
        && body["base"] == base
        && body["purpose"] == "gate"
        && body["unit"] == unit
        && body["id"] == original
        && stated(body) == platform
}

/// The body of a gate request. Without a life it is the one of a lander that knew of none.
fn body_of(
    ask: &LandAsk,
    id: &str,
    main: &str,
    (unit, platform): (&str, &str),
    full: bool,
    life: Option<u64>,
) -> Result<Value> {
    let (os, arch) = platform.split_once('-').context("invalid platform")?;
    let arch = if arch == "arm64" { "aarch64" } else { arch };
    let mut body = json!({
        "id":id,
        "repo":ask.repo,
        "head":ask.head,
        "base":main,
        "issue":ask.pr,
        // `false` lets the builder leave out steps by their `paths`.
        "full":full,
        "requester":"lander",
        "purpose":"gate",
        "unit":unit,
        "platform":os,
        "arch":arch
    });
    if let Some(life) = life {
        body["life"] = json!(life);
    }
    Ok(body)
}

/// The life that a recorded gate request names. The outer `None`: it is no life.
fn body_life(body: &Value) -> Option<Option<u64>> {
    match body.get("life") {
        None => Some(None),
        Some(life) => life.as_u64().filter(|n| *n > 0).map(Some),
    }
}

/// Whether this recorded request is a gate of this entry and visit, in whichever life of the
/// task. It never says that a request is the one to send again: that needs the same life.
pub(crate) fn of_entry(
    request: &Value,
    ask: &LandAsk,
    visit_after: impl std::fmt::Display,
) -> bool {
    let id = request["env"]["id"].as_str();
    let life = body_life(&request["body"]);
    id.zip(life)
        .is_some_and(|(id, life)| is_id_of(id, ask, visit_after, life))
}

/// Whether this is the ID of a gate request of this entry, visit and life.
pub(crate) fn is_id_of(
    id: &str,
    ask: &LandAsk,
    visit_after: impl std::fmt::Display,
    life: Option<u64>,
) -> bool {
    id.starts_with(&format!("gate-{}-", ask_tag(ask, visit_after, life)))
}

/// The initial request and every retry use the same route and comparison.
pub(crate) fn builder_request(
    ask: &LandAsk,
    (visit_after, life): (impl std::fmt::Display, Option<u64>),
    main: &str,
    unit: &str,
    platform: &str,
    after: &str,
    full: bool,
) -> Result<Draft> {
    let digest = request_digest(
        (&ask.request, &ask.head),
        main,
        unit,
        platform,
        after,
        &visit_after,
        life,
    );
    let id = build_id_of(ask, &digest);
    let body = body_of(ask, &id, main, (unit, platform), full, life)?;
    let tag = ask_tag(ask, visit_after, life);
    Ok(Draft::new("req.builder.run", body)
        .v(2)
        .id(format!("gate-{tag}-{}", &digest[..24]))
        .about(ask.about()))
}

pub(crate) fn request_digest(
    (request, head): (&str, &str),
    main: &str,
    unit: &str,
    platform: &str,
    after: &str,
    visit_after: impl std::fmt::Display,
    life: Option<u64>,
) -> String {
    let mut key = [
        request,
        head,
        main,
        unit,
        platform,
        after,
        // A head that returns needs work of its own.
        &visit_after.to_string(),
    ]
    .join("\0");
    // Another body needs another ID. Without a life both are as they always were.
    if let Some(life) = life {
        key.push_str(&format!("\0{life}"));
    }
    format!("{:x}", Sha256::digest(key))
}

/// The `YYYYMMDD-HHMMSS` prefix of build IDs for `ask`.
pub(crate) fn ask_stamp(ask: &LandAsk) -> String {
    ask.asked_at.format("%Y%m%d-%H%M%S").to_string()
}

fn build_id_of(ask: &LandAsk, digest: &str) -> String {
    format!("{}-{}", ask_stamp(ask), &digest[..6])
}

/// Stable prefix in `req.builder.run`'s envelope `id` binding every attempt and retry of
/// `(ask.request, visit_after, life)` without changing `env.about`.
pub(crate) fn ask_tag(
    ask: &LandAsk,
    visit_after: impl std::fmt::Display,
    life: Option<u64>,
) -> String {
    request_tag(&ask.request, visit_after, life)
}

pub(crate) fn request_tag(
    request: &str,
    visit_after: impl std::fmt::Display,
    life: Option<u64>,
) -> String {
    let mut key = format!("{request}\0{visit_after}");
    if let Some(life) = life {
        key.push_str(&format!("\0{life}"));
    }
    format!("{:x}", Sha256::digest(key))[..16].to_owned()
}

pub(crate) fn request_visit(after: u64, visit: Option<&str>) -> String {
    visit.map_or_else(
        || after.to_string(),
        |visit| format!("{after}\0visit\0{visit}"),
    )
}

/// Build IDs recorded on the hub with `ask`'s `asked_at` timestamp prefix. This lists the
/// whole bucket: a look at many asks uses [recorded_in].
pub(crate) async fn recorded_for(hub: &dyn Hub, ask: &LandAsk) -> Result<BTreeSet<String>> {
    let stem = format!("{BUILD}.");
    let prefix = format!("{stem}{}-", ask_stamp(ask));
    let keys = hub.doc_keys(&prefix).await?;
    Ok(keys
        .into_iter()
        .filter_map(|key| key.strip_prefix(&stem).map(str::to_owned))
        .collect())
}

/// [recorded_for], from a copy of the build records.
pub(crate) fn recorded_in<T>(builds: &BTreeMap<String, T>, ask: &LandAsk) -> BTreeSet<String> {
    let stem = format!("{BUILD}.");
    let prefix = format!("{stem}{}-", ask_stamp(ask));
    builds
        .range(prefix.clone()..)
        .map(|(key, _)| key)
        .take_while(|key| key.starts_with(&prefix))
        .filter_map(|key| key.strip_prefix(&stem).map(str::to_owned))
        .collect()
}

async fn doc_replaced(hub: &dyn Hub, value: &Value) -> Result<bool> {
    if !value["replaced"].is_null() {
        return Ok(true);
    }
    if let Some(from) = value["reused"]["from"].as_str()
        && let Some(old) = hub.doc_get(&format!("{BUILD}.{from}")).await?
    {
        return Ok(!old.value["replaced"].is_null());
    }
    Ok(false)
}

async fn is_replaced(hub: &dyn Hub, id: &str) -> Result<bool> {
    match hub.doc_get(&format!("{BUILD}.{id}")).await? {
        Some(doc) => doc_replaced(hub, &doc.value).await,
        None => Ok(false),
    }
}

const LEGACY_RETRY_CHAIN: usize = 1024;

/// Find a recorded non-replaced build of `(ask, main, unit, platform)` from a retry request
/// whose earlier attempt was late or refused and left no build record. First matches the
/// recorded request identity (`gate-<ask_tag>-...` in `asked.request.env.id`) with no retry
/// count cap; falls back to the pre-upgrade `gate-<digest>` retry chain for in-flight
/// builds recorded before an upgrade. Those name no life, so they are none of a later one.
async fn find_recorded_retry(
    hub: &dyn Hub,
    recorded_ids: &BTreeSet<String>,
    ask: &LandAsk,
    main: &str,
    (unit, platform): (&str, &str),
    (visit_after, skip): (impl std::fmt::Display, &BTreeSet<String>),
    life: Option<u64>,
) -> Result<Option<(String, Draft)>> {
    if recorded_ids.is_empty() {
        return Ok(None);
    }
    let req_prefix = format!("gate-{}-", ask_tag(ask, &visit_after, life));
    let mut legacy = BTreeMap::new();
    for id in recorded_ids {
        if skip.contains(id) {
            continue;
        }
        let Some(doc) = hub.doc_get(&format!("{BUILD}.{id}")).await? else {
            continue;
        };
        if doc.value["asked"]["event"].is_object() {
            continue;
        }
        if doc.value["purpose"].as_str().is_some_and(|p| p != "gate") {
            continue;
        }
        let req = &doc.value["asked"]["request"];
        let env = &req["env"];
        let body = &req["body"];
        let body_matches = body["id"] == *id
            && body["repo"] == ask.repo
            && body["head"] == ask.head
            && body["base"] == main
            && body["unit"] == unit
            && stated(body) == platform
            && body_life(body) == Some(life)
            && body["purpose"].as_str().is_none_or(|p| p == "gate");
        if let Some(req_id) = env["id"].as_str().filter(|s| s.starts_with(&req_prefix)) {
            if !body_matches || doc_replaced(hub, &doc.value).await? {
                continue;
            }
            let draft = Draft::new("req.builder.run", body.clone())
                .v(2)
                .id(req_id)
                .about(ask.about());
            return Ok(Some((id.clone(), draft)));
        }
        let has_legacy_env_id = env["id"]
            .as_str()
            .is_some_and(|s| s.strip_prefix("gate-").is_some_and(|r| !r.contains('-')));
        let is_legacy_id = env["id"].is_null() || has_legacy_env_id;
        if is_legacy_id
            && (!body.is_object() || body_matches)
            && !doc_replaced(hub, &doc.value).await?
        {
            let verified = req.is_object() && has_legacy_env_id && body.is_object();
            legacy.insert(id.clone(), (doc.value, verified));
        }
    }
    if legacy.is_empty() || life.is_some() {
        return Ok(None);
    }
    // Compatibility fallback for in-flight retries recorded with pre-upgrade `gate-<digest>`.
    let mut after = String::new();
    let mut walked = BTreeSet::new();
    for _ in 0..LEGACY_RETRY_CHAIN {
        let digest = request_digest(
            (&ask.request, &ask.head),
            main,
            unit,
            platform,
            &after,
            &visit_after,
            life,
        );
        let id = build_id_of(ask, &digest);
        if !walked.insert(id.clone()) {
            break;
        }
        if let Some((value, _)) = legacy.get(&id) {
            let req = &value["asked"]["request"];
            let legacy_id = format!("gate-{}", &digest[..24]);
            let env_id = req["env"]["id"].as_str();
            if env_id.is_none_or(|found| found == legacy_id) {
                let body = match req["body"].is_object() {
                    true => req["body"].clone(),
                    false => body_of(ask, &id, main, (unit, platform), unit != REPOSITORY, None)?,
                };
                let draft = Draft::new("req.builder.run", body)
                    .v(2)
                    .id(legacy_id)
                    .about(ask.about());
                return Ok(Some((id, draft)));
            }
        }
        after = id;
    }
    if let Some((id, _)) = legacy.iter().find(|(_, (value, verified))| {
        *verified
            && matches!(
                value["status"].as_str(),
                Some("queued" | "running" | "pass") | None
            )
    }) {
        anyhow::bail!("cannot verify legacy build {id} beyond {LEGACY_RETRY_CHAIN} retries");
    }
    Ok(None)
}

/// Whether the builder already recorded or stated non-replaced work attributable to `ask`'s
/// own gate request (including retries after late or refused replies) for `(unit, platform)`
/// on `main` in this visit (`visit_after`). Used to reconcile accepted gates before
/// ordering after a crash between acceptance and journal persistence.
pub(crate) async fn started_on(
    hub: &dyn Hub,
    (originals, recorded_ids): (&[&Message], &BTreeSet<String>),
    ask: &LandAsk,
    main: &str,
    (unit, platform): (&str, &str),
    (visit_after, timed, visit): (u64, Option<(Time, u64)>, Option<&str>),
    life: Option<u64>,
) -> Result<bool> {
    let (floor, moved) = timed.map_or((visit_after, None), |(at, floor)| (floor, Some(at)));
    let key = request_visit(visit_after, visit);
    let event_for = |id: &str| {
        originals.iter().copied().find(|m| {
            is_service(&m.env.sender, "builder")
                && matches!(
                    m.env.kind.as_str(),
                    "evt.builder.built" | "evt.builder.not_run"
                )
                && m.body["id"] == id
                && m.body["repo"] == ask.repo
                && m.body["head"] == ask.head
                && m.body["unit"] == unit
                && current_visit(m, originals, floor, moved)
        })
    };
    let mut after = String::new();
    let mut seen = BTreeSet::new();
    loop {
        let digest = request_digest(
            (&ask.request, &ask.head),
            main,
            unit,
            platform,
            &after,
            &key,
            life,
        );
        let mut id = build_id_of(ask, &digest);
        if !seen.insert(id.clone()) {
            return Ok(false);
        }
        if event_for(&id).is_none() && !recorded_ids.contains(&id) {
            let found = find_recorded_retry(
                hub,
                recorded_ids,
                ask,
                main,
                (unit, platform),
                (&key, &seen),
                life,
            )
            .await?;
            let Some((retry_id, _)) = found else {
                return Ok(false);
            };
            if !seen.insert(retry_id.clone()) {
                return Ok(false);
            }
            id = retry_id;
        }
        if let Some(m) = event_for(&id) {
            if m.env.kind == "evt.builder.not_run" {
                return Ok(false);
            }
            if is_replaced(hub, &id).await? {
                after = id;
                continue;
            }
            return Ok(m.body["status"] == "pass");
        }
        if is_replaced(hub, &id).await? {
            after = id;
            continue;
        }
        return Ok(true);
    }
}

/// Whether the builder has work of this gate that was asked for in another life of the task.
/// The gate of this life is asked for all the same, and a pass of either counts, but the
/// entry has begun.
pub(crate) async fn begun_in_another_life(
    hub: &dyn Hub,
    recorded_ids: &BTreeSet<String>,
    ask: &LandAsk,
    main: &str,
    (unit, platform): (&str, &str),
    (visit_after, life): (impl std::fmt::Display, Option<u64>),
) -> Result<bool> {
    // An entry never loses its life, so without one there is no other.
    if life.is_none() {
        return Ok(false);
    }
    for id in recorded_ids {
        let Some(doc) = hub.doc_get(&format!("{BUILD}.{id}")).await? else {
            continue;
        };
        let request = &doc.value["asked"]["request"];
        let body = &request["body"];
        let has_work = matches!(
            doc.value["status"].as_str(),
            Some("queued" | "running" | "pass")
        );
        if has_work
            && of_entry(request, ask, &visit_after)
            && body_life(body) != Some(life)
            && body["head"] == ask.head
            && body["base"] == main
            && body["unit"] == unit
            && stated(body) == platform
            && !doc_replaced(hub, &doc.value).await?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) async fn recorded(hub: &dyn Hub, build: &str) -> Result<bool> {
    Ok(hub.doc_get(&format!("{BUILD}.{build}")).await?.is_some())
}

async fn record(hub: &dyn Hub, kind: &str, id: &str) -> Result<Value> {
    let doc = hub.doc_get(&format!("{kind}.{id}")).await?;
    Ok(doc
        .with_context(|| format!("missing work record {id}"))?
        .value)
}

/// The records behind one statement: its own, and that of the work it names
/// as reused.
async fn records(hub: &dyn Hub, kind: &str, id: &str) -> Result<Vec<Value>> {
    let own = record(hub, kind, id).await?;
    let from = own["reused"]["from"].as_str().map(str::to_owned);
    let mut all = vec![own];
    if let Some(from) = from {
        all.push(record(hub, kind, &from).await?);
    }
    Ok(all)
}

fn any_replaced(records: &[Value]) -> bool {
    records.iter().any(|r| !r["replaced"].is_null())
}

pub(crate) async fn build_replaced(hub: &dyn Hub, id: &str) -> Result<bool> {
    Ok(any_replaced(&records(hub, BUILD, id).await?))
}

/// As the judge follows it (builds.rs `verdict_state`): reused tests also
/// rest on the build that they ran on.
pub(crate) async fn run_replaced(hub: &dyn Hub, id: &str) -> Result<bool> {
    let runs = records(hub, RUN, id).await?;
    if any_replaced(&runs) {
        return Ok(true);
    }
    for run in &runs {
        let build = run["build"].as_str().context("a run names no build")?;
        if build_replaced(hub, build).await? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether this ends an ask.
pub(crate) fn is_end(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Unmet>().is_some_and(Unmet::is_end)
}

fn failed(what: &str, platform: &str, id: &str) -> anyhow::Error {
    let why = format!("{platform}: {what} failed: {id}");
    ends(Status::Fails, "build_failed", "BLOCKED", why)
}

fn not_run(what: &str, platform: &str, b: &Value, train: bool) -> anyhow::Error {
    let reason = b["reason"].as_str().unwrap_or("no reason given");
    let id = b["id"].as_str();
    let unmet = match id.filter(|_| train) {
        Some(id) => standing::not_run(format!("{platform}: {id}: {what} not run: {reason}")),
        None => lacks(platform, what, reason),
    };
    match id {
        Some(id) => unmet.lacking(id).into(),
        None => unmet.into(),
    }
}

fn lacks(platform: &str, what: &str, reason: &str) -> Unmet {
    standing::not_run(format!("{platform}: {what} not run: {reason}"))
}

/// The status shows it as missing. The ask ends: a new one asks again.
fn unasked(platform: &str, what: &str, reason: &str) -> anyhow::Error {
    lacks(platform, what, reason).into()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn paths(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_followed_merge_names_each_unit_that_it_touches() {
        for (touched, named) in [
            (&["units/b/x", "units/a/x/y", "docs/a"][..], &["a", "b"][..]),
            (&["docs/a", "kit/src/a.rs", "contracts/a/b"], &[]),
            (&["units/a/x", "kit/Cargo.toml"], &["a"]),
            // The kit's refresh deploys nothing.
            (&["kit/Cargo.lock", "units/a/Cargo.lock"], &[]),
            (&["kit/Cargo.lock", "units/a/Cargo.lock", "docs/a"], &[]),
            (&["kit/src/a.rs", "units/a/Cargo.lock"], &[]),
            (
                &["kit/Cargo.lock", "units/a/Cargo.lock", "units/b/x"],
                &["b"],
            ),
            (&["units/a/Cargo.lock"], &["a"]),
            // A file beside the units, and names that no unit has.
            (&["units/README.md", "units/kit/x", "units/A b/x"], &[]),
        ] {
            assert_eq!(units(&paths(touched)), paths(named), "{touched:?}");
        }
    }

    fn ends_ask(e: &anyhow::Error) -> bool {
        e.downcast_ref::<crate::standing::Unmet>()
            .is_some_and(|unmet| unmet.is_end())
    }

    #[test]
    fn the_owners_rows_choose_the_gate_of_every_path() {
        let row = json!({"verdicts":["linux-x86_64"]});
        let only = json!({"repository":row});
        let units = json!({"tree":row,"cap":row});
        let every = json!({"tree":row,"repository":row});
        let some = json!({"tree":row,"repository":{"verdicts":["linux-x86_64"],
            "paths":["docs/","ci/v3-","README.md","kit/","units/tree/"]}});
        let docs = json!({"repository":{"verdicts":["linux-x86_64"],"paths":["docs/"]}});
        let unit = |rows: &Value, names: &[&str]| unit_of("demo", rows, &paths(names));
        for (rows, names, gate) in [
            (&only, &["src/a"][..], "repository"),
            // It has no units/, so none of these is another gate's.
            (
                &only,
                &["kit/a", "contracts/b", "units/README.md"],
                "repository",
            ),
            (&units, &["units/tree/a", "units/tree/src/b"], "tree"),
            (&some, &["units/tree/a"], "tree"),
            (
                &some,
                &["docs/a", "ci/v3-gate.sh", "README.md"],
                "repository",
            ),
            (&every, &["crates/a", "units/README.md"], "repository"),
            (&docs, &["docs/a"], "repository"),
        ] {
            assert_eq!(unit(rows, names).unwrap(), gate, "{names:?}");
        }
        for (rows, names, why) in [
            (
                &units,
                &["units/tree/a", "units/cap/b"][..],
                "crosses units",
            ),
            (&some, &["units/tree/a", "docs/b"], "crosses units"),
            (
                &units,
                &["units/tree/a", "contracts/b"],
                "no gate yet for contracts/",
            ),
            (&every, &["contracts/b"], "no gate yet for contracts/"),
            // Whatever the row lists.
            (&some, &["kit/src/lib.rs"], "no gate yet for kit/"),
            (&some, &["crates/gh/a"], "no gate covers crates/gh/a"),
            (
                &some,
                &["docs/a", "ci/main.sh"],
                "no gate covers ci/main.sh",
            ),
            (
                &units,
                &["units/README.md"],
                "no gate covers units/README.md",
            ),
            (&docs, &["src/a"], "no gate covers src/a"),
            (&every, &["units/repository/a"], "reserved name"),
            (&every, &["units/kit/a"], "reserved name"),
        ] {
            let e = unit(rows, names).unwrap_err();
            assert!(e.to_string().contains(why), "{names:?}: {e}");
            assert!(ends_ask(&e), "{names:?}");
        }
        let e = unit(&units, &[]).unwrap_err();
        assert!(e.to_string().contains("touches no path"), "{e}");
        // Whether it has a gate is for its list to say (`required::packs_nothing`).
        assert_eq!(unit(&units, &["units/release/a"]).unwrap(), RELEASE);
        // The owner can still set them, so the ask waits.
        for none in [Value::Null, json!({})] {
            let e = unit(&none, &["src/a"]).unwrap_err();
            assert!(e.to_string().contains("set github.gate.demo.units."), "{e}");
            assert!(!ends_ask(&e));
        }
    }

    #[test]
    fn the_kit_and_the_contracts_have_a_gate_only_by_a_row_of_their_own() {
        let row = json!({"verdicts":["linux-x86_64"]});
        let rows = json!({"tree":row,"cap":row,"kit":row,"contracts":row,"repository":row});
        let unit = |names: &[&str]| unit_of("demo", &rows, &paths(names));
        for (names, target) in [
            (&["kit/src/a"][..], "kit"),
            (&["kit/Cargo.toml", "kit/src/a"], "kit"),
            (&["kit/Cargo.lock", "units/tree/Cargo.lock"], "kit"),
            (
                &[
                    "kit/Cargo.toml",
                    "units/cap/Cargo.lock",
                    "units/tree/Cargo.lock",
                ],
                "kit",
            ),
            (&["contracts/a/b.json"], "contracts"),
            // Without the kit it is that unit's own change.
            (&["units/tree/Cargo.lock"], "tree"),
        ] {
            assert_eq!(unit(names).unwrap(), target, "{names:?}");
        }
        for names in [
            &["kit/src/a", "units/tree/Cargo.lock"][..],
            &["kit/Cargo.toml", "kit/src/a", "units/tree/Cargo.lock"],
            &["kit/Cargo.toml", "units/tree/Cargo.toml"],
            &["kit/Cargo.toml", "units/tree/sub/Cargo.lock"],
            &["units/cap/Cargo.lock", "units/tree/Cargo.lock"],
            &["kit/src/a", "contracts/a"],
            &["contracts/a", "units/tree/src/a"],
            &["contracts/a", "docs/a"],
        ] {
            let e = unit(names).unwrap_err();
            assert!(e.to_string().contains("crosses units"), "{names:?}: {e}");
            assert!(ends_ask(&e), "{names:?}");
        }
        let e = unit(&["kit/Cargo.lock", "units/kit/Cargo.lock"]).unwrap_err();
        assert!(e.to_string().contains("reserved name"), "{e}");
        assert_eq!(
            scope(KIT, &rows),
            ["kit/", "units/cap/Cargo.lock", "units/tree/Cargo.lock"]
        );
        assert_eq!(scope(CONTRACTS, &rows), ["contracts/"]);
        assert_eq!(scope("tree", &rows), ["units/tree/"]);
        assert_eq!(scope(REPOSITORY, &rows), [crate::tier::WHOLE]);
    }

    #[test]
    fn the_kit_and_the_contracts_are_tested_by_the_plan_of_main() {
        let staged = Staged {
            pr: 34,
            main: "b".repeat(40),
            head: "a".repeat(40),
            tree: "c".repeat(40),
            merge: "d".repeat(40),
        };
        for (unit, at, path) in [
            (
                "kit",
                &staged.main,
                "units/builder/plans/demo/kit/tests.toml",
            ),
            (
                "contracts",
                &staged.main,
                "units/builder/plans/demo/contracts/tests.toml",
            ),
            ("tree", &staged.merge, "units/tree/tests.toml"),
            ("repository", &staged.merge, "tests.toml"),
        ] {
            assert_eq!(tests_file("demo", unit, &staged), format!("{at}:{path}"));
        }
    }

    /// The row that hgl-ai#3591 proposes to the owner for hgl-ai (units/README.md).
    /// `.cargo/` and `clippy.toml` reach the build of every unit, and the gate
    /// `repository` builds none. It cannot run the proof of `ci/v3-*` either.
    #[test]
    fn the_row_proposed_for_hgl_ai_refuses_what_reaches_every_unit() {
        let rows = json!({"lander":{"verdicts":["linux-x86_64"]},
            "repository":{"verdicts":["linux-x86_64"],"paths":["integration/",
                "design/","docs/","units/README.md","README.md","AGENTS.md"]}});
        let unit = |names: &[&str]| unit_of("hgl-ai", &rows, &paths(names));
        let covered = [
            "integration/landing/run.sh",
            "design/v3/README.md",
            "docs/build.md",
            "units/README.md",
            "README.md",
            "AGENTS.md",
            // An entry is a prefix, also one that names a file.
            "README.md.old",
        ];
        assert_eq!(unit(&covered).unwrap(), REPOSITORY);
        for path in [
            ".cargo/config.toml",
            "clippy.toml",
            "crates/gh/src/lib.rs",
            "recipes/hgl-ai.toml",
            "packaging/memcap",
            "Cargo.toml",
            "Cargo.lock",
            "ci/release-plan.sh",
            "ci/v3-gate.sh",
            "recipe.toml",
            "tests.toml",
            "docs.md",
            "crates/README.md",
        ] {
            // Alone, and beside a path that the row covers.
            for names in [&[path][..], &["docs/build.md", path]] {
                let e = unit(names).unwrap_err();
                assert_eq!(e.to_string(), format!("no gate covers {path}"));
                assert!(ends_ask(&e), "{names:?}");
            }
        }
    }

    #[test]
    fn an_empty_prefix_covers_nothing() {
        let rows = json!({"tree":{"verdicts":["linux-x86_64"]},
            "repository":{"verdicts":["linux-x86_64"],"paths":[""]}});
        let e = unit_of("demo", &rows, &paths(&["crates/a"])).unwrap_err();
        assert!(e.to_string().contains("no gate covers crates/a"), "{e}");
    }

    #[test]
    fn a_request_is_the_same_after_a_restart_and_new_for_other_work() -> Result<()> {
        let ask = LandAsk {
            repo: "demo".into(),
            pr: 34,
            issue: Some(12),
            head: "a".repeat(40),
            asked_at: Time::UNIX_EPOCH,
            request: "land-1".into(),
            revision: 1,
            under_way: false,
        };
        let staged = |main: &str| Staged {
            pr: 34,
            main: main.repeat(40),
            head: ask.head.clone(),
            tree: "c".repeat(40),
            merge: "d".repeat(40),
        };
        let gate_in = |visit: u64, main: &str, platform: &str, after: &str| {
            Gate {
                ask: &ask,
                life: None,
                staged: &staged(main),
                unit: "tree",
                test_recipe: 1,
                change: None,
                originals: &[],
                after: visit,
                visit: None,
                moved: None,
                asked: &Asked::new(),
                past: None,
                recorded: None,
            }
            .request(&staged(main).main, platform, after, false)
            .unwrap()
        };
        let gate = |main: &str, platform: &str, after: &str| gate_in(3, main, platform, after);
        let first = gate("b", "macos-arm64", "");
        assert!(crate::schema::accepts("req.builder.run.v2", &first.body));
        assert_eq!(first.body["arch"], "aarch64");
        // No path leaves out a step of a unit.
        assert_eq!(first.body["full"], true);
        assert_eq!(first.about.as_ref().unwrap().issue, Some(12));
        let again = gate("b", "macos-arm64", "");
        assert_eq!((&again.id, &again.body), (&first.id, &first.body));
        for other in [
            gate("e", "macos-arm64", ""),
            gate("b", "linux-x86_64", ""),
            gate("b", "macos-arm64", "19700101-000000-aaaaaa"),
            gate_in(9, "b", "macos-arm64", ""),
        ] {
            assert_ne!(other.id, first.id);
            assert_ne!(other.body["id"], first.body["id"]);
        }
        Ok(())
    }

    #[test]
    fn a_build_from_before_the_visit_is_named() -> Result<()> {
        let ask: LandAsk = serde_json::from_value(json!({"repo":"demo","pr":34,"issue":12,
            "head":"a".repeat(40),"asked_at":"20261218T000000Z","request":"land-1",
            "revision":1}))?;
        let staged = Staged {
            pr: 34,
            main: "b".repeat(40),
            head: ask.head.clone(),
            tree: "c".repeat(40),
            merge: "d".repeat(40),
        };
        let mut built = Message::decode(
            include_bytes!("../../../contracts/builder/evt.builder.built.v2.examples/ok/gate.json"),
            hgl_ai_kit::Place::new("EVT", 7),
        )
        .map_err(anyhow::Error::msg)?;
        let platform = stated(&built.body);
        built.env.sender = "builder".into();
        built.body["repo"] = json!("demo");
        built.body["head"] = json!(ask.head);
        built.body["base_sha"] = json!(staged.main);
        built.body["unit"] = json!("tree");
        let named = |built: &Message, after: u64| {
            let originals = [built];
            let gate = Gate {
                ask: &ask,
                life: None,
                staged: &staged,
                unit: "tree",
                test_recipe: 1,
                change: None,
                originals: &originals,
                after,
                visit: None,
                moved: None,
                asked: &Asked::new(),
                past: None,
                recorded: None,
            };
            gate.earlier(&platform)
        };
        let id = built.body["id"].as_str().unwrap();
        let why = named(&built, 7).unwrap();
        assert!(why.contains(id) && why.contains("after EVT 7"), "{why}");
        assert_eq!(named(&built, 6), None);
        built.env.sender = "builder.build-a".into();
        assert_eq!(named(&built, 7).as_ref(), Some(&why));
        built.env.sender = "tester.build-a".into();
        assert_eq!(named(&built, 7), None);
        built.env.sender = "builder.build-a".into();
        built.body["base_sha"] = json!("e".repeat(40));
        assert_eq!(named(&built, 7), None);
        Ok(())
    }

    /// hgl-ai#3325: the hub keeps the first answer to an id for a day.
    #[tokio::test]
    async fn a_request_that_the_builder_did_not_take_is_sent_under_another_id() -> Result<()> {
        use futures::StreamExt;
        use hgl_ai_kit::{Answer, Reply, State as Said};

        let (memory, clock) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        memory.unit("builder", "builder", true);
        memory.only("req.builder.run", &["lander"]);
        let hub = memory.connect("lander");
        let ask: LandAsk = serde_json::from_value(json!({"repo":"demo","pr":34,"issue":12,
            "head":"a".repeat(40),"asked_at":"20261218T000000Z","request":"land-1",
            "revision":1}))?;
        let staged = Staged {
            pr: 34,
            main: "b".repeat(40),
            head: ask.head.clone(),
            tree: "c".repeat(40),
            merge: "d".repeat(40),
        };
        let state = async |asked: &Asked| {
            let gate = Gate {
                ask: &ask,
                life: None,
                staged: &staged,
                unit: "tree",
                test_recipe: 1,
                change: None,
                originals: &[],
                after: 0,
                visit: None,
                moved: None,
                asked,
                past: None,
                recorded: None,
            };
            gate.state(&hub, "linux-x86_64").await
        };
        let mut asked = Asked::new();
        // However often it is late. One refusal is not the last word.
        for late in [true, false, true, false] {
            let again = hub.clock().now() + chrono::Duration::seconds(30);
            let why = "hub unreachable".to_owned();
            let told = match late {
                true => Told::Late { again },
                false => Told::Refused { why, again },
            };
            let State::Open(request) = state(&asked).await? else {
                panic!("no request after {asked:?}");
            };
            let id = request.id.clone().unwrap();
            assert_eq!(asked.insert(id, ("land-1".into(), told)), None);
            if asked.len() < 4 {
                clock.advance(chrono::Duration::seconds(29));
                assert!(matches!(state(&asked).await?, State::Held(_)));
                clock.advance(chrono::Duration::seconds(1));
            }
        }
        let e = state(&asked).await.err().unwrap();
        assert!(e.to_string().contains("not run: hub unreachable"), "{e}");
        assert!(ends_ask(&e));
        let State::Open(request) = state(&Asked::new()).await? else {
            panic!("no request");
        };
        let id = request.id.clone().unwrap();
        let taken = Asked::from([(id, ("land-1".into(), Told::Accepted))]);
        let State::Building(id) = state(&taken).await? else {
            panic!("not under way");
        };
        assert_eq!(request.body["id"], json!(id));

        let (env, body) = (*request).clone().stamp("lander", hub.clock().as_ref());
        let mut row = body.clone();
        row["asked"] = json!({"request":{"env":env,"body":body}});
        row["host"] = json!("build-a");
        row["status"] = json!("queued");
        let key = format!("{BUILD}.{id}");
        let revision = memory
            .connect("builder.build-a")
            .doc_create(&key, row.clone())
            .await?;
        row["host"] = json!("build-b");
        row["moved"] = json!([{"from":"build-a","at":"20261218T000100Z"}]);
        let replacement = memory.connect("builder.build-b");
        let revision = replacement.doc_update(&key, row.clone(), revision).await?;

        // A restarted reader has no remembered acceptance to fall back on.
        let State::Unheard(recovered) = state(&Asked::new()).await? else {
            panic!("the restarted gate did not recover the accepted build");
        };
        assert_eq!(recovered.id, request.id);
        assert_eq!(recovered.body, request.body);

        let mut requests = replacement.requests("builder").await?;
        let accept = async {
            let delivery = requests.next().await.context("missing replay")??;
            let replay = delivery
                .message
                .as_ref()
                .map_err(|bad| anyhow::anyhow!("invalid replay: {}", bad.reason))?;
            assert_eq!(Some(&replay.env.id), request.id.as_ref());
            assert_eq!(replay.body, request.body);
            let mut reply = Reply::accepted();
            reply.value = Some(json!({"id":replay.body["id"]}));
            replacement
                .answer(replay, reply.body(&replay.env.id))
                .await?;
            delivery.ack().await?;
            Ok::<_, anyhow::Error>(())
        };
        let until = hub.clock().now() + chrono::Duration::seconds(30);
        let (answer, ()) = tokio::try_join!(
            async {
                hub.request(*recovered, until)
                    .await
                    .map_err(anyhow::Error::from)
            },
            accept
        )?;
        let Answer::Reply(reply) = answer else {
            panic!("the replacement did not answer the replay");
        };
        assert_eq!(reply.env.sender, "builder.build-b");
        let (of, reply) = Reply::of(&reply.body).context("invalid replay reply")?;
        assert_eq!(Some(of.as_str()), request.id.as_deref());
        assert_eq!(reply.state, Said::Accepted);
        assert_eq!(reply.value, Some(json!({"id":id})));
        let accepted = Asked::from([(of, (ask.request.clone(), Told::Accepted))]);
        assert!(matches!(state(&accepted).await?, State::Building(work) if work == id));

        row["status"] = json!("pass");
        replacement.doc_update(&key, row.clone(), revision).await?;
        let sent = replacement
            .publish(Draft::new("evt.builder.built", row).about(ask.about()))
            .await?;
        let built = hub
            .read_at(&sent.place)
            .await?
            .context("missing completion")?;
        let gate = Gate {
            ask: &ask,
            life: None,
            staged: &staged,
            unit: "tree",
            test_recipe: 1,
            change: None,
            originals: &[&built],
            after: 0,
            visit: None,
            moved: None,
            asked: &accepted,
            past: None,
            recorded: None,
        };
        assert!(
            matches!(gate.state(&hub, "linux-x86_64").await?, State::Testing(work) if work == id)
        );

        let ids = recorded_for(&hub, &ask).await?;
        let known = (&[][..], &ids);
        let pair = ("tree", "linux-x86_64");
        assert!(started_on(&hub, known, &ask, &staged.main, pair, (0, None, None), None).await?);
        let moved_main = "e".repeat(40);
        assert!(!started_on(&hub, known, &ask, &moved_main, pair, (0, None, None), None).await?);
        let newer_head = LandAsk {
            head: "f".repeat(40),
            ..ask.clone()
        };
        assert!(
            !started_on(
                &hub,
                known,
                &newer_head,
                &staged.main,
                pair,
                (0, None, None),
                None
            )
            .await?
        );
        Ok(())
    }

    pub(crate) fn staged_ask() -> Result<(LandAsk, Staged)> {
        let ask: LandAsk = serde_json::from_value(json!({"repo":"demo","pr":34,"issue":12,
            "head":"a".repeat(40),"asked_at":"20261218T000000Z","request":"land-1",
            "revision":1}))?;
        let staged = Staged {
            pr: 34,
            main: "b".repeat(40),
            head: ask.head.clone(),
            tree: "c".repeat(40),
            merge: "d".repeat(40),
        };
        Ok((ask, staged))
    }

    pub(crate) fn empty_tree_gate<'a>(
        ask: &'a LandAsk,
        staged: &'a Staged,
        asked: &'a Asked,
    ) -> Gate<'a> {
        Gate {
            ask,
            life: None,
            staged,
            unit: "tree",
            test_recipe: 1,
            change: None,
            originals: &[],
            after: 0,
            visit: None,
            moved: None,
            asked,
            past: None,
            recorded: None,
        }
    }

    #[tokio::test]
    async fn a_pending_gate_gets_new_work_after_an_unannounced_return() -> Result<()> {
        let (ask, staged) = staged_ask()?;
        let (memory, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        memory.unit("builder", "builder", false);
        let (hub, builder) = (memory.connect("lander"), memory.connect("builder"));
        let platform = "linux-x86_64";
        let moved = Time::from_timestamp(5, 0).unwrap();
        let returned = Time::from_timestamp(7, 0).unwrap();
        let empty = Asked::new();
        let first = Gate {
            visit: Some("first"),
            moved: Some((moved, 0)),
            ..empty_tree_gate(&ask, &staged, &empty)
        };
        let State::Open(old) = first.state(&hub, platform).await? else {
            panic!("the first visit did not request work");
        };
        let old_id = old.body["id"].as_str().unwrap().to_owned();
        let accepted = Asked::from([(
            old.id.clone().unwrap(),
            (ask.request.clone(), Told::Accepted),
        )]);
        let (env, body) = (*old).clone().stamp("lander", hub.clock().as_ref());
        let mut record = body.clone();
        record["host"] = json!("build-a");
        record["status"] = json!("pass");
        record["asked"] = json!({"request":{"env":env,"body":body}});
        builder
            .doc_create(&format!("doc.builder.build.{old_id}"), record.clone())
            .await?;
        record["base_sha"] = json!(staged.main);
        let (env, body) = Draft::new("evt.builder.built", record)
            .v(2)
            .stamp("builder", hub.clock().as_ref());
        let built = Message {
            env,
            body,
            place: hgl_ai_kit::Place::new("EVT", 11),
        };
        let ids = BTreeSet::from([old_id.clone()]);
        let originals = [&built];
        for asked in [&accepted, &empty] {
            let gate = Gate {
                after: first.after,
                visit: Some("return"),
                moved: Some((returned, 0)),
                originals: &originals,
                recorded: Some(&ids),
                ..empty_tree_gate(&ask, &staged, asked)
            };
            let State::Open(fresh) = gate.state(&hub, platform).await? else {
                panic!("the old request held the returning visit");
            };
            assert_ne!(fresh.id, old.id);
            assert_ne!(fresh.body["id"], old_id);
            assert!(gate.earlier(platform).unwrap().contains("hub storage time"));
        }
        assert!(
            !started_on(
                &hub,
                (&originals, &ids),
                &ask,
                &staged.main,
                ("tree", platform),
                (first.after, Some((returned, 0)), Some("return")),
                None,
            )
            .await?
        );
        Ok(())
    }

    /// hgl-ai#5194. Without a life each ID stays as a lander before this one made it.
    #[tokio::test]
    async fn each_life_has_its_own_requests_and_none_answers_for_another() -> Result<()> {
        let (ask, staged) = staged_ask()?;
        let (memory, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        memory.unit("builder", "builder", false);
        let (hub, builder) = (memory.connect("lander"), memory.connect("builder"));
        let (asked, platform) = (Asked::new(), "linux-x86_64");
        let gate = |life: Option<u64>| Gate {
            life,
            ..empty_tree_gate(&ask, &staged, &asked)
        };
        let request = |life| gate(life).request(&staged.main, platform, "", false);
        let first = request(None)?;
        assert_eq!(
            first.id.as_deref(),
            Some("gate-f4efecd6a2d9caac-d797428312eadc250f30329e")
        );
        assert_eq!(first.body["id"], "20261218-000000-d79742");
        assert!(first.body.get("life").is_none());
        let (old, new) = (request(Some(42))?, request(Some(57))?);
        for (draft, life) in [(&old, 42), (&new, 57)] {
            assert!(crate::schema::accepts("req.builder.run.v2", &draft.body));
            assert_eq!(draft.body["life"], life);
        }
        let ids = [&first, &old, &new].map(|d| (d.id.clone(), d.body["id"].to_string()));
        for (a, b) in [(0, 1), (0, 2), (1, 2)] {
            assert_ne!(ids[a].0, ids[b].0);
            assert_ne!(ids[a].1, ids[b].1);
        }

        // 42 runs when 57 joins. A restarted lander finds each only under its own life.
        let (env, body) = old.clone().stamp("lander", hub.clock().as_ref());
        let id = body["id"].as_str().unwrap().to_owned();
        let mut row = body.clone();
        row["status"] = json!("running");
        row["asked"] = json!({"request":{"env":env,"body":body}});
        builder
            .doc_create(&format!("{BUILD}.{id}"), row.clone())
            .await?;
        let recorded = recorded_for(&hub, &ask).await?;
        let known = (&[][..], &recorded);
        let pair = ("tree", platform);
        for (life, runs) in [(None, false), (Some(42), true), (Some(57), false)] {
            assert_eq!(
                started_on(&hub, known, &ask, &staged.main, pair, (0, None, None), life).await?,
                runs,
                "{life:?}"
            );
            let mut gate = gate(life);
            gate.recorded = Some(&recorded);
            match gate.state(&hub, platform).await? {
                State::Unheard(again) => {
                    assert!(runs, "{life:?}");
                    assert_eq!((&again.id, &again.body), (&old.id, &old.body));
                }
                State::Open(_) => assert!(!runs, "{life:?}"),
                _ => panic!("{life:?}"),
            }
        }
        let mut later = gate(Some(57));
        later.recorded = Some(&recorded);
        assert!(later.begun_in_another_life(&hub, platform).await?);
        assert!(!later.begun_in_another_life(&hub, "macos-arm64").await?);
        later.after = 9;
        assert!(!later.begun_in_another_life(&hub, platform).await?);

        // The end of the older one ends no gate of the later life.
        row["reason"] = json!("removed");
        let sent = builder
            .publish(Draft::new("evt.builder.not_run", row))
            .await?;
        let event = hub.read_at(&sent.place).await?.unwrap();
        let originals = [&event];
        for (life, over) in [(Some(42), true), (Some(57), false)] {
            let mut gate = gate(life);
            gate.originals = &originals;
            let state = gate.state(&hub, platform).await;
            assert_eq!(state.is_err_and(|e| ends_ask(&e)), over, "{life:?}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_peer_can_report_not_run_for_an_absent_host() -> Result<()> {
        let (ask, staged) = staged_ask()?;
        for what in ["build", "tests"] {
            let (memory, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
            for unit in ["builder", "tester"] {
                memory.unit(unit, unit, true);
            }
            let hub = memory.connect("lander");
            let asked = Asked::new();
            let mut gate = empty_tree_gate(&ask, &staged, &asked);
            let platform = "linux-x86_64";
            let mut build = gate.request(&staged.main, platform, "", false)?.body;
            let id = build["id"].as_str().unwrap().to_owned();
            build["host"] = json!("build-a");
            let builder = memory.connect("builder.build-a");
            if what == "build" {
                build["status"] = json!("not-run");
                build["reason"] = json!("host fault");
            } else {
                build["status"] = json!("pass");
            }
            builder
                .doc_create(&format!("{BUILD}.{id}"), build.clone())
                .await?;
            let mut events = Vec::new();
            let (peer, kind, row) = if what == "build" {
                ("builder.build-b", "evt.builder.not_run", build)
            } else {
                let sent = builder
                    .publish(Draft::new("evt.builder.built", build))
                    .await?;
                events.push(hub.read_at(&sent.place).await?.unwrap());
                let run = "20261218-000000-cccccc";
                let row = json!({"id":run,"build":id,"host":"test-a","kind":"release",
                    "asked":{"event":{"kind":"evt.builder.built","build":id}},
                    "status":"not-run","reason":"host fault"});
                memory
                    .connect("tester.test-b")
                    .doc_create(&format!("{RUN}.{run}"), row.clone())
                    .await?;
                ("tester.test-b", "evt.tester.not_run", row)
            };
            let sent = memory.connect(peer).publish(Draft::new(kind, row)).await?;
            events.push(hub.read_at(&sent.place).await?.unwrap());
            let originals = events.iter().collect::<Vec<_>>();
            gate.originals = &originals;
            let error = gate.state(&hub, platform).await.err().unwrap();
            assert!(ends_ask(&error));
            assert!(
                error
                    .to_string()
                    .contains(&format!("{what} not run: host fault"))
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn reused_work_falls_with_the_work_it_came_from() -> Result<()> {
        const ORIGIN: &str = "20261218-000000-aaaaaa";
        const PRIOR: &str = "20261218-000000-bbbbbb";
        let cases = [("", false), ("build", true), ("run", true), ("prior", true)];
        for (hosts, (gone, falls)) in [false, true]
            .into_iter()
            .flat_map(|h| cases.map(|c| (h, c)))
        {
            let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
            let of = |who: &str| match (hosts, who) {
                (false, _) => who.to_owned(),
                (true, "builder") => "builder.build-a".to_owned(),
                (true, _) => format!("{who}.test-a"),
            };
            for unit in ["builder", "tester"] {
                hub.unit(unit, unit, hosts);
            }
            let (ask, staged) = staged_ask()?;
            let asked = Asked::new();
            let mut gate = empty_tree_gate(&ask, &staged, &asked);
            let State::Open(first) = gate.state(&hub.connect("lander"), "linux-x86_64").await?
            else {
                panic!("no request");
            };
            let id = first.body["id"].as_str().unwrap();
            let run = "20261218-000000-cccccc";
            let maker = "20261218-000000-dddddd";
            let replaced = |name: &str| {
                if gone == name {
                    json!("x")
                } else {
                    Value::Null
                }
            };
            for (who, kind, id, value) in [
                ("builder", "build", id, json!({"reused":{"from":ORIGIN}})),
                (
                    "builder",
                    "build",
                    ORIGIN,
                    json!({"replaced":replaced("build")}),
                ),
                (
                    "builder",
                    "build",
                    PRIOR,
                    json!({"replaced":replaced("prior")}),
                ),
                (
                    "tester",
                    "run",
                    run,
                    json!({"build":id,"reused":{"from":maker}}),
                ),
                (
                    "tester",
                    "run",
                    maker,
                    json!({"build":PRIOR,"replaced":replaced("run")}),
                ),
            ] {
                let name = format!("doc.{who}.{kind}.{id}");
                hub.connect(&of(who)).doc_create(&name, value).await?;
            }
            let event = async |who: &str, kind: &str, body| {
                let from = hub.connect(&of(who));
                let place = from.publish(Draft::new(kind, body)).await?.place;
                Ok::<_, anyhow::Error>(from.read_at(&place).await?.unwrap())
            };
            let built = json!({"id":id,"platform":"linux","arch":"x86_64","status":"pass"});
            let built = event("builder", "evt.builder.built", built).await?;
            let verdict = json!({"id":run,"build":id,"word":"pass"});
            let verdict = event("tester", "evt.tester.verdict", verdict).await?;
            let originals = [&built, &verdict];
            gate.originals = &originals;
            match gate.state(&hub.connect("lander"), "linux-x86_64").await {
                Ok(State::Open(next)) => {
                    assert!(falls, "{gone}");
                    assert_ne!(next.body["id"], first.body["id"]);
                    assert_ne!(next.id, first.id);
                }
                Err(e) => assert!(!falls && e.to_string().contains("does not prove"), "{e}"),
                Ok(_) => panic!("{gone}: no new request"),
            }
        }
        Ok(())
    }

    /// hgl-ai#5194: the first request of life 57 came too late, and the builder recorded its
    /// retry. A restarted lander knows neither reply, and replays the retry by its record.
    #[tokio::test]
    async fn a_restart_replays_the_recorded_retry_of_the_same_life() -> Result<()> {
        let (ask, staged) = staged_ask()?;
        let (memory, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        memory.unit("builder", "builder", false);
        let (hub, builder) = (memory.connect("lander"), memory.connect("builder"));
        let platform = "linux-x86_64";
        let gate = |life, asked, recorded| Gate {
            life,
            recorded,
            ..empty_tree_gate(&ask, &staged, asked)
        };
        let none = Asked::new();
        let first = gate(Some(57), &none, None).request(&staged.main, platform, "", false)?;
        let again = hub.clock().now();
        let late = (ask.request.clone(), Told::Late { again });
        let late = Asked::from([(first.id.clone().unwrap(), late)]);
        let State::Open(retry) = gate(Some(57), &late, None).state(&hub, platform).await? else {
            panic!("no retry of a late request");
        };
        assert_ne!(retry.id, first.id);
        assert_eq!(retry.body["life"], 57);
        let (env, body) = retry.clone().stamp("lander", hub.clock().as_ref());
        let mut row = body.clone();
        row["status"] = json!("running");
        row["asked"] = json!({"request":{"env":env,"body":body}});
        let key = format!("{BUILD}.{}", row["id"].as_str().unwrap());
        builder.doc_create(&key, row).await?;

        let recorded = recorded_for(&hub, &ask).await?;
        for life in [Some(57), Some(42), None] {
            match gate(life, &none, Some(&recorded))
                .state(&hub, platform)
                .await?
            {
                State::Unheard(replay) => {
                    assert_eq!(life, Some(57));
                    assert_eq!((&replay.id, &replay.body), (&retry.id, &retry.body));
                }
                State::Open(fresh) => {
                    assert_ne!(life, Some(57));
                    assert_ne!(fresh.id, retry.id);
                }
                _ => panic!("{life:?}"),
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn legacy_retry_beyond_chain_errors_instead_of_treating_gate_fresh() -> Result<()> {
        let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        hub.unit("builder", "builder", false);
        let ask: LandAsk = serde_json::from_value(json!({
            "repo":"demo","pr":34,"issue":12,
            "head":"a".repeat(40),"asked_at":"20261218T000000Z","request":"land-1",
            "revision":1
        }))?;
        let main = "b".repeat(40);
        let staged = Staged {
            pr: 34,
            main: main.clone(),
            head: ask.head.clone(),
            tree: "c".repeat(40),
            merge: "d".repeat(40),
        };
        let mut after = String::new();
        let mut digest = String::new();
        for _ in 0..=LEGACY_RETRY_CHAIN {
            digest = request_digest(
                (&ask.request, &ask.head),
                &main,
                "contracts",
                "linux-x86_64",
                &after,
                0,
                None,
            );
            after = build_id_of(&ask, &digest);
        }
        let build_id = after;
        let legacy_env_id = format!("gate-{}", &digest[..24]);
        let key = format!("{BUILD}.{build_id}");
        let builder = hub.connect("builder");
        let lander = hub.connect("lander");
        let pair = ("contracts", "linux-x86_64");
        let asked = Asked::new();

        // Same-second event-triggered artifact builds in another repo do not trigger
        // legacy retry exhaustion.
        for (art_id, status) in [
            ("20261218-000000-000001", "pass"),
            ("20261218-000000-000002", "queued"),
        ] {
            let art = json!({
                "id": art_id,
                "status": status,
                "purpose": "artifact",
                "asked": {
                    "event": {
                        "kind": "evt.lander.landed",
                        "id": format!("landed-{art_id}"),
                        "body": {
                            "id": art_id,
                            "repo": "other",
                            "head": "e".repeat(40),
                            "unit": "builder",
                            "purpose": "artifact",
                            "platform": "linux",
                            "arch": "x86_64"
                        }
                    }
                }
            });
            builder
                .doc_create(&format!("{BUILD}.{art_id}"), art)
                .await?;
        }
        let recorded = recorded_for(&lander, &ask).await?;
        assert!(recorded.contains("20261218-000000-000001"));
        assert!(recorded.contains("20261218-000000-000002"));
        let known = (&[][..], &recorded);
        assert!(!started_on(&lander, known, &ask, &main, pair, (0, None, None), None).await?);
        let gate = Gate {
            ask: &ask,
            life: None,
            staged: &staged,
            unit: "contracts",
            test_recipe: 1,
            change: None,
            originals: &[],
            after: 0,
            visit: None,
            moved: None,
            asked: &asked,
            past: None,
            recorded: Some(&recorded),
        };
        let state = gate.state(&lander, "linux-x86_64").await?;
        assert!(matches!(state, State::Open(_)));

        let doc = |status: &str| {
            json!({
                "id": build_id,
                "status": status,
                "purpose": "gate",
                "asked": {
                    "request": {
                        "env": {"id": legacy_env_id},
                        "body": {
                            "id": build_id,
                            "repo": ask.repo,
                            "head": ask.head,
                            "base": main,
                            "unit": "contracts",
                            "purpose": "gate",
                            "platform": "linux",
                            "arch": "x86_64"
                        }
                    }
                }
            })
        };
        let rev = builder.doc_create(&key, doc("queued")).await?;
        let recorded = recorded_for(&lander, &ask).await?;
        assert!(recorded.contains(&build_id));

        let gate = Gate {
            ask: &ask,
            life: None,
            staged: &staged,
            unit: "contracts",
            test_recipe: 1,
            change: None,
            originals: &[],
            after: 0,
            visit: None,
            moved: None,
            asked: &asked,
            past: None,
            recorded: Some(&recorded),
        };
        let e = gate.state(&lander, "linux-x86_64").await.err().unwrap();
        assert!(e.to_string().contains("cannot verify legacy"), "{e}");
        let known = (&[][..], &recorded);
        let e = started_on(&lander, known, &ask, &main, pair, (0, None, None), None)
            .await
            .unwrap_err();
        assert!(e.to_string().contains("cannot verify legacy"), "{e}");

        // A failed legacy build beyond the chain cutoff does not block a fresh gate.
        builder.doc_update(&key, doc("fail"), rev).await?;
        assert!(!started_on(&lander, known, &ask, &main, pair, (0, None, None), None).await?);
        let state = gate.state(&lander, "linux-x86_64").await?;
        assert!(matches!(state, State::Open(_)));
        Ok(())
    }
}
