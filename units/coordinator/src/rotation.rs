//! Account rotation, from routing/rotation.rs. A login identifies the account on
//! its serving host. A guard supplies the collection age and the windows to gate.
use crate::{Account, Cause, Refusal};
use hgl_ai_kit::{Time, clock::parse_stamp};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Deserialize)]
pub struct UsageRecord {
    pub place: u64,
    pub runtime: String,
    pub account: String,
    pub host: String,
    pub login: Option<String>,
    pub user: Option<String>,
    pub observed_at: String,
    pub collected_at: String,
    pub replaced_by: Option<String>,
    pub limit_reached: Option<String>,
    pub buckets: Vec<Bucket>,
    #[serde(default)]
    pub exhaustion: Vec<Exhaustion>,
}
#[derive(Debug, Deserialize)]
pub struct Bucket {
    pub scope: String,
    pub window: String,
    pub used_pct: f64,
}
#[derive(Debug, Deserialize)]
pub struct Exhaustion {
    scope: String,
    resets_at: String,
}
#[derive(Debug, Default, Deserialize)]
pub struct Policy {
    pub guards: BTreeMap<String, Guard>,
    #[serde(default)]
    reservations: Vec<Reservation>,
}
#[derive(Debug, Deserialize)]
struct Reservation {
    runtime: String,
    account: String,
    since: String,
    until: Option<String>,
}
#[derive(Debug, Deserialize)]
pub struct Guard {
    runtime: String,
    profile: String,
    model: String,
    account: String,
    max_age_s: i64,
    limits: Vec<Limit>,
}
#[derive(Debug, Deserialize)]
struct Limit {
    scope: String,
    window: String,
    stop_at_pct: Option<f64>,
}

fn used(buckets: impl Iterator<Item = f64>) -> Result<f64, Refusal> {
    let mut used: Option<f64> = None;
    for pct in buckets {
        if !pct.is_finite() || !(0.0..=100.0).contains(&pct) {
            return Err(Refusal::new(Cause::Unread, "invalid usage"));
        }
        used = Some(used.map_or(pct, |u| u.max(pct)));
    }
    used.ok_or_else(|| Refusal::new(Cause::Unread, "no collected usage"))
}

impl Policy {
    /// When the next stop ends with no new reading: a spent window's reset,
    /// or the end of a reservation.
    pub(crate) fn next_release(&self, records: &[UsageRecord], now: Time) -> Option<Time> {
        let resets = records.iter().flat_map(|r| &r.exhaustion);
        let resets = resets.map(|e| e.resets_at.as_str());
        let ends = self.reservations.iter().filter_map(|r| r.until.as_deref());
        resets
            .chain(ends)
            .filter_map(parse_stamp)
            .filter(|t| *t > now)
            .min()
    }

    /// Return the fullest applicable bucket, for ordering accounts that pass.
    pub(crate) fn profile_usage(
        &self,
        login: &str,
        account: &Account,
        model: &str,
        records: &[UsageRecord],
        now: Time,
    ) -> Result<f64, Refusal> {
        let record = records
            .iter()
            .filter(|r| {
                r.host == account.host
                    && r.runtime == account.runtime
                    && r.user.as_ref() == Some(&account.user)
                    && r.login.as_deref() == Some(login)
                    && r.replaced_by.is_none()
            })
            .max_by_key(|r| {
                (
                    r.place,
                    parse_stamp(&r.collected_at),
                    parse_stamp(&r.observed_at),
                    &r.account,
                )
            })
            .ok_or_else(|| Refusal::new(Cause::Unread, "no collected usage"))?;
        let stale = || Refusal::new(Cause::Unread, "usage reading is stale");
        let observed = parse_stamp(&record.observed_at).ok_or_else(stale)?;
        let collected = parse_stamp(&record.collected_at).ok_or_else(stale)?;
        if observed > collected || collected > now {
            return Err(stale());
        }
        if self.reservations.iter().any(|r| {
            r.runtime == record.runtime
                && r.account == record.account
                && parse_stamp(&r.since).is_none_or(|t| t <= now)
                && r.until
                    .as_deref()
                    .and_then(parse_stamp)
                    .is_none_or(|t| now < t)
        }) {
            return Err(Refusal::new(Cause::Reserved, "account reserved"));
        }
        let exhausted = |scope: &str| {
            record
                .exhaustion
                .iter()
                .any(|e| e.scope == scope && parse_stamp(&e.resets_at).is_none_or(|t| now < t))
        };
        if record.limit_reached.is_some() || exhausted("all") || exhausted(model) {
            return Err(Refusal::new(Cause::Spent, "account spent"));
        }
        let guards = || {
            self.guards
                .values()
                .filter(|g| g.profile == login && g.runtime == record.runtime && g.model == model)
        };
        for guard in guards() {
            if guard.account != record.account
                || (now - observed).num_seconds() > guard.max_age_s
                || (now - collected).num_seconds() > guard.max_age_s
            {
                return Err(stale());
            }
            for limit in &guard.limits {
                let pct = used(
                    record
                        .buckets
                        .iter()
                        .filter(|b| b.scope == limit.scope && b.window == limit.window)
                        .map(|b| b.used_pct),
                )?;
                if exhausted(&limit.scope) || pct >= 100.0 {
                    return Err(Refusal::new(Cause::Spent, "account spent"));
                }
                if let Some(stop) = limit.stop_at_pct
                    && pct >= stop
                {
                    let why = format!(
                        "{} {} is {pct}% used (rotation limit {stop}%)",
                        limit.scope, limit.window
                    );
                    return Err(Refusal::new(Cause::Stop, why));
                }
            }
        }
        // A vendor may report a model under a scope of its own (AGY: `gemini`).
        // Only a guard says which scope holds the model.
        let applies = |scope: &str| {
            scope == "all"
                || scope == model
                || guards().any(|g| g.limits.iter().any(|l| l.scope == scope))
        };
        let mut counted = record
            .buckets
            .iter()
            .filter(|b| applies(&b.scope))
            .map(|b| b.used_pct)
            .peekable();
        if counted.peek().is_none() && !record.buckets.is_empty() {
            let scopes: BTreeSet<_> = record.buckets.iter().map(|b| &b.scope).collect();
            let why = format!(
                "no collected usage for {model}: the reading has only the scopes {scopes:?}, and no guard names one"
            );
            return Err(Refusal::new(Cause::Unread, why));
        }
        let pct = used(counted)?;
        if pct >= 100.0 {
            return Err(Refusal::new(Cause::Spent, "account spent"));
        }
        Ok(pct)
    }
}
