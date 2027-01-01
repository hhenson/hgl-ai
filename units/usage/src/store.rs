//! Hub document storage helpers for `doc.usage.account.*`, `doc.usage.label.*` and
//! `doc.usage.forgotten.*`, adapted from v2 `crates/bus/src/usage.rs`.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{Doc, Hub, HubError, Message, Revision, clock::utc_stamp};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::record::{
    Runtime, UsageBucket, UsageLabel, UsageRecord, check_account, check_label, forgotten_doc_name,
    label_doc_name, usage_doc_name,
};
use crate::task::Earlier;
use crate::way;

const ACCOUNT_PREFIX: &str = "doc.usage.account.";
const LABEL_PREFIX: &str = "doc.usage.label.";
const FORGOTTEN_PREFIX: &str = "doc.usage.forgotten.";
pub(crate) const REWRITE_PREFIX: &str = "doc.usage.rewrite.";

/// Private tombstone marking forgotten keys for an account because `Hub` has no delete.
/// A key stays forgotten while its `doc.usage.account.<key>` `place` is `<=` the stored
/// place; a newer `evt.bridge.account` reading restores visibility automatically.
///
/// So does an operator's `rewrite` that the `forget` did not know of (hgl-ai#2985): it
/// keeps the record's place until its own event arrives, and the record names it in
/// `operator`. The write of the record is then the only one that a crash can lose.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Forgotten {
    pub keys: BTreeMap<String, u64>,
    /// The `rewrite` requests forgotten with those keys: held in a record, or journalled
    /// and not finished.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub requests: BTreeSet<String>,
}

/// Update `name` with compare-and-set retries until `transform` returns `Ok(None)`.
pub async fn update_cas<F>(
    hub: &dyn Hub,
    name: &str,
    mut transform: F,
) -> Result<Option<(Doc, Value)>>
where
    F: FnMut(Option<&Doc>) -> Result<Option<Value>>,
{
    loop {
        let current = hub.doc_get(name).await?;
        let Some(next) = transform(current.as_ref())? else {
            return Ok(None);
        };
        let written = match &current {
            None => hub.doc_create(name, next.clone()).await,
            Some(doc) => hub.doc_update(name, next.clone(), doc.revision).await,
        };
        match written {
            Ok(revision) => {
                let doc = Doc {
                    name: name.to_owned(),
                    value: next.clone(),
                    revision,
                    created: hub.clock().now(),
                };
                return Ok(Some((doc, next)));
            }
            Err(HubError::Conflict { .. }) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

/// The label currently in force for `account`, if any. One that cannot be read is none, as
/// in [`read_labels`]: it does not hold up the account's figures.
pub async fn read_label(hub: &dyn Hub, account: &str) -> Result<Option<String>> {
    check_account(account)?;
    let key = label_doc_name(account);
    let Some(doc) = hub.doc_get(&key).await? else {
        return Ok(None);
    };
    match serde_json::from_value::<UsageLabel>(doc.value) {
        Ok(UsageLabel { label, .. }) if label.as_deref().is_none_or(|l| check_label(l).is_ok()) => {
            Ok(label)
        }
        _ => {
            tracing::warn!(
                key,
                "an unreadable usage label is passed over: `hgl-ai usage label {account} LABEL` \
                 sets it again"
            );
            Ok(None)
        }
    }
}

/// Every live label in force, keyed by account fingerprint.
pub async fn read_labels(hub: &dyn Hub) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for key in hub.doc_keys(LABEL_PREFIX).await? {
        let Some(account) = key.strip_prefix(LABEL_PREFIX) else {
            continue;
        };
        let Some(doc) = hub.doc_get(&key).await? else {
            continue;
        };
        let Ok(entry) = serde_json::from_value::<UsageLabel>(doc.value) else {
            tracing::warn!(key, "skipping an unreadable usage label");
            continue;
        };
        if let Some(label) = entry.label {
            out.insert(account.to_owned(), label);
        }
    }
    Ok(out)
}

/// Set or remove (`None`) `account`'s label and update matching `doc.usage.account.*`
/// documents so readers see the change immediately.
pub async fn write_label(hub: &dyn Hub, account: &str, label: Option<&str>) -> Result<()> {
    check_account(account)?;
    if let Some(l) = label {
        check_label(l)?;
    }
    let rec = UsageLabel {
        label: label.map(str::to_owned),
        set_at: utc_stamp(hub.clock().now()),
    };
    let val = serde_json::to_value(&rec)?;
    update_cas(hub, &label_doc_name(account), |_| Ok(Some(val.clone()))).await?;

    let suffix = format!(".{account}");
    for name in hub.doc_keys(ACCOUNT_PREFIX).await? {
        if !name.ends_with(&suffix) {
            continue;
        }
        update_cas(hub, &name, |doc| {
            let Some(doc) = doc else {
                return Ok(None);
            };
            let Ok(mut record) = serde_json::from_value::<UsageRecord>(doc.value.clone()) else {
                return Ok(None);
            };
            if record.account != account || record.label.as_deref() == label {
                return Ok(None);
            }
            record.label = label.map(str::to_owned);
            Ok(Some(serde_json::to_value(&record)?))
        })
        .await?;
    }
    Ok(())
}

/// Give `rec`'s document the label in force, where a `usage label` that ran before the
/// document was there could not (hgl-ai#2987). The label is read after the document: one
/// set later finds the document and updates it, and then this write conflicts or came first.
pub async fn refresh_label(hub: &dyn Hub, rec: &UsageRecord) -> Result<()> {
    let name = rec.doc_name();
    loop {
        let Some((mut held, revision)) = load_record(hub, &name).await? else {
            return Ok(());
        };
        let label = read_label(hub, &rec.account).await?;
        if held.label == label {
            return Ok(());
        }
        held.label = label;
        match hub
            .doc_update(&name, serde_json::to_value(&held)?, revision)
            .await
        {
            Ok(_) => return Ok(()),
            Err(HubError::Conflict { .. }) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

/// The runtimes that have a `doc.usage.account.<runtime>.<account>`, forgotten or not.
pub(crate) async fn runtimes_of(hub: &dyn Hub, account: &str) -> Result<Vec<Runtime>> {
    let keys = hub.doc_keys(ACCOUNT_PREFIX).await?;
    Ok(Runtime::ALL
        .into_iter()
        .filter(|runtime| keys.contains(&usage_doc_name(*runtime, account)))
        .collect())
}

/// All forgotten-key markers, keyed by account fingerprint.
pub async fn read_forgotten(hub: &dyn Hub) -> Result<BTreeMap<String, Forgotten>> {
    let mut out = BTreeMap::new();
    for key in hub.doc_keys(FORGOTTEN_PREFIX).await? {
        let Some(account) = key.strip_prefix(FORGOTTEN_PREFIX) else {
            continue;
        };
        let Some(doc) = hub.doc_get(&key).await? else {
            continue;
        };
        let Ok(entry) = serde_json::from_value::<Forgotten>(doc.value) else {
            tracing::warn!(key, "skipping an unreadable forgotten marker");
            continue;
        };
        out.insert(account.to_owned(), entry);
    }
    Ok(out)
}

/// The forgotten-key marker for one account. One that cannot be read is none, as in
/// [`read_forgotten`]: it does not hold up the account's figures.
pub async fn read_forgotten_for(hub: &dyn Hub, account: &str) -> Result<Forgotten> {
    check_account(account)?;
    let key = forgotten_doc_name(account);
    match hub.doc_get(&key).await? {
        Some(doc) => Ok(serde_json::from_value(doc.value).unwrap_or_else(|_| {
            tracing::warn!(
                key,
                "an unreadable forgotten marker is passed over: `hgl-ai usage forget {account}` \
                 sets it again"
            );
            Forgotten::default()
        })),
        None => Ok(Forgotten::default()),
    }
}

pub fn is_record_forgotten(record: &UsageRecord, forgotten: &Forgotten) -> bool {
    forgotten
        .keys
        .get(&record.key())
        .is_some_and(|&place| record.place <= place)
        && held_requests(record).all(|request| forgotten.requests.contains(request))
}

/// The `rewrite` requests whose figures `record` holds.
pub(crate) fn held_requests(record: &UsageRecord) -> impl Iterator<Item = &String> {
    record
        .operator
        .iter()
        .flat_map(|op| op.windows.iter().map(|w| &w.request))
}

/// The requests of the unfinished `rewrite` journals, by the document that each writes.
async fn pending_rewrites(hub: &dyn Hub) -> Result<BTreeMap<String, BTreeSet<String>>> {
    let mut out = BTreeMap::<_, BTreeSet<_>>::new();
    for key in hub.doc_keys(REWRITE_PREFIX).await? {
        if let Some(doc) = hub.doc_get(&key).await?
            && doc.value["state"] == "pending"
            && let Some(target) = doc.value["target"].as_str()
            && let Some(request) = doc.value["request_id"].as_str()
        {
            out.entry(target.to_owned())
                .or_default()
                .insert(request.to_owned());
        }
    }
    Ok(out)
}

pub fn is_forgotten(record: &UsageRecord, forgotten: &BTreeMap<String, Forgotten>) -> bool {
    forgotten
        .get(&record.account)
        .is_some_and(|f| is_record_forgotten(record, f))
}

/// Mark every live `doc.usage.account.*.<account>` record forgotten at its current place,
/// with the rewrites made on it so far, also one that a stopped service has yet to finish.
/// Labels stay in `doc.usage.label.<account>`. Returns the forgotten `<runtime>.<account>` keys.
pub async fn forget_account(hub: &dyn Hub, account: &str) -> Result<Vec<String>> {
    check_account(account)?;
    let existing = hub
        .doc_get(&forgotten_doc_name(account))
        .await?
        .and_then(|d| serde_json::from_value::<Forgotten>(d.value).ok())
        .unwrap_or_default();
    let pending = pending_rewrites(hub).await?;
    let suffix = format!(".{account}");
    let mut to_forget = BTreeMap::new();
    let mut requests = BTreeSet::new();
    for name in hub.doc_keys(ACCOUNT_PREFIX).await? {
        if !name.ends_with(&suffix) {
            continue;
        }
        let Some(doc) = hub.doc_get(&name).await? else {
            continue;
        };
        let Ok(record) = serde_json::from_value::<UsageRecord>(doc.value) else {
            continue;
        };
        if record.account != account {
            continue;
        }
        let unfinished = pending.get(&name).cloned().unwrap_or_default();
        if is_record_forgotten(&record, &existing) && unfinished.is_subset(&existing.requests) {
            continue;
        }
        requests.extend(held_requests(&record).cloned());
        requests.extend(unfinished);
        to_forget.insert(record.key(), record.place);
    }
    if to_forget.is_empty() {
        return Ok(Vec::new());
    }
    let gone: Vec<String> = to_forget.keys().cloned().collect();
    update_cas(hub, &forgotten_doc_name(account), |doc| {
        let mut marker = doc
            .and_then(|d| serde_json::from_value::<Forgotten>(d.value.clone()).ok())
            .unwrap_or_default();
        for (key, place) in &to_forget {
            marker
                .keys
                .entry(key.clone())
                .and_modify(|p| *p = (*p).max(*place))
                .or_insert(*place);
        }
        marker.requests.extend(requests.iter().cloned());
        Ok(Some(json!(marker)))
    })
    .await?;
    Ok(gone)
}

/// Load one `doc.usage.account.*` document if present and valid.
pub async fn load_record(hub: &dyn Hub, name: &str) -> Result<Option<(UsageRecord, Revision)>> {
    let Some(doc) = hub.doc_get(name).await? else {
        return Ok(None);
    };
    Ok(Some((parse_record(name, doc.value)?, doc.revision)))
}

/// `value` as the record that the document `name` has to hold. The error names the way past
/// one that is not.
pub(crate) fn parse_record(name: &str, value: Value) -> Result<UsageRecord> {
    let read = || -> Result<UsageRecord> {
        let record: UsageRecord = serde_json::from_value(value)?;
        record.validate()?;
        ensure!(
            record.doc_name() == name,
            "it holds the record of {}",
            record.key()
        );
        Ok(record)
    };
    read().with_context(|| {
        let key = name.strip_prefix(ACCOUNT_PREFIX).unwrap_or(name);
        format!("{name} cannot be read: {}", way::past_unreadable(key))
    })
}

/// Fields that hold no work off an account by themselves: a rewrite goes on without one that
/// cannot be read. It sets a reached limit aside in any case.
const DROPPABLE: [&str; 5] = ["label", "plan", "unparsed", "forecast", "limit_reached"];

/// The record of the document `name` without what cannot be read of it, where that is in the
/// windows `named`, which the operator gives anew, or in a field of [`DROPPABLE`]. Every other
/// hold and spent window is as it was. `Err`: more than that cannot be read.
fn mend(name: &str, mut value: Value, named: &[UsageBucket]) -> Result<UsageRecord> {
    let kept = |entry: &Value| {
        !named
            .iter()
            .any(|b| entry["scope"] == b.scope.as_str() && entry["window"] == b.window.as_str())
    };
    for list in ["/buckets", "/exhaustion", "/operator/windows"] {
        if let Some(Value::Array(entries)) = value.pointer_mut(list) {
            entries.retain(kept);
        }
    }
    let mut dropped = Vec::new();
    if let Some(fields) = value.as_object_mut() {
        for field in DROPPABLE {
            dropped.extend(fields.remove(field).map(|held| (field, held)));
        }
    }
    let mut record = parse_record(name, value.clone())?;
    for (field, held) in dropped {
        let mut with = value.clone();
        with[field] = held;
        if let Ok(read) = parse_record(name, with.clone()) {
            (value, record) = (with, read);
        }
    }
    Ok(record)
}

/// What a `rewrite` of the windows `named` starts from, where the document `name` holds
/// `value`. The inner `Err` refuses the rewrite: what else holds the account is not known.
pub(crate) async fn rewrite_start(
    hub: &dyn Hub,
    name: &str,
    value: &Value,
    named: &[UsageBucket],
) -> Result<Result<UsageRecord, String>> {
    let read = parse_record(name, value.clone()).or_else(|_| mend(name, value.clone(), named));
    match read {
        Ok(record) => rewrite_base(hub, &record).await.map(Ok),
        Err(why) => Ok(Err(format!("{why:#}"))),
    }
}

/// Read one `doc.usage.account.*` document, propagating hub errors and skipping only
/// unreadable, invalid or mis-keyed records (matching v2 `Bus::usage_supersede`).
async fn load_winning_record(hub: &dyn Hub, name: &str) -> Result<Option<UsageRecord>> {
    let Some(doc) = hub.doc_get(name).await? else {
        return Ok(None);
    };
    let Ok(record) = serde_json::from_value::<UsageRecord>(doc.value) else {
        tracing::warn!(name, "skipping an unreadable usage record");
        return Ok(None);
    };
    if record.validate().is_err() || record.doc_name() != name {
        tracing::warn!(name, "skipping an invalid or mis-keyed usage record");
        return Ok(None);
    }
    Ok(Some(record))
}

/// Every non-forgotten usage record ordered by `<runtime>.<account>`, with live labels applied.
pub async fn read_records(hub: &dyn Hub) -> Result<Vec<UsageRecord>> {
    Ok(read_all(hub).await?.0)
}

/// [`read_records`], and the `<runtime>.<account>` of each document that cannot be read.
pub(crate) async fn read_all(hub: &dyn Hub) -> Result<(Vec<UsageRecord>, Vec<String>)> {
    let labels = read_labels(hub).await?;
    let forgotten = read_forgotten(hub).await?;
    let (mut records, mut unreadable) = (Vec::new(), Vec::new());
    for name in hub.doc_keys(ACCOUNT_PREFIX).await? {
        let Some(doc) = hub.doc_get(&name).await? else {
            continue;
        };
        let Ok(mut record) = parse_record(&name, doc.value) else {
            unreadable.extend(name.strip_prefix(ACCOUNT_PREFIX).map(str::to_owned));
            continue;
        };
        if is_forgotten(&record, &forgotten) {
            continue;
        }
        record.label = labels.get(&record.account).cloned();
        records.push(record);
    }
    records.sort_by_key(UsageRecord::key);
    Ok((records, unreadable))
}

fn same_login(a: &UsageRecord, b: &UsageRecord) -> bool {
    a.host == b.host
        && a.runtime == b.runtime
        && a.profile.is_none()
        && b.profile.is_none()
        && a.user == b.user
        && a.login == b.login
}

/// The other accounts that `rec`'s login has reported, without the forgotten ones.
async fn login_siblings(
    hub: &dyn Hub,
    rec: &UsageRecord,
    forgotten: &BTreeMap<String, Forgotten>,
) -> Result<Vec<UsageRecord>> {
    let own = rec.doc_name();
    let mut out = Vec::new();
    for name in hub
        .doc_keys(&format!("{ACCOUNT_PREFIX}{}.", rec.runtime))
        .await?
    {
        if name != own
            && let Some(other) = load_winning_record(hub, &name).await?
            && same_login(&other, rec)
            && !is_forgotten(&other, forgotten)
        {
            out.push(other);
        }
    }
    Ok(out)
}

/// The account that the login reported after `rec`, if any. A marked one is left out: the
/// login has left it, and its place may be that of a rewrite and not of a report.
fn reported_after<'a>(rec: &UsageRecord, siblings: &'a [UsageRecord]) -> Option<&'a UsageRecord> {
    siblings
        .iter()
        .filter(|other| other.place > rec.place && other.replaced_by.is_none())
        .max_by_key(|other| other.place)
}

/// What an operator's `rewrite` starts from: `record` as held or, where it was forgotten,
/// without the holds, exhaustion and forecast that were forgotten with it. Its windows and
/// its reached limit stay (also one that a forgotten hold had set aside), so that the
/// coordinator can judge the account and the rewrite can set the limit aside. `supersede` passes over a forgotten record, so an account that
/// its login has left since then is marked here.
pub async fn rewrite_base(hub: &dyn Hub, record: &UsageRecord) -> Result<UsageRecord> {
    let mut base = record.clone();
    let forgotten = read_forgotten(hub).await?;
    if is_forgotten(record, &forgotten) {
        if let Some(limit) = base
            .operator
            .take()
            .and_then(|mut op| op.limit_reached.pop())
        {
            base.limit_reached.get_or_insert(limit.limit);
        }
        base.exhaustion.clear();
        base.forecast.clear();
        if base.replaced_by.is_none() {
            let siblings = login_siblings(hub, record, &forgotten).await?;
            base.replaced_by = reported_after(record, &siblings).map(|r| r.account.clone());
        }
    }
    Ok(base)
}

/// Mark other accounts of the same `(host, runtime, user, login)` (profile-less) as replaced
/// by `rec`, or mark `rec` itself replaced if the login reported another account later.
/// "Later" is the stream place, never the sender's `observed_at` (hgl-ai#2984): an account
/// that the login returns to can carry an older observation than the one it left. Returns
/// the `<runtime>.<account>` keys marked. Adapted from v2 `Bus::usage_supersede`.
pub async fn supersede(hub: &dyn Hub, rec: &UsageRecord) -> Result<Vec<String>> {
    rec.validate()?;
    if rec.profile.is_some() {
        return Ok(Vec::new());
    }
    let forgotten = read_forgotten(hub).await?;
    let own = rec.doc_name();
    // Only a record that is still held, and not yet left by its login, marks or is marked.
    let is_held = |held: &UsageRecord| {
        same_login(held, rec) && held.place == rec.place && held.replaced_by.is_none()
    };
    if !load_record(hub, &own)
        .await?
        .is_some_and(|(held, _)| is_held(&held) && !is_forgotten(&held, &forgotten))
    {
        return Ok(Vec::new());
    }

    let is_earlier = |other: &UsageRecord| {
        same_login(other, rec)
            && other.place < rec.place
            && other.replaced_by.as_deref() != Some(rec.account.as_str())
    };
    let siblings = login_siblings(hub, rec, &forgotten).await?;
    let (targets, replacer) = match reported_after(rec, &siblings) {
        Some(later) => (vec![rec], later.account.clone()),
        None => (
            siblings.iter().filter(|other| is_earlier(other)).collect(),
            rec.account.clone(),
        ),
    };
    let mut marked = Vec::new();
    for target in targets {
        let name = target.doc_name();
        let updated = update_cas(hub, &name, |doc| {
            let Some(doc) = doc else {
                return Ok(None);
            };
            let Ok(mut held) = serde_json::from_value::<UsageRecord>(doc.value.clone()) else {
                return Ok(None);
            };
            let still = if name == own {
                is_held(&held)
            } else {
                is_earlier(&held)
            };
            if held.validate().is_err() || held.doc_name() != name || !still {
                return Ok(None);
            }
            held.replaced_by = Some(replacer.clone());
            Ok(Some(serde_json::to_value(&held)?))
        })
        .await?;
        if updated.is_some() {
            marked.push(target.key());
        }
    }
    Ok(marked)
}

pub(crate) async fn load<T: DeserializeOwned + Default>(
    hub: &dyn Hub,
    name: &str,
) -> Result<(Option<Doc>, T)> {
    let doc = hub.doc_get(name).await?;
    let value = match &doc {
        Some(doc) => {
            serde_json::from_value(doc.value.clone()).with_context(|| format!("reading {name}"))?
        }
        None => T::default(),
    };
    Ok((doc, value))
}

/// Write `value` over `held` where it differs, returning the resulting KV revision.
/// Returns `Ok(None)` on CAS conflict.
pub(crate) async fn put_rev(
    hub: &dyn Hub,
    name: &str,
    held: Option<&Doc>,
    value: Value,
) -> Result<Option<u64>> {
    let written = match held {
        Some(doc) if doc.value == value => return Ok(Some(doc.revision.0)),
        Some(doc) => hub.doc_update(name, value, doc.revision).await,
        None => hub.doc_create(name, value).await,
    };
    match written {
        Ok(rev) => Ok(Some(rev.0)),
        Err(HubError::Conflict { .. }) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Replay the retained events once, recording the history marker after the last fold.
pub(crate) async fn count_history<T, F>(
    hub: &dyn Hub,
    marker: &str,
    kinds: &[&str],
    read: impl Fn(&Message) -> Result<Option<T>, String>,
    count: impl Fn(T) -> F,
) -> Result<()>
where
    F: Future<Output = Result<Result<(), String>>> + Send,
{
    if hub.doc_get(marker).await?.is_some() {
        return Ok(());
    }
    let mut earlier = Earlier::open(hub, kinds).await?;
    while let Some(msg) = earlier.next(hub).await? {
        let id = &msg.env.id;
        let counted = match read(&msg) {
            Ok(Some(change)) => count(change).await,
            Ok(None) => continue,
            Err(why) => Ok(Err(why)),
        };
        match counted {
            Ok(Ok(())) => {}
            Ok(Err(why)) => tracing::warn!(id, why, "an earlier event is refused"),
            Err(e) if e.is::<HubError>() => return Err(e),
            Err(e) => tracing::warn!(id, "an earlier event is not counted: {e:#}"),
        }
    }
    if earlier.gone > 0 || earlier.unread > 0 {
        tracing::warn!(
            marker,
            gone = earlier.gone,
            unread = earlier.unread,
            "earlier events could not be counted: the hub no longer holds them, or they cannot be read"
        );
    }
    match hub
        .doc_create(marker, json!({ "through": earlier.tail.seq }))
        .await
    {
        Ok(_) | Err(HubError::Conflict { .. }) => Ok(()),
        Err(e) => Err(e.into()),
    }
}
