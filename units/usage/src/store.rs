//! Hub document storage helpers for `doc.usage.account.*`, `doc.usage.label.*` and
//! `doc.usage.forgotten.*`, adapted from v2 `crates/bus/src/usage.rs`.

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use hgl_ai_kit::{
    Doc, Hub, HubError, Revision,
    clock::{parse_stamp, utc_stamp},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::record::{
    UsageLabel, UsageRecord, check_account, check_label, forgotten_doc_name, label_doc_name,
};

const ACCOUNT_PREFIX: &str = "doc.usage.account.";
const LABEL_PREFIX: &str = "doc.usage.label.";
const FORGOTTEN_PREFIX: &str = "doc.usage.forgotten.";

/// Private tombstone marking forgotten keys for an account because `Hub` has no delete.
/// A key stays forgotten while its `doc.usage.account.<key>` `place` is `<=` the stored
/// place; a newer `evt.bridge.account` reading restores visibility automatically.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Forgotten {
    pub keys: BTreeMap<String, u64>,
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

/// The label currently in force for `account`, if any.
pub async fn read_label(hub: &dyn Hub, account: &str) -> Result<Option<String>> {
    check_account(account)?;
    let key = label_doc_name(account);
    match hub.doc_get(&key).await? {
        Some(doc) => {
            let label: UsageLabel =
                serde_json::from_value(doc.value).with_context(|| format!("reading {key}"))?;
            if let Some(l) = &label.label {
                check_label(l)?;
            }
            Ok(label.label)
        }
        None => Ok(None),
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

/// The forgotten-key marker for one account, failing on hub errors or unreadable data.
pub async fn read_forgotten_for(hub: &dyn Hub, account: &str) -> Result<Forgotten> {
    check_account(account)?;
    let key = forgotten_doc_name(account);
    match hub.doc_get(&key).await? {
        Some(doc) => serde_json::from_value(doc.value).with_context(|| format!("reading {key}")),
        None => Ok(Forgotten::default()),
    }
}

pub fn is_record_forgotten(record: &UsageRecord, forgotten: &Forgotten) -> bool {
    forgotten
        .keys
        .get(&record.key())
        .is_some_and(|&place| record.place <= place)
}

pub fn is_forgotten(record: &UsageRecord, forgotten: &BTreeMap<String, Forgotten>) -> bool {
    forgotten
        .get(&record.account)
        .is_some_and(|f| is_record_forgotten(record, f))
}

/// Mark every live `doc.usage.account.*.<account>` record forgotten at its current place.
/// Labels stay in `doc.usage.label.<account>`. Returns the forgotten `<runtime>.<account>` keys.
pub async fn forget_account(hub: &dyn Hub, account: &str) -> Result<Vec<String>> {
    check_account(account)?;
    let existing = hub
        .doc_get(&forgotten_doc_name(account))
        .await?
        .and_then(|d| serde_json::from_value::<Forgotten>(d.value).ok())
        .unwrap_or_default();
    let suffix = format!(".{account}");
    let mut to_forget = BTreeMap::new();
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
        let key = record.key();
        if existing
            .keys
            .get(&key)
            .is_some_and(|&place| record.place <= place)
        {
            continue;
        }
        to_forget.insert(key, record.place);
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
    let record: UsageRecord =
        serde_json::from_value(doc.value).with_context(|| format!("reading {name}"))?;
    record.validate()?;
    if record.doc_name() != name {
        anyhow::bail!("{name} holds record for {}", record.doc_name());
    }
    Ok(Some((record, doc.revision)))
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
    let labels = read_labels(hub).await?;
    let forgotten = read_forgotten(hub).await?;
    let mut records = Vec::new();
    for name in hub.doc_keys(ACCOUNT_PREFIX).await? {
        let Some(doc) = hub.doc_get(&name).await? else {
            continue;
        };
        let Ok(mut record) = serde_json::from_value::<UsageRecord>(doc.value) else {
            tracing::warn!(name, "skipping an unreadable usage record");
            continue;
        };
        if record.validate().is_err() || record.doc_name() != name {
            tracing::warn!(name, "skipping an invalid or mis-keyed usage record");
            continue;
        }
        if is_forgotten(&record, &forgotten) {
            continue;
        }
        record.label = labels.get(&record.account).cloned();
        records.push(record);
    }
    records.sort_by_key(UsageRecord::key);
    Ok(records)
}

/// Whether `other` was reported before `rec` on the same login: an earlier `observed_at`,
/// or the same second with a lower stream `place`. Adapted from v2 `crates/bus/src/usage.rs`.
fn reported_before(old: &UsageRecord, rec: &UsageRecord, own_place: Option<u64>) -> bool {
    match (parse_stamp(&old.observed_at), parse_stamp(&rec.observed_at)) {
        (Some(old_at), Some(new_at)) if old_at == new_at => {
            own_place.is_some_and(|own| old.place < own)
        }
        (Some(old_at), Some(new_at)) => old_at < new_at,
        _ => false,
    }
}

/// Ordering rank for a same-login record observed after `rec`: `(observed_at, unmarked, place)`.
/// Adapted from v2 `crates/bus/src/usage.rs` (hgl-ai#1923).
fn reported_after(
    other: &UsageRecord,
    rec: &UsageRecord,
    own_place: Option<u64>,
) -> Option<(hgl_ai_kit::Time, bool, u64)> {
    let (Some(other_at), Some(rec_at)) = (
        parse_stamp(&other.observed_at),
        parse_stamp(&rec.observed_at),
    ) else {
        return None;
    };
    if other_at > rec_at {
        Some((other_at, other.replaced_by.is_none(), other.place))
    } else if other_at == rec_at
        && other.replaced_by.is_none()
        && own_place.is_some_and(|own| other.place > own)
    {
        Some((other_at, true, other.place))
    } else {
        None
    }
}

fn same_login(a: &UsageRecord, b: &UsageRecord) -> bool {
    a.host == b.host
        && a.runtime == b.runtime
        && a.profile.is_none()
        && b.profile.is_none()
        && a.user == b.user
        && a.login == b.login
}

/// Mark other accounts of the same `(host, runtime, user, login)` (profile-less) as replaced
/// by `rec`, or mark `rec` itself replaced if a newer login is already held. Returns the
/// `<runtime>.<account>` keys marked. Adapted from v2 `Bus::usage_supersede`.
pub async fn supersede(hub: &dyn Hub, rec: &UsageRecord) -> Result<Vec<String>> {
    rec.validate()?;
    let mut marked = Vec::new();
    if rec.profile.is_some() {
        return Ok(marked);
    }
    let forgotten = read_forgotten(hub).await?;
    let own = rec.doc_name();
    let own_place = load_record(hub, &own).await?.and_then(|(held, _)| {
        (held.host == rec.host
            && held.profile.is_none()
            && held.user == rec.user
            && held.login == rec.login
            && held.observed_at == rec.observed_at
            && held.replaced_by.is_none()
            && !is_forgotten(&held, &forgotten))
        .then_some(held.place)
    });

    let prefix = format!("{ACCOUNT_PREFIX}{}.", rec.runtime);
    let mut earlier = Vec::new();
    let mut newest: Option<(hgl_ai_kit::Time, bool, u64, String)> = None;
    for name in hub.doc_keys(&prefix).await? {
        if name == own {
            continue;
        }
        let Some(other) = load_winning_record(hub, &name).await? else {
            continue;
        };
        if is_forgotten(&other, &forgotten)
            || !same_login(&other, rec)
            || other.account == rec.account
        {
            continue;
        }
        if let Some(rank) = reported_after(&other, rec, own_place) {
            if newest
                .as_ref()
                .is_none_or(|best| rank > (best.0, best.1, best.2))
            {
                newest = Some((rank.0, rank.1, rank.2, other.account));
            }
        } else if other.replaced_by.as_deref() != Some(rec.account.as_str())
            && reported_before(&other, rec, own_place)
        {
            earlier.push(name);
        }
    }

    if let Some((_, _, _, replacer)) = newest {
        if own_place.is_some() {
            let updated = update_cas(hub, &own, |doc| {
                let Some(doc) = doc else {
                    return Ok(None);
                };
                let Ok(mut held) = serde_json::from_value::<UsageRecord>(doc.value.clone()) else {
                    return Ok(None);
                };
                if held.validate().is_err()
                    || held.doc_name() != own
                    || held.host != rec.host
                    || held.profile.is_some()
                    || held.user != rec.user
                    || held.login != rec.login
                    || held.observed_at != rec.observed_at
                    || held.replaced_by.is_some()
                {
                    return Ok(None);
                }
                held.replaced_by = Some(replacer.clone());
                Ok(Some(serde_json::to_value(&held)?))
            })
            .await?;
            if updated.is_some() {
                marked.push(rec.key());
            }
        }
        return Ok(marked);
    }

    for name in earlier {
        let updated = update_cas(hub, &name, |doc| {
            let Some(doc) = doc else {
                return Ok(None);
            };
            let Ok(mut old) = serde_json::from_value::<UsageRecord>(doc.value.clone()) else {
                return Ok(None);
            };
            if old.validate().is_err()
                || old.doc_name() != name
                || !same_login(&old, rec)
                || old.account == rec.account
                || old.replaced_by.as_deref() == Some(rec.account.as_str())
                || !reported_before(&old, rec, own_place)
            {
                return Ok(None);
            }
            old.replaced_by = Some(rec.account.clone());
            Ok(Some(serde_json::to_value(&old)?))
        })
        .await?;
        if updated.is_some() {
            let key = name.strip_prefix(ACCOUNT_PREFIX).unwrap_or(&name);
            marked.push(key.to_owned());
        }
    }
    Ok(marked)
}
