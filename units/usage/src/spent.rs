//! Quota refusals (`evt.usage.spent.v1`), adapted from v2's
//! `crates/proto/src/usage.rs::QuotaRefusal` and `crates/proto/src/events.rs::Event::for_refusal`.
//!
//! When `evt.bridge.turn` (v2 or v3) reports an `allowance-spent` turn ending, usage resolves
//! the 12-hex vendor account fingerprint from the turn or standing binding/account records and
//! publishes `evt.usage.spent.v1` idempotently under a deterministic event id.

use anyhow::{Result, bail};
use hgl_ai_kit::clock::parse_stamp;
use hgl_ai_kit::hub::{is_host, is_seat};
use hgl_ai_kit::{About, Draft, Hub, Message, Seat};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::record::{Runtime, UsageRecord, check_account, check_profile, check_stamp};
use crate::task::{Bound, Task, TaskUsage};
use crate::{schema, store};

pub const SPENT: &str = "evt.usage.spent";

/// A bridge turn refused for quota (`evt.usage.spent.v1`), adapted from v2's `QuotaRefusal`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename = "quota_refusal")]
pub struct QuotaRefusal {
    pub runtime: Runtime,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    pub account: String,
    pub host: String,
    pub seat: String,
    pub family: String,
    pub model: String,
    pub at: String,
}

impl QuotaRefusal {
    pub fn validate(&self) -> Result<()> {
        check_account(&self.account)?;
        if let Some(p) = &self.profile {
            check_profile(p)?;
        }
        if !is_host(&self.host) {
            bail!("invalid host {:?}", self.host);
        }
        if !is_seat(&self.seat) {
            bail!("invalid seat {:?}", self.seat);
        }
        check_profile(&self.family)?;
        if self.model.is_empty() {
            bail!("empty model");
        }
        check_stamp(&self.at)
    }
}

/// Deterministic `evt.usage.spent.v1` event id for one refused turn, matching v2's
/// `Event::for_refusal` (`crates/proto/src/events.rs`).
pub fn event_id(turn_id: &str, at: &str) -> String {
    let digest = format!("{:x}", Sha256::digest(format!("{turn_id}\0{at}")));
    format!("allowance-spent-{}", &digest[..24])
}

fn warn_skip(id: &str, turn: &str, why: &str) {
    tracing::warn!(id, turn, "skipping evt.usage.spent: {why}");
}

/// Whether a turn end reports a spent allowance: `ending.kind == "allowance-spent"` on a
/// `failed` (or `ended`) turn, or `outcome == "quota"` on an `ended` turn (the bridge's
/// own shape, where only `outcome == "failed"` carries `ending`).
fn is_allowance_spent(body: &Value) -> bool {
    match body["phase"].as_str() {
        Some("failed") => body["ending"]["kind"] == "allowance-spent",
        Some("ended") => body["ending"]["kind"] == "allowance-spent" || body["outcome"] == "quota",
        _ => false,
    }
}

/// A seat's parts formatted as v2's seat token (`^[a-z0-9][a-z0-9_-]{0,31}$`) for
/// `evt.usage.spent.v1`.
fn seat_name(seat: &Seat) -> String {
    match seat {
        Seat::Control { name } => name.clone(),
        Seat::Worker { role, issue, .. } => {
            let candidate = format!("{role}-{issue}");
            if is_seat(&candidate) {
                candidate
            } else if is_seat(role) {
                role.clone()
            } else {
                // `role` is ASCII `[a-z0-9-]` starting with `[a-z]`; 32 bytes fit `is_seat`.
                role.chars().take(32).collect()
            }
        }
        Seat::Topic { name, issue, .. } => {
            let candidate = format!("{name}-{issue}");
            if is_seat(&candidate) {
                candidate
            } else {
                name.clone()
            }
        }
    }
}

struct SpentTurn {
    source_id: String,
    turn_id: String,
    runtime: Runtime,
    host: String,
    seat: Seat,
    family: String,
    at: String,
    model: Option<String>,
    account: Option<String>,
    profile: Option<String>,
    binding: Option<u64>,
    task: Option<Task>,
}

fn non_empty_str(value: &Value) -> Option<String> {
    value.as_str().filter(|s| !s.is_empty()).map(str::to_owned)
}

fn read_turn(msg: &Message) -> Option<SpentTurn> {
    let body = &msg.body;
    if !is_allowance_spent(body) {
        return None;
    }
    let id = msg.env.id.as_str();
    let Some(turn_id) = body["id"].as_str() else {
        tracing::warn!(id, "skipping evt.usage.spent: missing turn id");
        return None;
    };
    let Ok(seat) = serde_json::from_value::<Seat>(body["seat"].clone()) else {
        warn_skip(id, turn_id, "invalid seat");
        return None;
    };
    let runtime = body["runtime"].as_str().and_then(|s| s.parse().ok());
    let Some(runtime) = runtime else {
        warn_skip(id, turn_id, "missing or unsupported runtime");
        return None;
    };
    let Some(host) = body["host"].as_str().filter(|h| is_host(h)) else {
        warn_skip(id, turn_id, "host does not fit evt.usage.spent.v1");
        return None;
    };
    let family = body["family"].as_str();
    let Some(family) = family.filter(|f| check_profile(f).is_ok()) else {
        warn_skip(id, turn_id, "missing or invalid family");
        return None;
    };
    let at = body["ended_at"].as_str();
    let Some(at) = at.filter(|s| check_stamp(s).is_ok()) else {
        warn_skip(id, turn_id, "missing or invalid ended_at timestamp");
        return None;
    };
    let task = match &seat {
        Seat::Worker { repo, issue, .. } | Seat::Topic { repo, issue, .. } => Some(Task {
            repo: repo.clone(),
            issue: *issue,
        }),
        Seat::Control { .. } => body
            .get("task")
            .and_then(|v| serde_json::from_value::<Task>(v.clone()).ok()),
    };
    let profile = body["profile"]
        .as_str()
        .filter(|p| check_profile(p).is_ok())
        .map(str::to_owned);
    Some(SpentTurn {
        source_id: msg.env.id.clone(),
        turn_id: turn_id.to_owned(),
        runtime,
        host: host.to_owned(),
        seat,
        family: family.to_owned(),
        at: at.to_owned(),
        model: non_empty_str(&body["model"]),
        account: non_empty_str(&body["account"]),
        profile,
        binding: body["binding"].as_u64(),
        task,
    })
}

async fn standing_binding(hub: &dyn Hub, turn: &SpentTurn) -> Result<Option<Bound>> {
    let (Seat::Worker { role, repo, issue }, Some(number)) = (&turn.seat, turn.binding) else {
        return Ok(None);
    };
    let task = Task {
        repo: repo.clone(),
        issue: *issue,
    };
    let Ok(name) = task.doc_name() else {
        return Ok(None);
    };
    let Some(doc) = hub.doc_get(&name).await? else {
        return Ok(None);
    };
    let Ok(usage) = serde_json::from_value::<TaskUsage>(doc.value) else {
        tracing::warn!(name, "skipping unreadable task record");
        return Ok(None);
    };
    Ok(usage
        .binding(role, number)
        .filter(|b| b.host == turn.host)
        .cloned())
}

fn newest<'a>(iter: impl Iterator<Item = &'a UsageRecord>) -> Option<&'a UsageRecord> {
    iter.max_by(|a, b| {
        let key = |r: &'a UsageRecord| {
            (
                r.place,
                parse_stamp(&r.collected_at),
                parse_stamp(&r.observed_at),
                &r.account,
            )
        };
        key(a).cmp(&key(b))
    })
}

async fn resolve_account(
    hub: &dyn Hub,
    runtime: Runtime,
    host: &str,
    named: &str,
) -> Result<Option<(String, Option<String>)>> {
    let prefix = format!("doc.usage.account.{runtime}.");
    let forgotten = store::read_forgotten(hub).await?;
    let mut records = Vec::new();
    for name in hub.doc_keys(&prefix).await? {
        let Some(doc) = hub.doc_get(&name).await? else {
            continue;
        };
        let Ok(record) = store::parse_record(&name, doc.value) else {
            tracing::warn!(name, "skipping unreadable usage record");
            continue;
        };
        if !store::is_forgotten(&record, &forgotten) {
            records.push(record);
        }
    }
    let by_login = records
        .iter()
        .filter(|r| r.host == host && r.login.as_deref() == Some(named) && r.replaced_by.is_none());
    if let Some(rec) = newest(by_login) {
        return Ok(Some((rec.account.clone(), rec.profile.clone())));
    }
    let by_profile = records.iter().filter(|r| {
        r.host == host
            && r.login.is_none()
            && r.profile.as_deref() == Some(named)
            && r.replaced_by.is_none()
    });
    if let Some(rec) = newest(by_profile) {
        return Ok(Some((rec.account.clone(), rec.profile.clone())));
    }
    if check_account(named).is_ok() {
        let on_host = records
            .iter()
            .filter(|r| r.account == named && r.host == host);
        let any_host = || newest(records.iter().filter(|r| r.account == named));
        let rec = newest(on_host).or_else(any_host);
        let profile = rec.and_then(|r| r.profile.clone());
        return Ok(Some((named.to_owned(), profile)));
    }
    Ok(None)
}

/// Publish `evt.usage.spent.v1` if `msg` is a validated `evt.bridge.turn` (v2 or v3) ending
/// on a spent allowance and not yet published. Returns `Ok(true)` when a new event was
/// published, `Ok(false)` when the turn was not allowance-spent, was already published, or
/// was skipped with a warning because required fields could not be determined.
pub async fn publish_if_spent(hub: &dyn Hub, msg: &Message) -> Result<bool> {
    let Some(turn) = read_turn(msg) else {
        return Ok(false);
    };
    let id = event_id(&turn.turn_id, &turn.at);
    if hub.fetch(&id).await?.is_some() {
        return Ok(false);
    }
    let bound = if turn.account.is_none() || turn.model.is_none() {
        standing_binding(hub, &turn).await?
    } else {
        None
    };
    let bound_model = bound.as_ref().and_then(|b| b.model.clone());
    let model = turn.model.clone().or(bound_model);
    let Some(model) = model.filter(|m| !m.is_empty()) else {
        warn_skip(&turn.source_id, &turn.turn_id, "missing model");
        return Ok(false);
    };
    let bound_account = bound.as_ref().and_then(|b| b.account.clone());
    let named = turn.account.clone().or(bound_account);
    let Some(named) = named.filter(|a| !a.is_empty()) else {
        warn_skip(&turn.source_id, &turn.turn_id, "missing account");
        return Ok(false);
    };
    let resolved = resolve_account(hub, turn.runtime, &turn.host, &named).await?;
    let Some((account, record_profile)) = resolved else {
        warn_skip(
            &turn.source_id,
            &turn.turn_id,
            "12-hex account fingerprint could not be resolved",
        );
        return Ok(false);
    };
    let profile = turn.profile.or(record_profile);
    let profile = profile.filter(|p| check_profile(p).is_ok());
    let refusal = QuotaRefusal {
        runtime: turn.runtime,
        profile,
        account,
        host: turn.host,
        seat: seat_name(&turn.seat),
        family: turn.family,
        model,
        at: turn.at,
    };
    if let Err(err) = refusal.validate() {
        warn_skip(&turn.source_id, &turn.turn_id, &err.to_string());
        return Ok(false);
    }
    let body = serde_json::to_value(&refusal)?;
    if !schema::accepts("evt.usage.spent.v1", &body) {
        warn_skip(
            &turn.source_id,
            &turn.turn_id,
            "payload does not fit evt.usage.spent.v1",
        );
        return Ok(false);
    }
    let mut draft = Draft::new(SPENT, body).id(id);
    if let Some(task) = turn.task {
        draft = draft.about(About {
            repo: Some(task.repo),
            issue: Some(task.issue),
            ..About::default()
        });
    }
    hub.publish(draft).await?;
    Ok(true)
}
