//! Deploy service and host agent. The set revision selects at most one order
//! for the fleet. The host revision fences every local state transition.
//!
//! Of Unix alone. The program of Windows (`src/bin/hgl-ai-deploy-windows.rs`) is of this package
//! and takes only the files that it shares: `image`, `pair`, `slots` and `windows`.
#![cfg(unix)]

mod admit;
pub mod agent;
pub mod conclusion;
mod end;
mod files;
pub mod flight;
pub mod health;
mod held;
mod image;
mod kits;
pub mod limits;
pub mod line;
pub mod local;
pub mod mac;
mod marker;
mod observe;
pub mod pair;
mod proof;
pub mod proto;
mod prune;
mod requests;
mod restart;
pub mod rights;
pub mod round;
mod service;
pub mod slots;
pub mod status;
mod takeover;
pub mod unit_plan;
pub mod upgrade;
mod ways;
pub mod windows;
use anyhow::{Context, Result, bail, ensure};
pub use conclusion::{HostConclusion, RollState, UnitConclusion};
pub use held::{Hold, Would};
use hgl_ai_kit::testing::player::Contracts;
use hgl_ai_kit::{Answer, Draft, Hub, HubError, Message, Reply, Revision, clock::utc_stamp};
use image::build_id;
pub use observe::{Observed, Observer};
pub use proof::{Entry, Plan, Release};
use proto::{DeployRecord, DeployState as State, Operation, Order, SignedOrder};
pub use requests::Requests;
pub use restart::Boot;
pub use round::serve;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
pub use service::{Deploy, Options, command, override_ways};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap as Map, BTreeSet as Set};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const SET: &str = "doc.deploy.set";
const RULES: &str = "doc.rules.rules";

fn string(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}
fn stamp(h: &dyn Hub) -> String {
    utc_stamp(h.clock().now())
}
fn digest(v: impl Serialize) -> String {
    hex::encode(Sha256::digest(
        serde_json::to_vec(&v).expect("serializable identity"),
    ))
}
fn host_key(host: &str) -> String {
    format!("doc.deploy.host.{host}")
}

async fn put(h: &dyn Hub, key: &str, value: Value, revision: Revision) -> Result<Revision> {
    Ok(if revision.0 == 0 {
        h.doc_create(key, value).await?
    } else {
        h.doc_update(key, value, revision).await?
    })
}

fn conflict(e: &anyhow::Error) -> bool {
    matches!(e.downcast_ref(), Some(HubError::Conflict { .. }))
}

#[derive(Debug, thiserror::Error)]
#[error("no answer from {0}")]
struct NoAnswer(String);

/// The answer is final for its request ID: the hub keeps it for a day, also
/// where the cause has passed. Only a new ID asks again.
#[derive(Debug, thiserror::Error)]
#[error("{0} refused: {1}")]
struct Refusal(String, String);

/// A read or a call that failed and can work the next time. It says nothing
/// about what was asked, so it is no refusal.
fn passing(e: &anyhow::Error) -> bool {
    e.chain().any(|e| {
        e.is::<std::io::Error>()
            || e.is::<NoAnswer>()
            || matches!(e.downcast_ref(), Some(HubError::Unreachable { .. }))
    })
}

/// `ask_seconds` for a command, which has no document of its own: that of the set.
async fn ask_wait(h: &dyn Hub) -> Duration {
    let set = h.doc_get(SET).await.ok().flatten();
    let limits: Option<limits::InForce> =
        set.and_then(|d| serde_json::from_value(d.value["limits"].clone()).ok());
    limits.unwrap_or_default().ask_wait()
}

/// `wait` is `ask_seconds` of the limits in force.
async fn request_reply(h: &dyn Hub, wait: Duration, draft: Draft) -> Result<Reply> {
    Ok(request_with_id(h, wait, draft).await?.1)
}

/// The reply, and the ID of the request that it answers.
async fn request_with_id(h: &dyn Hub, wait: Duration, draft: Draft) -> Result<(String, Reply)> {
    let kind = draft.kind.clone();
    let Answer::Reply(msg) = h.request(draft, h.clock().now() + wait).await? else {
        return Err(NoAnswer(kind).into());
    };
    Reply::of(&msg.body).context("invalid reply")
}

async fn ask(h: &dyn Hub, wait: Duration, draft: Draft) -> Result<Value> {
    Ok(ask_with_id(h, wait, draft).await?.1)
}

/// The value of the answer, and the ID of the request that it answers.
async fn ask_with_id(h: &dyn Hub, wait: Duration, draft: Draft) -> Result<(String, Value)> {
    let kind = draft.kind.clone();
    let (id, reply) = request_with_id(h, wait, draft).await?;
    if reply.state == hgl_ai_kit::State::Refused {
        let why = reply.reason.unwrap_or_else(|| "no reason".into());
        return Err(Refusal(kind, why).into());
    }
    let value = reply.value.unwrap_or_default();
    if kind == "req.rules.set"
        && (value.get("stale").is_some() || value["state"] == "stale" || value["status"] == "stale")
    {
        return Err(Refusal(kind, "rules revision changed".into()).into());
    }
    Ok((id, value))
}

// The contracts that this program was built with, and the IDs in `common` that every
// unit shares.
fn has_summary_steps(id: &str) -> bool {
    id == "summary.v1"
        || id.starts_with("doc.builder.build.")
        || id.starts_with("evt.builder.built.")
        || id.starts_with("evt.builder.not_run.")
        || id.starts_with("doc.tester.run.")
        || id.starts_with("evt.tester.verdict.")
        || id.starts_with("evt.tester.not_run.")
}

pub struct Schemas(std::sync::Mutex<Contracts>, Set<String>);
impl Schemas {
    pub fn built() -> Result<Self> {
        let contracts = Contracts::built().map_err(anyhow::Error::msg)?;
        let shared = |id: &&str| {
            let path = contracts.schema(id);
            path.is_some_and(|path| path.starts_with("contracts/common"))
        };
        let common: Set<_> = contracts.ids().filter(shared).map(String::from).collect();
        ensure!(!common.is_empty(), "no common contracts");
        Ok(Self(std::sync::Mutex::new(contracts), common))
    }
    /// No unit's manifest provides a contract that every unit shares.
    fn shared(&self, id: &str) -> bool {
        self.1.contains(id)
    }
    pub fn check(&self, id: &str, v: &Value) -> Result<()> {
        let errors = self.0.lock().unwrap().check_value(id, v);
        ensure!(errors.is_empty(), "invalid {id}");
        if has_summary_steps(id) {
            local::validate_artifacts_total(v)?;
        }
        Ok(())
    }
    async fn doc(&self, h: &dyn Hub, name: &str, id: &str) -> Result<hgl_ai_kit::Doc> {
        let d = h
            .doc_get(name)
            .await?
            .with_context(|| format!("missing {name}"))?;
        self.check(id, &d.value)?;
        Ok(d)
    }

    async fn order_rules(&self, h: &dyn Hub) -> Result<hgl_ai_kit::Doc> {
        let mut doc = h.doc_get(RULES).await?.context("missing rules")?;
        // The limits reader validates and reports on the deploy section independently.
        if let Some(rules) = doc.value.as_object_mut() {
            rules.remove("deploy");
        }
        self.check("doc.rules.v2", &doc.value)?;
        Ok(doc)
    }
}

#[derive(Default, Serialize, Deserialize)]
pub struct Host {
    pub running_version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub running_commit: Option<String>,
    #[serde(default)]
    pub pid: u32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub started_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub active: Map<String, String>,
    pub blocked: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub platform: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub boot: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_id: Option<String>,
    pub units: Map<String, Record>,
    /// Units that another hand installs here. `Proof::host` leaves only those that `units`
    /// does not have.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub observed: Map<String, Observed>,
    #[serde(default)]
    pub services: Set<String>,
    #[serde(default)]
    pub restarts: Map<u64, restart::Restart>,
    // As the agent read them. The set has those of the service.
    #[serde(default)]
    pub limits: limits::InForce,
    /// Hold to how often rules refused to clear it.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub refused_clears: Map<u64, u32>,
    /// Of the document that it was read from.
    #[serde(skip)]
    pub revision: u64,
    /// Units that the agent's settings no longer hold, as the service reads the report.
    /// Only their journals count: an order's sequence is above each of them.
    #[serde(skip)]
    pub left: Map<String, Record>,
}

impl Host {
    pub(crate) fn boot(&self) -> restart::Boot {
        restart::Boot {
            at: self.boot.clone(),
            id: self.boot_id.clone(),
        }
    }
    /// The newest order that this host has taken or ended.
    pub(crate) fn newest(&self) -> u64 {
        let units = self.units.values().chain(self.left.values());
        units.map(Record::newest).max().unwrap_or_default()
    }
    /// This host is done with the order, see `Record::past`, or has had a later one without
    /// having begun it.
    pub(crate) fn past(&self, unit: &str, id: &str) -> bool {
        let older = prune::sequence(id).is_some_and(|n| n < self.newest());
        let record = self.units.get(unit);
        record.is_some_and(|r| r.past(id) || older && !r.open(id))
    }
    /// Why this host can take no order while none is under way. A set that was lost or
    /// restored can leave a unit in the middle of one, see `Plan::take_lost`. This is for
    /// a report that does not have the order, from an older agent.
    pub(crate) fn busy(&self, name: &str) -> Option<String> {
        if let Some(why) = &self.blocked {
            return Some(format!("host {name} not idle: {why}"));
        }
        let (unit, r) = self.units.iter().find(|(_, r)| !r.at_rest())?;
        let state = json!(r.state);
        Some(format!(
            "host {name} not idle: {unit} is {} and has not ended an order that is no longer \
             under way",
            string(&state)
        ))
    }
}

#[derive(Default, Serialize, Deserialize)]
pub struct Record {
    #[serde(flatten)]
    pub deploy: DeployRecord,
    pub status: Option<agent::Status>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub build: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prior_build: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub without: Vec<String>,
    #[serde(default)]
    pub prior_without: Vec<String>,
    #[serde(default)]
    pub journal: agent::Journal,
    #[serde(default)]
    pub failed_builds: Set<String>,
    pub completed: Option<String>,
    /// The order that ended before its install was complete, where nothing refused
    /// it: a restart or a failed read. It can be given again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interrupted: Option<String>,
    /// The order that is refused or interrupted, with its reason, while the marker of
    /// deploy's own roll is still to be removed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancelling: Option<String>,
    /// Path-free helper failure for the current order while its install
    /// reservation can still outlive the command. Only inspection decides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_failure: Option<String>,
    #[serde(default)]
    pub switch_seq: u64,
    /// When the helper last said that work goes on in a roll-back, Unix microseconds. The
    /// time of a helper that fails counts from here. That of the stage does not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub works_us: Option<i64>,
    /// The order whose roll was taken back so that the helper then saw no other process of
    /// the unit than that of the version put back. It says nothing for another order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alone: Option<String>,
    /// The healthy process of the order under way stands by, and the old one still serves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub takeover: Option<takeover::Takeover>,
    pub rollback: Option<Value>,
    /// The order that this unit is in the middle of. The service takes it from here where
    /// the set no longer has it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<proof::Flight>,
    /// How often rules refused the pin of the roll-back that is pending.
    #[serde(default, skip_serializing_if = "proof::is_zero")]
    pub refused_pins: u32,
    /// The last look at this unit while it was broken. The next order clears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repair: Option<end::Repair>,
    /// The roll-back under way takes back an order that was ended, or an install that
    /// was cut off. Its build did not fail.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub withdrawn: bool,
    /// The unit broke before anybody could judge what its install left. An order that has
    /// ended meanwhile is taken back, however many looks at it fail.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unjudged: bool,
}
impl Record {
    fn rollback_reason(&self) -> &str {
        self.reason.as_deref().unwrap_or("interrupted deploy")
    }

    /// No order of the unit is under way, and nothing of one is still to be sent.
    fn at_rest(&self) -> bool {
        self.state == State::Idle && self.pending.is_none()
    }
    /// This unit is done with the order, also where later ones came after it: a restored set
    /// can still name it. The agent refuses it for good.
    fn past(&self, id: &str) -> bool {
        self.completed.as_deref() == Some(id) || self.journal.taken(id) && !self.open(id)
    }
    /// The unit is in the middle of this order, or can be.
    fn open(&self, id: &str) -> bool {
        let under_way = match &self.order {
            Some(order) => order.id() == id,
            None => !self.at_rest(),
        };
        under_way || self.cancelling.as_deref() == Some(id)
    }
    /// The newest order that the unit has taken, or ended before it took it.
    fn newest(&self) -> u64 {
        let completed = self.completed.as_deref().and_then(prune::sequence);
        self.journal.newest().max(completed.unwrap_or_default())
    }
    /// The agent forgot what is installed, as its settings no longer hold the unit.
    fn left(&self) -> bool {
        self.at_rest() && self.installed.is_none() && self.build.is_empty()
    }
}
impl std::ops::Deref for Record {
    type Target = DeployRecord;
    fn deref(&self) -> &DeployRecord {
        &self.deploy
    }
}
impl std::ops::DerefMut for Record {
    fn deref_mut(&mut self) -> &mut DeployRecord {
        &mut self.deploy
    }
}

pub mod sys;
