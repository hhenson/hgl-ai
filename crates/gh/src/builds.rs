//! Gate builds (docs/build.md BUILD-15): where a repository names local build verdicts,
//! `gh land`, `gh merge-if-clean`, `gh train` and `build gate` ask a builder of each verdict's platform
//! to build the head merged onto the `main` the gate saw, under the current recipe, and
//! read the verdict the builder writes in the key of exactly that (head, `main`, recipe
//! revision): `HGL_VERDICTS/verdict.<repo>.<pr>.<name>.<pair>` (docs/protocol.md §8). A build
//! of anything else writes another key, so it can never displace the one the gate reads; a
//! `main` that moved or a recipe that changed is another key, asked for again. The
//! requester writes no verdict: the builder's hub user alone may.

use std::collections::BTreeMap;
use std::sync::Mutex;

use hgl_ai_build::request;
use hgl_ai_bus::Bus;
use hgl_ai_proto::build::{
    BUILD_VERSION, BuildJob, BuildStatus, BuilderRecord, VerdictValue, VerdictWord, new_build_id,
    reply_seat, train_build_prefix, verdict_key, verdict_platform, verdict_prefix,
};
use hgl_ai_proto::{Seat, utc_now_stamp};
use serde::{Deserialize, Serialize};

use crate::{Error, Result, lock::LandLock};

/// One local build verdict as the gate reads it, for this head on this `main` under the
/// current recipe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerdictState {
    /// The value.
    Pass(String),
    /// The value.
    Fail(String),
    /// A builder is building it, or has it queued: what and where.
    Building(String),
    /// The build this gate asked for did not judge the code: why.
    NotRun(String),
    /// None, and none asked: why, if known.
    Missing(Option<String>),
}

/// How many times one command asks for one verdict of one head on one `main` (the first,
/// and again for a build that was lost).
pub const MAX_ASKS: u32 = 3;

/// The last request for one verdict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Asked {
    head: String,
    main: String,
    recipe: u64,
    id: String,
    builder: String,
    /// Asks for this head, `main` and recipe so far.
    asks: u32,
}

/// The last request for a train's PR and verdict, including an unsent job on restart.
#[derive(Serialize, Deserialize)]
struct TrainRequest {
    asked: Asked,
    sent: bool,
    #[serde(default)]
    exhausted: bool,
}

impl TrainRequest {
    async fn save(&self, bus: &Bus, w: &Want<'_>, lock: &LandLock, revision: u64) -> Result<u64> {
        confirm_dispatch(bus, lock).await?;
        let value = serde_json::to_string(self).expect("train build request encodes");
        Ok(bus.state_update(&w.train_slot(), &value, revision).await?)
    }
}

/// Ordinary gate requests track jobs for one command. A train tracks them in JetStream
/// across commands and requires its repository landing lock to dispatch work.
#[derive(Clone, Copy)]
pub(crate) enum Requests<'a> {
    Landing(Option<&'a GateBuilds>),
    Train(Option<(&'a GateBuilds, &'a LandLock)>),
}

/// The gate builds one `gh land`, `gh merge-if-clean` or `build gate` has asked for. While
/// the build it asked for may still come, it waits for that one and asks nothing more; it
/// asks again only when that build is lost (at most [`MAX_ASKS`] in all).
#[derive(Debug)]
pub struct GateBuilds {
    /// The seat the jobs come from.
    pub sender: Seat,
    /// Who asked, in the summaries.
    pub requester: String,
    asked: Mutex<BTreeMap<String, Asked>>,
}

/// What one verdict needs: the gate's pull request, name, head, `main` and the recipe
/// revision on the hub.
struct Want<'a> {
    repo: &'a str,
    pr: u64,
    name: &'a str,
    head: &'a str,
    main: &'a str,
    recipe: u64,
}

impl Want<'_> {
    /// This command's slot for the verdict, whatever head and `main`.
    fn slot(&self) -> String {
        format!("{}{}", verdict_prefix(self.repo, self.pr), self.name)
    }
    fn train_slot(&self) -> String {
        format!("{}{}", train_build_prefix(self.repo, self.pr), self.name)
    }
    fn matches(&self, a: &Asked) -> bool {
        a.head == self.head && a.main == self.main && a.recipe == self.recipe
    }
    fn key(&self) -> String {
        verdict_key(
            self.repo,
            self.pr,
            self.name,
            self.head,
            self.main,
            self.recipe,
        )
    }
}

impl GateBuilds {
    pub fn new(sender: Seat, requester: impl Into<String>) -> GateBuilds {
        GateBuilds {
            sender,
            requester: requester.into(),
            asked: Mutex::new(BTreeMap::new()),
        }
    }

    /// The build asked for `w`'s exact head, `main` and recipe, if any.
    fn asked(&self, w: &Want<'_>) -> Option<Asked> {
        self.asked
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&w.slot())
            .filter(|a| w.matches(a))
            .cloned()
    }

    fn job(&self, w: &Want<'_>, id: &str) -> Result<BuildJob> {
        Ok(BuildJob {
            v: BUILD_VERSION,
            id: id.to_string(),
            repo: w.repo.to_string(),
            head: w.head.to_string(),
            base: Some(w.main.to_string()),
            issue: w.pr,
            steps: None,
            recipe_rev: None,
            keep_going: false,
            verdict: Some(w.name.to_string()),
            reply_to: reply_seat(id)?,
            notify: None,
            requester: self.requester.clone(),
        })
    }

    /// Send a gate build of `w` to a live builder of its platform, other than `not` (one
    /// that went away). `Err` is why none was sent.
    async fn ask(
        &self,
        bus: &Bus,
        builders: &[BuilderRecord],
        w: &Want<'_>,
        not: Option<&str>,
        attempts: u32,
        train: Option<(&LandLock, u64)>,
    ) -> Result<std::result::Result<Asked, String>> {
        let Some(platform) = verdict_platform(w.name) else {
            return Ok(Err(format!(
                "{} is not a platform's name; no builder can give it",
                w.name
            )));
        };
        let live: Vec<BuilderRecord> = builders
            .iter()
            .filter(|b| Some(b.label.as_str()) != not)
            .cloned()
            .collect();
        let Some(b) = request::choose(&live, platform, None) else {
            return Ok(Err(format!("no live {platform} builder is registered")));
        };
        let a = Asked {
            head: w.head.to_string(),
            main: w.main.to_string(),
            recipe: w.recipe,
            id: new_build_id(),
            builder: b.label.clone(),
            asks: attempts + 1,
        };
        if let Some((lock, revision)) = train {
            let mut pending = TrainRequest {
                asked: a.clone(),
                sent: false,
                exhausted: false,
            };
            let revision = pending.save(bus, w, lock, revision).await?;
            self.dispatch_train(bus, w, lock, &b, &pending.asked.id, false)
                .await?;
            pending.sent = true;
            pending.save(bus, w, lock, revision).await?;
        } else {
            let job = self.job(w, &a.id)?;
            request::send(bus, self.sender.clone(), &b, &job)
                .await
                .map_err(store_err)?;
            self.asked
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(w.slot(), a.clone());
        }
        Ok(Ok(a))
    }

    async fn dispatch_train(
        &self,
        bus: &Bus,
        w: &Want<'_>,
        lock: &LandLock,
        builder: &BuilderRecord,
        id: &str,
        recovering: bool,
    ) -> Result<()> {
        hgl_ai_proto::build::check_build_id(id)?;
        let msg_id = format!("train-build-{id}");
        if recovering
            && bus
                .retained_note(Some(&builder.inbox), 1, &msg_id)
                .await?
                .is_some()
        {
            return Ok(());
        }
        let job = self.job(w, id)?;
        let note = request::note(self.sender.clone(), builder, &job).map_err(store_err)?;
        let run = hgl_ai_build::store::run_get(bus, id)
            .await
            .map_err(store_err)?;
        if run
            .as_ref()
            .is_some_and(|s| s.status != BuildStatus::Queued)
        {
            return Ok(());
        }
        if run.is_none() {
            confirm_dispatch(bus, lock).await?;
            hgl_ai_build::store::run_put(bus, &request::queued(&job, builder))
                .await
                .map_err(store_err)?;
        }
        confirm_dispatch(bus, lock).await?;
        bus.send_with_id(&note, &msg_id).await?;
        Ok(())
    }
}

async fn confirm_dispatch(bus: &Bus, lock: &LandLock) -> Result<()> {
    if crate::train::hold_now(bus).await?.is_some() {
        return Err(Error::Locked(
            "train deferred while GitHub is on hold".into(),
        ));
    }
    lock.confirm("train build request").await
}

fn store_err(e: hgl_ai_build::store::StoreError) -> Error {
    match e {
        hgl_ai_build::store::StoreError::Bus(b) => Error::Bus(b),
        other => Error::Invalid(other.to_string()),
    }
}

/// Builder `label` serves: its record is on the hub (it expires two minutes after its last
/// heartbeat) and it is not retired.
fn alive(builders: &[BuilderRecord], label: &str) -> bool {
    builders
        .iter()
        .any(|b| b.label == label && b.power.awake() && b.state != "retired")
}

/// Takes queued jobs: active and reachable.
fn taking(builders: &[BuilderRecord], label: &str) -> bool {
    builders
        .iter()
        .any(|b| b.label == label && b.power.awake() && b.state == "active" && b.reachable)
}

/// The value in `key`: its text and what it says.
async fn read(bus: &Bus, key: &str, w: &Want<'_>) -> Result<(String, Option<VerdictValue>)> {
    let current = bus.verdict_get(key).await?;
    let raw = current
        .as_ref()
        .map(|e| e.value.trim().to_string())
        .unwrap_or_default();
    let v = Box::pin(hgl_ai_build::store::effective_verdict(bus, &raw))
        .await
        .map_err(store_err)?;
    if judged(&raw, &v, w).is_some() {
        return Ok((raw, v));
    }
    if let Some(legacy) = bus.state_get(key).await? {
        let text = legacy.value.trim().to_string();
        let parsed = Box::pin(hgl_ai_build::store::effective_verdict(bus, &text))
            .await
            .map_err(store_err)?;
        // A displaced verdict retains only the pending build ID. It cannot
        // shadow the active builder's running bound or not-run reason in the other bucket.
        let rank = |v: Option<&VerdictValue>| {
            v.filter(|v| v.is_for(w.head, w.main))
                .map(|v| v.builder.is_some())
        };
        let legacy_rank = rank(parsed.as_ref());
        let current_rank = rank(v.as_ref());
        if judged(&text, &parsed, w).is_some()
            || legacy_rank > current_rank
            || (legacy_rank.is_some()
                && legacy_rank == current_rank
                && current
                    .as_ref()
                    .is_none_or(|e| legacy.created_nanos > e.created_nanos))
        {
            return Ok((text, parsed));
        }
    }
    Ok((raw, v))
}

/// `pass` or `fail` for the pair: the gate's answer.
fn judged(raw: &str, v: &Option<VerdictValue>, w: &Want<'_>) -> Option<VerdictState> {
    let v = v.as_ref().filter(|v| v.is_for(w.head, w.main))?;
    match v.word {
        VerdictWord::Pass => Some(VerdictState::Pass(raw.to_string())),
        VerdictWord::Fail => Some(VerdictState::Fail(raw.to_string())),
        _ => None,
    }
}

/// The verdict `name` of `repo#pr` for `head` on `main` under the hub's current recipe.
/// With `builds` (the gate acts), one neither judged nor being built is asked for; a build
/// this command asked for is waited for while it may come, and asked again (on another live
/// builder) when it is lost: its builder gone, its `running` value past its bound, or an end
/// without its verdict.
#[allow(clippy::too_many_arguments)]
pub async fn verdict_state(
    bus: Option<&Bus>,
    builds: Option<&GateBuilds>,
    repo: &str,
    pr: u64,
    name: &str,
    head: &str,
    main: &str,
) -> Result<VerdictState> {
    verdict_state_with(bus, Requests::Landing(builds), repo, pr, name, head, main).await
}

pub(crate) async fn verdict_state_with(
    bus: Option<&Bus>,
    requests: Requests<'_>,
    repo: &str,
    pr: u64,
    name: &str,
    head: &str,
    main: &str,
) -> Result<VerdictState> {
    let Some(bus) = bus else {
        return Ok(VerdictState::Missing(None));
    };
    if let Requests::Train(Some((_, lock))) = requests
        && lock.name() != hgl_ai_proto::land_lock_key(repo)
    {
        return Err(Error::Invalid(
            "wrong landing lock for train build request".into(),
        ));
    }
    // The gate needs the current recipe's verdict: an update asks again (BUILD-15).
    let Some(recipe) = hgl_ai_build::store::recipe_get(bus, repo, None)
        .await
        .map_err(store_err)?
    else {
        return Ok(VerdictState::Missing(Some(format!(
            "no recipe for {repo} on the hub"
        ))));
    };
    let w = Want {
        repo,
        pr,
        name,
        head,
        main,
        recipe: recipe.revision,
    };
    let key = w.key();
    let (raw, value) = read(bus, &key, &w).await?;
    if let Some(j) = judged(&raw, &value, &w) {
        return Ok(j);
    }
    let running = value
        .as_ref()
        .filter(|v| v.is_for(head, main) && v.word == VerdictWord::Running);
    let train_mode = matches!(requests, Requests::Train(_));
    let mut revision = 0;
    let mut durable = None;
    if train_mode && let Some(e) = bus.state_get(&w.train_slot()).await? {
        revision = e.revision;
        let request: TrainRequest = serde_json::from_str(&e.value)
            .map_err(|_| Error::Invalid("unreadable train build request".into()))?;
        let cutoff = chrono::Utc::now().timestamp() - hgl_ai_bus::NOTES_MAX_AGE.as_secs() as i64;
        if w.matches(&request.asked) && (request.exhausted || e.created > cutoff) {
            durable = Some(request);
        }
    }
    let (builds, train_lock) = match requests {
        Requests::Landing(builds) => (builds, None),
        Requests::Train(Some((builds, lock))) => (Some(builds), Some(lock)),
        Requests::Train(None) => (None, None),
    };
    let mut asked = if train_mode {
        durable.as_ref().map(|request| request.asked.clone())
    } else {
        builds.and_then(|builds| builds.asked(&w))
    };
    // A different command may have made the request. Its running verdict
    // still identifies the build whose handoff this gate must follow.
    let id = asked.as_ref().map(|a| a.id.as_str()).or_else(|| {
        value
            .as_ref()
            .filter(|v| v.is_for(head, main))
            .and_then(|v| v.id.as_deref())
    });
    let movement = match id.filter(|id| hgl_ai_proto::build::check_build_id(id).is_ok()) {
        Some(id) => Box::pin(request::movement(bus, id))
            .await
            .map_err(store_err)?
            .filter(|m| {
                m.job.repo == w.repo
                    && m.job.head == w.head
                    && m.job.base.as_deref() == Some(w.main)
                    && m.job.verdict.as_deref() == Some(w.name)
                    && m.job.issue == w.pr
                    && m.job.recipe_rev.is_none_or(|rev| rev == w.recipe)
            }),
        None => None,
    };
    let observed = if let Some(id) = asked
        .as_ref()
        .map(|a| &a.id)
        .or_else(|| movement.as_ref().map(|m| &m.job.id))
    {
        hgl_ai_build::store::run_get(bus, id)
            .await
            .map_err(store_err)?
    } else {
        None
    };
    if let Some(m) = &movement
        && let Some(label) = m.to.as_ref().or(m.from.as_ref()).or_else(|| {
            observed
                .as_ref()
                .filter(|s| s.status == BuildStatus::NotRun)
                .map(|s| &s.host)
        })
    {
        match &mut asked {
            Some(a) => a.builder.clone_from(label),
            None => {
                asked = Some(Asked {
                    head: head.into(),
                    main: main.into(),
                    recipe: w.recipe,
                    id: m.job.id.clone(),
                    builder: label.clone(),
                    asks: 0,
                })
            }
        }
    }
    if train_mode
        && let Some(v) = value.as_ref().filter(|v| {
            v.is_for(head, main)
                && v.word == VerdictWord::NotRun
                && v.recipe == Some(w.recipe)
                && movement.as_ref().is_none_or(|m| m.owns_verdict(v))
        })
    {
        return Ok(VerdictState::NotRun(
            v.reason.clone().unwrap_or_else(|| "no reason given".into()),
        ));
    }
    let run = observed.filter(|s| {
        (!train_mode && movement.is_none())
            || asked.as_ref().is_some_and(|a| {
                s.id == a.id
                    && s.repo == w.repo
                    && s.head.as_deref() == Some(w.head)
                    && s.base.as_deref() == Some(w.main)
                    && s.host == a.builder
            })
    });
    if train_mode || movement.is_some() {
        if durable.as_ref().is_some_and(|request| request.exhausted) {
            return Ok(VerdictState::NotRun(format!("asked {MAX_ASKS} times")));
        }
        if let Some(s) = run.as_ref().filter(|s| {
            matches!(s.status, BuildStatus::NotRun | BuildStatus::Stopped)
                && s.recipe_rev.is_none_or(|revision| revision == w.recipe)
        }) {
            // A builder that stopped before it could write a verdict still reports why.
            // Re-read the key first: a judged verdict always takes precedence.
            let (raw, again) = read(bus, &key, &w).await?;
            return Ok(judged(&raw, &again, &w).unwrap_or_else(|| {
                VerdictState::NotRun(s.reason.clone().unwrap_or_else(|| "no reason given".into()))
            }));
        }
    }
    if builds.is_none()
        && let (Some(m), Some(a)) = (&movement, &asked)
        && m.to.is_some()
    {
        let paused = bus
            .builders()
            .await?
            .iter()
            .any(|b| b.label == a.builder && !b.power.awake());
        let state = if paused { "paused" } else { "building" };
        return Ok(VerdictState::Building(format!(
            "{state} {} on {}",
            a.id, a.builder
        )));
    }
    let Some(builds) = builds else {
        return Ok(match (running, &value) {
            (Some(v), _) => VerdictState::Building(format!(
                "building {} on {}",
                v.id.as_deref().unwrap_or("?"),
                v.builder.as_deref().unwrap_or("?")
            )),
            (None, Some(v)) if v.is_for(head, main) && v.word == VerdictWord::NotRun => {
                VerdictState::Missing(Some(format!(
                    "not run: {}",
                    v.reason.as_deref().unwrap_or("no reason given")
                )))
            }
            _ => VerdictState::Missing(None),
        });
    };
    let builders = bus.builders().await?;
    if let (Some(lock), Some(request)) = (train_lock, durable.as_mut())
        && !request.sent
        && movement.is_none()
        && let Some(builder) = builders.iter().find(|b| {
            b.label == request.asked.builder
                && b.power.awake()
                && b.state == "active"
                && b.reachable
        })
    {
        builds
            .dispatch_train(bus, &w, lock, builder, &request.asked.id, true)
            .await?;
        request.sent = true;
        request.save(bus, &w, lock, revision).await?;
        return Ok(VerdictState::Building(format!(
            "asked {} of {}",
            request.asked.id, builder.label
        )));
    }
    let now = utc_now_stamp();
    let in_flight = asked
        .as_ref()
        .map(|a| (a.builder.as_str(), a.id.as_str()))
        .or_else(|| {
            running
                .as_ref()
                .and_then(|v| Some((v.builder.as_deref()?, v.id.as_deref()?)))
        });
    if let Some((label, id)) = in_flight
        && builders
            .iter()
            .any(|b| b.label == label && !b.power.awake())
        && run.as_ref().is_none_or(|s| !s.status.is_final())
    {
        return Ok(VerdictState::Building(format!("paused {id} on {label}")));
    }
    // Why the build to wait for is lost, and the builder that lost it; `None` with nothing
    // to wait for.
    let lost: Option<(String, Option<String>)> = if let Some(a) = &asked {
        // The build this command asked for decides; another build's value in the key (an
        // older one's `running`) is not waited on.
        let ours = value.as_ref().filter(|v| {
            v.id.as_deref() == Some(a.id.as_str())
                && movement.as_ref().is_none_or(|m| m.owns_verdict(v))
        });
        if let Some(v) = ours
            && v.word == VerdictWord::NotRun
        {
            return Ok(VerdictState::NotRun(format!(
                "{} on {}: {}",
                a.id,
                a.builder,
                v.reason.as_deref().unwrap_or("no reason given")
            )));
        }
        match run {
            Some(s) if s.status.is_final() => {
                // The builder writes the verdict before the final run, so read it again.
                let (raw, again) = read(bus, &key, &w).await?;
                if let Some(j) = judged(&raw, &again, &w) {
                    return Ok(j);
                }
                match s.status {
                    BuildStatus::NotRun | BuildStatus::Stopped
                        if !train_mode
                            || s.recipe_rev.is_none_or(|revision| revision == w.recipe) =>
                    {
                        return Ok(VerdictState::NotRun(format!(
                            "{} on {}: {}",
                            a.id,
                            a.builder,
                            s.not_run_reason()
                                .unwrap_or_else(|| "no reason given".into())
                        )));
                    }
                    st => Some((
                        format!("{} on {} ended {st} without its verdict", a.id, a.builder),
                        None,
                    )),
                }
            }
            Some(s) if s.status == BuildStatus::Running => {
                if ours.is_some_and(|v| v.expired(&now)) {
                    Some((
                        format!("{} on {} ran past its bound", a.id, a.builder),
                        None,
                    ))
                } else if !alive(&builders, &a.builder) {
                    Some((
                        format!("builder {} of {} is gone", a.builder, a.id),
                        Some(a.builder.clone()),
                    ))
                } else {
                    return Ok(VerdictState::Building(format!(
                        "building {} on {}",
                        a.id, a.builder
                    )));
                }
            }
            // Queued (or its summary not kept): waiting while its builder takes jobs.
            _ if taking(&builders, &a.builder) => {
                return Ok(VerdictState::Building(format!(
                    "asked {} of {}",
                    a.id, a.builder
                )));
            }
            _ => Some((
                format!("builder {} of {} is not taking jobs", a.builder, a.id),
                Some(a.builder.clone()),
            )),
        }
    } else if let Some(v) = running {
        // Another command's build: waited for while it may come.
        let id = v.id.clone().unwrap_or_default();
        let label = v.builder.clone().unwrap_or_default();
        let run = hgl_ai_build::store::run_get(bus, &id)
            .await
            .map_err(store_err)?;
        if v.expired(&now) {
            // Alive but past its bound: any live builder may take it again, this one too.
            Some((format!("{id} on {label} ran past its bound"), None))
        } else if !alive(&builders, &label) {
            Some((format!("builder {label} of {id} is gone"), Some(label)))
        } else if run
            .as_ref()
            .is_some_and(|s| s.status == BuildStatus::Queued)
            && !taking(&builders, &label)
        {
            // Stopped and queued again, with its builder now draining or unreachable.
            Some((
                format!("{id} is queued again with builder {label}, which takes no jobs"),
                Some(label),
            ))
        } else if run.as_ref().is_some_and(|s| s.status.is_final()) {
            let (raw, again) = read(bus, &key, &w).await?;
            if let Some(j) = judged(&raw, &again, &w) {
                return Ok(j);
            }
            Some((format!("{id} on {label} ended without its verdict"), None))
        } else {
            return Ok(VerdictState::Building(format!("building {id} on {label}")));
        }
    } else {
        None
    };
    let (why, not) = match lost {
        Some((why, not)) => (Some(why), not),
        None => (None, None),
    };
    if let Some(a) = &asked
        && a.asks >= MAX_ASKS
    {
        if let (Some(lock), Some(request)) = (train_lock, durable.as_mut()) {
            request.exhausted = true;
            request.save(bus, &w, lock, revision).await?;
        }
        return Ok(VerdictState::NotRun(format!(
            "asked {} times; {}",
            a.asks,
            why.unwrap_or_default()
        )));
    }
    Ok(
        match builds
            .ask(
                bus,
                &builders,
                &w,
                not.as_deref(),
                asked.as_ref().map_or(0, |a| a.asks),
                train_lock.map(|lock| (lock, revision)),
            )
            .await?
        {
            Ok(a) => VerdictState::Building(match why {
                Some(why) => format!("{why}; asked {} of {}", a.id, a.builder),
                None => format!("asked {} of {}", a.id, a.builder),
            }),
            Err(e) => match why {
                Some(why) => VerdictState::Missing(Some(format!("{why}; {e}"))),
                None => VerdictState::Missing(Some(e)),
            },
        },
    )
}

/// `hgl-ai build gate`: every local build verdict `repo#pr` needs, for its head on the
/// present `main`, asking for those neither judged nor being built (as `gh land` does).
/// Returns the head, `main` and each verdict.
pub async fn gate<G: crate::exec::Gh>(
    gh: &G,
    s: &crate::Settings,
    bus: &Bus,
    builds: &GateBuilds,
    repo: &str,
    pr: u64,
) -> Result<(String, String, Vec<(String, VerdictState)>)> {
    let names = s.gate_rules(repo).verdicts;
    if names.is_empty() {
        return Err(Error::Invalid(format!(
            "{repo} names no local build verdicts ([github.gate.{repo}] verdicts)"
        )));
    }
    let p = crate::gate::fetch_pr(gh, s, repo, pr).await?;
    if p.merged || p.state != "open" {
        return Err(Error::Invalid(format!("{repo} #{pr} is not open")));
    }
    let main = crate::gate::main_head(gh, s, repo).await?;
    let mut out = Vec::new();
    for name in names {
        let st = verdict_state(Some(bus), Some(builds), repo, pr, &name, &p.head, &main).await?;
        out.push((name, st));
    }
    Ok((p.head, main, out))
}
