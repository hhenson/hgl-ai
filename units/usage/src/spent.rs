//! Quota refusals (`evt.usage.spent.v1`), adapted from v2's
//! `crates/proto/src/usage.rs::QuotaRefusal` and `crates/proto/src/events.rs::Event::for_refusal`.
//!
//! When `evt.bridge.turn` (v2 or v3) reports an `allowance-spent` turn ending, usage resolves
//! the 12-hex vendor account fingerprint from standing binding/account records tied to the
//! turn and publishes `evt.usage.spent.v1` idempotently under a deterministic event id.

use anyhow::{Result, bail};
use futures::StreamExt;
use hgl_ai_kit::clock::parse_stamp;
use hgl_ai_kit::hub::{is_host, is_seat};
use hgl_ai_kit::{About, Draft, Hub, HubError, Message, Place, Revision, Seat, StreamState, Time};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::num::NonZeroU32;
use std::sync::Arc;

use crate::record::{Runtime, UsageRecord, check_account, check_profile, check_stamp};
use crate::task::{Bound, Earlier, Task, TaskUsage};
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
/// `evt.usage.spent.v1`. When `<role|name>-<issue>` exceeds 32 bytes, a bounded
/// `<prefix>_<16-hex>` token hashed from the canonical seat key preserves distinctions.
fn seat_name(seat: &Seat) -> String {
    let bounded = |base: &str| {
        let key = seat.key().unwrap_or_else(|_| seat.written());
        let digest = format!("{:x}", Sha256::digest(key));
        let prefix: String = base.chars().take(15).collect();
        format!("{prefix}_{}", &digest[..16])
    };
    match seat {
        Seat::Control { name } => name.clone(),
        Seat::Worker { role, issue, .. } => {
            let candidate = format!("{role}-{issue}");
            if is_seat(&candidate) {
                candidate
            } else {
                bounded(role)
            }
        }
        Seat::Topic { name, issue, .. } => {
            let candidate = format!("{name}-{issue}");
            if is_seat(&candidate) {
                candidate
            } else {
                bounded(name)
            }
        }
    }
}

struct SpentTurn {
    source_id: String,
    place: u64,
    turn_id: String,
    runtime: Runtime,
    host: String,
    seat: Seat,
    family: String,
    started_at: String,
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
    let started = body["started_at"].as_str();
    let Some(started_at) = started.filter(|s| check_stamp(s).is_ok()) else {
        warn_skip(id, turn_id, "missing or invalid started_at timestamp");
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
        place: msg.place.seq,
        turn_id: turn_id.to_owned(),
        runtime,
        host: host.to_owned(),
        seat,
        family: family.to_owned(),
        started_at: started_at.to_owned(),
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

async fn resolve_account(
    hub: &dyn Hub,
    turn: &SpentTurn,
    named: &str,
) -> Result<Option<(String, Option<String>)>> {
    let Some(started) = parse_stamp(&turn.started_at) else {
        return Ok(None);
    };
    let Some(ended) = parse_stamp(&turn.at) else {
        return Ok(None);
    };
    let prefix = format!("doc.usage.account.{}.", turn.runtime);
    let forgotten = store::read_forgotten(hub).await?;
    let mut by_login = Vec::new();
    let mut by_profile = Vec::new();
    for name in hub.doc_keys(&prefix).await? {
        let Some(doc) = hub.doc_get(&name).await? else {
            continue;
        };
        let Ok(record) = store::parse_record(&name, doc.value) else {
            tracing::warn!(name, "skipping unreadable usage record");
            continue;
        };
        if record.host != turn.host {
            continue;
        }
        if record.login.as_deref() == Some(named) {
            by_login.push(record);
        } else if record.login.is_none() && record.profile.as_deref() == Some(named) {
            by_profile.push(record);
        }
    }
    let matching = if !by_login.is_empty() {
        by_login
    } else {
        by_profile
    };
    if matching.is_empty() {
        return Ok(None);
    }
    // If any standing record for this login moved past the turn's EVT place, standing
    // documents alone cannot prove which account was active when the turn ran.
    if matching.iter().any(|r| r.place > turn.place) {
        return Ok(None);
    }
    let active: Vec<&UsageRecord> = matching
        .iter()
        .filter(|r| r.replaced_by.is_none() && !store::is_forgotten(r, &forgotten))
        .collect();
    if active.len() != 1 {
        return Ok(None);
    }
    let limit = started.min(ended);
    let stamps_before = |r: &UsageRecord| {
        parse_stamp(&r.observed_at).is_some_and(|t| t < limit)
            && parse_stamp(&r.collected_at).is_some_and(|t| t < limit)
    };
    // Require strict pre-start evidence on every standing record for this login: stamps
    // have second precision, and another login sharing the previous vendor account can
    // overwrite its document's host/login so only the replacement record still matches.
    if !matching.iter().all(stamps_before) {
        return Ok(None);
    }
    let rec = active[0];
    Ok(Some((rec.account.clone(), rec.profile.clone())))
}

/// An uncertain send can only be after the tail sampled before publication.
#[derive(Serialize, Deserialize)]
struct Receipt {
    stream: Time,
    after: u64,
    sent: bool,
}

fn receipt_name(id: &str) -> String {
    format!("doc.usage.spent-receipt.{id}")
}

const HISTORY: &str = "doc.usage.spent-history";

/// The previous version can still publish after startup. Extend the import
/// through a fixed tail on a miss, without waiting for a quiet event stream.
pub(crate) async fn migrate(hub: &dyn Hub) -> Result<StreamState> {
    let cursor = hub.doc_get(HISTORY).await?;
    let state = hub.stream_state(SPENT).await?;
    let stream = state.created;
    let after = cursor
        .as_ref()
        .filter(|doc| doc.value["stream"] == json!(stream))
        .and_then(|doc| doc.value["through"].as_u64());
    if after == Some(state.last) {
        return Ok(state);
    }
    let mut earlier = refusals(&state, after.unwrap_or_default());
    while let Some(msg) = earlier.next(hub).await? {
        if !msg.env.id.starts_with("allowance-spent-") {
            continue;
        }
        let key = receipt_name(&msg.env.id);
        let receipt = Receipt {
            stream,
            after: msg.place.seq - 1,
            sent: true,
        };
        loop {
            let held = hub.doc_get(&key).await?;
            // Check after taking the revision. A replacement's receipt
            // written after this check will instead lose us the CAS.
            anyhow::ensure!(
                hub.stream_state(SPENT).await?.created == stream,
                "event stream replaced during spent migration"
            );
            if held.as_ref().is_some_and(|doc| {
                doc.value["stream"] == json!(stream) && doc.value["sent"] == true
            }) || store::put_rev(hub, &key, held.as_ref(), json!(receipt))
                .await?
                .is_some()
            {
                break;
            }
        }
    }
    anyhow::ensure!(
        hub.stream_state(SPENT).await?.created == stream,
        "event stream replaced during spent migration"
    );
    store::put_rev(
        hub,
        HISTORY,
        cursor.as_ref(),
        json!({"stream":stream,"through":state.last}),
    )
    .await?;
    Ok(state)
}

fn refusals(state: &StreamState, after: u64) -> Earlier {
    Earlier::between(&[SPENT], after, Place::new(&state.stream, state.last))
}

/// A retry may have published anywhere after the reservation. Only a matching
/// spent event confirms it. An unreadable range cannot authorize a second send.
async fn confirmed(hub: &dyn Hub, state: &StreamState, after: u64, id: &str) -> Result<bool> {
    let mut earlier = refusals(state, after);
    while let Some(msg) = earlier.next(hub).await? {
        if msg.env.id == id {
            return Ok(true);
        }
    }
    anyhow::ensure!(
        earlier.gone == 0 && earlier.unread == 0,
        "cannot confirm spent publication {id} after {after}"
    );
    Ok(false)
}

async fn sent(hub: &dyn Hub, id: &str, stream: Time) -> Result<bool> {
    Ok(hub
        .doc_get(&receipt_name(id))
        .await?
        .is_some_and(|doc| doc.value["stream"] == json!(stream) && doc.value["sent"] == true))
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
    if sent(hub, &id, hub.stream_state(SPENT).await?.created).await? {
        return Ok(false);
    }
    let Some(event) = prepare(hub, &turn, &id).await? else {
        return Ok(false);
    };
    publish(hub, &id, &event, None).await
}

async fn publish(hub: &dyn Hub, id: &str, event: &Draft, origin: Option<Time>) -> Result<bool> {
    let key = receipt_name(id);
    let mut published = false;
    let mut retry = false;
    loop {
        if retry {
            // The watch schedules queued work. Only a standalone caller
            // retries inline, since it has no durable queue.
            anyhow::ensure!(origin.is_none(), "spent publication contended for {id}");
            tokio::task::yield_now().await;
        }
        retry = true;
        let held = hub.doc_get(&key).await?;
        let mut state = hub.stream_state(SPENT).await?;
        if origin.is_some_and(|stream| stream != state.created) {
            return Ok(published);
        }
        let receipt = held
            .as_ref()
            .map(|doc| serde_json::from_value::<Receipt>(doc.value.clone()))
            .transpose()?;
        if let Some(receipt) = receipt.filter(|r| r.stream == state.created) {
            if receipt.sent {
                return Ok(published);
            }
            if confirmed(hub, &state, receipt.after, id).await? {
                let done = Receipt {
                    sent: true,
                    ..receipt
                };
                if store::put_rev(hub, &key, held.as_ref(), json!(done))
                    .await?
                    .is_some()
                {
                    return Ok(published);
                }
                continue;
            }
        } else {
            // Reserve exactly the tail we verified, even if more events
            // arrived during import. A receipt imported here defeats our CAS.
            let through = migrate(hub).await?;
            if through.created != state.created {
                continue;
            }
            state = through;
        }
        let pending = Receipt {
            stream: state.created,
            after: state.last,
            sent: false,
        };
        let Some(rev) = store::put_rev(hub, &key, held.as_ref(), json!(pending)).await? else {
            continue;
        };
        // Even a retry may be delayed past the duplicate window.
        let send = event.clone().expected_events_tail(state.last);
        let sent = match hub.publish(send).await {
            Ok(sent) => sent,
            Err(HubError::Conflict { .. }) => continue,
            Err(e) => return Err(e.into()),
        };
        if hub.stream_state(SPENT).await?.created != state.created {
            continue;
        }
        published |= !sent.duplicate;
        let done = Receipt {
            sent: true,
            ..pending
        };
        match hub.doc_update(&key, json!(done), Revision(rev)).await {
            Ok(_) => return Ok(published),
            Err(HubError::Conflict { .. }) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

async fn prepare(hub: &dyn Hub, turn: &SpentTurn, id: &str) -> Result<Option<Draft>> {
    let bound = if turn.account.is_none() || turn.model.is_none() {
        standing_binding(hub, turn).await?
    } else {
        None
    };
    let bound_model = bound.as_ref().and_then(|b| b.model.clone());
    let model = turn.model.clone().or(bound_model);
    let Some(model) = model.filter(|m| !m.is_empty()) else {
        warn_skip(&turn.source_id, &turn.turn_id, "missing model");
        return Ok(None);
    };
    let bound_account = bound.as_ref().and_then(|b| b.account.clone());
    let named = turn.account.clone().or(bound_account);
    let Some(named) = named.filter(|a| !a.is_empty()) else {
        warn_skip(&turn.source_id, &turn.turn_id, "missing account");
        return Ok(None);
    };
    let resolved = resolve_account(hub, turn, &named).await?;
    let Some((account, record_profile)) = resolved else {
        warn_skip(
            &turn.source_id,
            &turn.turn_id,
            "12-hex account fingerprint could not be resolved",
        );
        return Ok(None);
    };
    let profile = turn.profile.clone().or(record_profile);
    let profile = profile.filter(|p| check_profile(p).is_ok());
    let refusal = QuotaRefusal {
        runtime: turn.runtime,
        profile,
        account,
        host: turn.host.clone(),
        seat: seat_name(&turn.seat),
        family: turn.family.clone(),
        model,
        at: turn.at.clone(),
    };
    if let Err(err) = refusal.validate() {
        warn_skip(&turn.source_id, &turn.turn_id, &err.to_string());
        return Ok(None);
    }
    let body = serde_json::to_value(&refusal)?;
    if !schema::accepts("evt.usage.spent.v1", &body) {
        warn_skip(
            &turn.source_id,
            &turn.turn_id,
            "payload does not fit evt.usage.spent.v1",
        );
        return Ok(None);
    }
    let mut draft = Draft::new(SPENT, body).id(id);
    if let Some(task) = &turn.task {
        draft = draft.about(About {
            repo: Some(task.repo.clone()),
            issue: Some(task.issue),
            ..About::default()
        });
    }
    Ok(Some(draft))
}

const PENDING: &str = "doc.usage.spent-pending.";

#[derive(Serialize, Deserialize)]
struct Pending {
    stream: Time,
    body: Value,
    about: Option<About>,
}

/// Resolve the login while handling the turn. A later account change must
/// not change the refusal, even if another instance finishes publication.
pub(crate) async fn enqueue(hub: &dyn Hub, msg: &Message) -> Result<()> {
    let Some(turn) = read_turn(msg) else {
        return Ok(());
    };
    let id = event_id(&turn.turn_id, &turn.at);
    let name = format!("{PENDING}{id}");
    let stream = hub.stream_state(SPENT).await?.created;
    // The publisher marks the receipt sent before deleting the queue
    // entry. Read in the opposite order so a handoff cannot hide both.
    let mut held = hub.doc_get(&name).await?;
    if held
        .as_ref()
        .is_some_and(|doc| doc.value["stream"] == json!(stream))
        || sent(hub, &id, stream).await?
    {
        return Ok(());
    }
    let Some(event) = prepare(hub, &turn, &id).await? else {
        return Ok(());
    };
    let pending = Pending {
        stream,
        body: event.body,
        about: event.about,
    };
    while hub.stream_state(SPENT).await?.created == stream {
        if store::put_rev(hub, &name, held.as_ref(), json!(pending))
            .await?
            .is_some()
        {
            break;
        }
        held = hub.doc_get(&name).await?;
        if held
            .as_ref()
            .is_some_and(|doc| doc.value["stream"] == json!(stream))
        {
            break;
        }
    }
    Ok(())
}

async fn deliver(hub: &dyn Hub, name: &str) -> Result<()> {
    let Some(doc) = hub.doc_get(name).await? else {
        return Ok(());
    };
    let pending: Pending = serde_json::from_value(doc.value)?;
    let id = name.strip_prefix(PENDING).expect("watched prefix");
    let mut event = Draft::new(SPENT, pending.body).id(id);
    event.about = pending.about;
    publish(hub, id, &event, Some(pending.stream)).await?;
    match hub.doc_delete(name, doc.revision).await {
        Ok(()) | Err(HubError::Conflict { .. }) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// A new watch includes outstanding work. Reopen on failure so no
/// redelivery of the source turn is needed after an interrupted send.
async fn watch(hub: &dyn Hub, delay: chrono::Duration) -> Result<()> {
    let mut changes = hub.doc_watch_all(PENDING).await?;
    let clock = hub.clock();
    // Keep the watch cursor even when a delivery takes longer than the
    // retry delay. Each failed name has its own due time and rejoins at
    // the back, leaving the unread snapshot available between attempts.
    let mut retries = VecDeque::<(Time, String)>::new();
    loop {
        let change = if let Some((at, _)) = retries.front() {
            tokio::select! {
                () = clock.until(*at) => None,
                next = changes.next() => Some(next),
            }
        } else {
            Some(changes.next().await)
        };
        let name = match change {
            Some(Some(doc)) => {
                let doc = doc?;
                if doc.is_deleted() {
                    continue;
                }
                doc.name
            }
            Some(None) => bail!("spent watch ended"),
            None => retries.pop_front().expect("due retry").1,
        };
        if let Err(error) = deliver(hub, &name).await {
            tracing::warn!(%name, %error, "retrying pending quota refusal");
            retries.push_back((clock.now() + delay, name));
        }
    }
}

pub(crate) struct Publisher(tokio::task::JoinHandle<()>);

pub(crate) fn default_retry() -> NonZeroU32 {
    NonZeroU32::new(30).unwrap()
}

impl Publisher {
    pub(crate) fn start(hub: Arc<dyn Hub>, retry: NonZeroU32) -> Self {
        Self(tokio::spawn(async move {
            let clock = hub.clock();
            let delay = chrono::Duration::seconds(i64::from(retry.get()));
            loop {
                if let Err(error) = watch(hub.as_ref(), delay).await {
                    tracing::warn!(%error, "reopening quota refusal watch");
                    clock.until(clock.now() + delay).await;
                }
            }
        }))
    }
}

impl Drop for Publisher {
    fn drop(&mut self) {
        self.0.abort();
    }
}
