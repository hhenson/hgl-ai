//! Pure fold logic for `doc.usage.account.<runtime>.<account>`:
//! - `evt.bridge.account.v1` readings (a login's own in stream order, preserving
//!   active operator holds, exhaustion and set-aside limits),
//! - `override.usage.v1` `rewrite` overrides, and
//! - `evt.usage.override` place advancement so stream order compares readings and
//!   rewrites on `EVT`.

use std::collections::BTreeSet;

use anyhow::{Result, bail};
use hgl_ai_kit::Message;
use hgl_ai_kit::clock::parse_stamp;
use hgl_ai_kit::hub::{is_host, is_seat};
use serde::Deserialize;

use crate::record::{
    MAX_UNPARSED_CHARS, OperatorHold, OperatorLimit, OperatorWindow, Runtime, UsageBucket,
    UsageExhaustion, UsageRecord, check_account, check_profile, check_stamp, check_user,
    pending_exhaustion,
};
use crate::{schema, task};

/// Signed-in payload fields of `evt.bridge.account.v1`.
#[derive(Debug, Clone, Deserialize)]
pub struct AccountReading {
    pub runtime: Runtime,
    #[serde(default)]
    pub profile: Option<String>,
    pub account: String,
    pub host: String,
    #[serde(default)]
    pub plan: Option<String>,
    pub observed_at: String,
    pub collected_at: String,
    pub source_age_s: u64,
    pub buckets: Vec<UsageBucket>,
    #[serde(default)]
    pub exhaustion: Vec<UsageExhaustion>,
    #[serde(default)]
    pub limit_reached: Option<String>,
    #[serde(default)]
    pub unparsed: Vec<String>,
    pub login: String,
    pub user: String,
}

impl AccountReading {
    /// The reading in an `evt.bridge.account` event. `None`: the login is signed out.
    /// `Err`: the event is refused.
    pub fn of(msg: &Message) -> Result<Option<Self>, String> {
        if msg.env.v != 1 {
            return Err(format!("unsupported evt.bridge.account v{}", msg.env.v));
        }
        if !schema::accepts("evt.bridge.account.v1", &msg.body) {
            return Err("invalid evt.bridge.account.v1".into());
        }
        // The rules unit checks the same.
        task::bridge_host(msg)?;
        if msg.body["signed_in"] == false {
            return Ok(None);
        }
        let reading: Self = serde_json::from_value(msg.body.clone())
            .map_err(|e| format!("invalid evt.bridge.account.v1: {e}"))?;
        reading.validate().map_err(|e| e.to_string())?;
        Ok(Some(reading))
    }

    /// Validate reading fields against `doc.usage.account.v1` rules, which are stricter
    /// than `evt.bridge.account.v1` for `host`, `profile` and compact UTC stamps.
    pub fn validate(&self) -> Result<()> {
        check_account(&self.account)?;
        if !is_host(&self.host) {
            bail!("invalid host {:?}", self.host);
        }
        if let Some(p) = &self.profile {
            check_profile(p)?;
        }
        if let Some(p) = &self.plan
            && p.is_empty()
        {
            bail!("empty plan");
        }
        if !is_seat(&self.login) {
            bail!("invalid login {:?}", self.login);
        }
        check_user(&self.user)?;
        check_stamp(&self.observed_at)?;
        check_stamp(&self.collected_at)?;
        if let Some(l) = &self.limit_reached
            && l.is_empty()
        {
            bail!("empty limit_reached");
        }
        for b in &self.buckets {
            if b.scope.is_empty() {
                bail!("empty bucket scope");
            }
            if !b.used_pct.is_finite() || !(0.0..=100.0).contains(&b.used_pct) {
                bail!("bucket used_pct out of range: {}", b.used_pct);
            }
            if let Some(r) = &b.resets_at {
                check_stamp(r)?;
            }
        }
        for spent in &self.exhaustion {
            if spent.scope.is_empty() {
                bail!("empty exhaustion scope");
            }
            if spent.plan.as_deref() == Some("") {
                bail!("empty exhaustion plan");
            }
            check_stamp(&spent.observed_at)?;
            check_stamp(&spent.resets_at)?;
        }
        for u in &self.unparsed {
            if u.chars().count() > MAX_UNPARSED_CHARS {
                bail!("unparsed line exceeds {MAX_UNPARSED_CHARS} chars");
            }
        }
        Ok(())
    }
}

/// What folding a reading onto an existing document decided.
#[derive(Debug, Clone, PartialEq)]
pub enum FoldOutcome {
    /// Write this record to `doc.usage.account.<runtime>.<account>`, then run supersede.
    Write(Box<UsageRecord>),
    /// Exact redelivery of the last folded reading: do not rewrite, but rerun supersede.
    Redelivered,
    /// An earlier place, or another login's observation that is no newer: leave the
    /// document untouched.
    Ignored,
}

/// Fold a validated signed-in `evt.bridge.account.v1` reading at stream place `place`.
///
/// A login's own readings go by place alone, never by the sender's clock (hgl-ai#2984).
/// Two logins of one vendor account share the document, and an idle login's old figures
/// can have the later place: between logins `observed_at` must be newer as well.
pub fn fold_reading(
    prev: Option<&UsageRecord>,
    reading: &AccountReading,
    place: u64,
    label: Option<String>,
) -> Result<FoldOutcome> {
    if place == 0 {
        bail!("event place must be 1 or more");
    }
    reading.validate()?;
    let new_obs = parse_stamp(&reading.observed_at)
        .ok_or_else(|| anyhow::anyhow!("invalid reading observed_at"))?;

    if let Some(prev) = prev {
        if place < prev.place {
            return Ok(FoldOutcome::Ignored);
        }
        let same_login = prev.host == reading.host
            && prev.login.as_deref() == Some(reading.login.as_str())
            && prev.user.as_deref() == Some(reading.user.as_str());
        if place == prev.place {
            let same = same_login
                && prev.runtime == reading.runtime
                && prev.account == reading.account
                && prev.observed_at == reading.observed_at;
            return Ok(if same {
                FoldOutcome::Redelivered
            } else {
                FoldOutcome::Ignored
            });
        }
        if !same_login
            && let Some(old_obs) = parse_stamp(&prev.observed_at)
            && old_obs >= new_obs
        {
            return Ok(FoldOutcome::Ignored);
        }
    }

    let active_operator = prev
        .and_then(|p| p.operator.as_ref())
        .and_then(|op| active_hold(op, new_obs));

    let buckets = merge_buckets(prev, &reading.buckets, active_operator.as_ref());
    let limit_reached = reading.limit_reached.clone().filter(|limit| {
        !active_operator
            .as_ref()
            .is_some_and(|op| op.limit_set_aside(limit))
    });

    let mut next = UsageRecord {
        runtime: reading.runtime,
        profile: reading.profile.clone(),
        account: reading.account.clone(),
        label,
        host: reading.host.clone(),
        plan: reading.plan.clone(),
        observed_at: reading.observed_at.clone(),
        collected_at: reading.collected_at.clone(),
        source_age_s: reading.source_age_s,
        buckets,
        exhaustion: vec![],
        limit_reached,
        unparsed: reading.unparsed.clone(),
        replaced_by: None,
        forecast: prev.map(|p| p.forecast.clone()).unwrap_or_default(),
        operator: active_operator,
        place,
        login: Some(reading.login.clone()),
        user: Some(reading.user.clone()),
    };

    next.inherit_exhaustion(prev);
    next.exhaustion
        .retain(|e| !plan_changed(reading, e) && !window_gone(reading, &e.scope, &e.window));
    let own = reading.exhaustion.iter().cloned().map(|mut spent| {
        spent.plan = spent.plan.or_else(|| reading.plan.clone());
        spent
    });
    let entries = std::mem::take(&mut next.exhaustion).into_iter().chain(own);
    next.exhaustion = pending_exhaustion(entries, &next.observed_at);
    if let Some(op) = &next.operator {
        next.exhaustion.retain(|e| !op.holds(&e.scope, &e.window));
    }
    next.validate()?;
    Ok(FoldOutcome::Write(Box::new(next)))
}

/// The reading names this window, and another plan than the known one that it was spent
/// under (hgl-ai#4622). An unknown plan, on either side, is no other plan.
fn plan_changed(reading: &AccountReading, spent: &UsageExhaustion) -> bool {
    matches!((&spent.plan, &reading.plan), (Some(old), Some(new)) if old != new)
        && reading
            .buckets
            .iter()
            .any(|b| b.scope == spent.scope && b.window == spent.window)
}

/// The account no longer has this window: a complete reading covers its scope and does
/// not name it. A reading can be of one scope alone (a codex limit with a name), which
/// says nothing of another; one with a line that did not parse may only have missed it.
fn window_gone(reading: &AccountReading, scope: &str, window: &str) -> bool {
    let mut of_scope = reading
        .buckets
        .iter()
        .filter(|b| b.scope == scope)
        .peekable();
    reading.unparsed.is_empty() && of_scope.peek().is_some() && of_scope.all(|b| b.window != window)
}

fn active_hold(op: &OperatorHold, reading_obs: hgl_ai_kit::Time) -> Option<OperatorHold> {
    let windows: Vec<OperatorWindow> = op
        .windows
        .iter()
        .filter(|w| parse_stamp(&w.until).is_some_and(|until| reading_obs < until))
        .cloned()
        .collect();
    if windows.is_empty() {
        return None;
    }
    let mut hold = OperatorHold {
        windows,
        limit_reached: op.limit_reached.clone(),
    };
    hold.prune_limits();
    Some(hold)
}

fn merge_buckets(
    prev: Option<&UsageRecord>,
    incoming: &[UsageBucket],
    active_operator: Option<&OperatorHold>,
) -> Vec<UsageBucket> {
    let Some(op) = active_operator else {
        return incoming.to_vec();
    };
    let prev_buckets = prev.map(|p| p.buckets.as_slice()).unwrap_or_default();
    let mut kept_held = BTreeSet::<(String, String)>::new();
    let mut out = Vec::with_capacity(incoming.len() + op.windows.len());
    for b in incoming {
        if op.holds(&b.scope, &b.window)
            && let Some(held) = prev_buckets
                .iter()
                .find(|pb| pb.scope == b.scope && pb.window == b.window)
        {
            if kept_held.insert((held.scope.clone(), held.window.clone())) {
                out.push(held.clone());
            }
            continue;
        }
        out.push(b.clone());
    }
    for w in &op.windows {
        let key = (w.scope.clone(), w.window.clone());
        if kept_held.contains(&key) {
            continue;
        }
        if let Some(held) = prev_buckets
            .iter()
            .find(|pb| pb.scope == w.scope && pb.window == w.window)
        {
            out.push(held.clone());
            kept_held.insert(key);
        }
    }
    out
}

/// Apply an `override.usage.v1` `rewrite` onto an existing `doc.usage.account` record.
///
/// `place` is temporarily kept on the `EVT` stream scale (`prev.place`), never on `REQ`'s
/// sequence space. When `evt.usage.override` arrives on `EVT`, [`advance_override_place`]
/// lifts both `doc.place` and matching `operator.{windows,limit_reached}` entries to that
/// event's `EVT` place.
pub fn apply_rewrite(
    prev: &UsageRecord,
    request_id: &str,
    rewrite_buckets: &[UsageBucket],
) -> Result<UsageRecord> {
    if rewrite_buckets.is_empty() {
        bail!("rewrite specifies no buckets");
    }
    let mut seen = BTreeSet::new();
    for b in rewrite_buckets {
        if b.scope.is_empty() {
            bail!("empty bucket scope");
        }
        if !b.used_pct.is_finite() || !(0.0..=100.0).contains(&b.used_pct) {
            bail!("bucket used_pct out of range: {}", b.used_pct);
        }
        let Some(reset) = &b.resets_at else {
            bail!("rewrite bucket requires resets_at");
        };
        check_stamp(reset)?;
        if !seen.insert((b.scope.as_str(), b.window.as_str())) {
            bail!("duplicate bucket {} {}", b.scope, b.window);
        }
    }

    let mut next = prev.clone();
    let place = prev.place;
    let mut hold = next.operator.take().unwrap_or_default();

    for b in rewrite_buckets {
        let reset = b.resets_at.as_ref().expect("checked above");
        // A reading can name one window more than once: the operator's figure replaces each.
        let same = |eb: &UsageBucket| eb.scope == b.scope && eb.window == b.window;
        let first = next.buckets.iter().position(same);
        next.buckets.retain(|eb| !same(eb));
        let at = first.unwrap_or(next.buckets.len());
        next.buckets.insert(at, b.clone());
        next.exhaustion
            .retain(|e| !(e.scope == b.scope && e.window == b.window));
        hold.windows
            .retain(|w| !(w.scope == b.scope && w.window == b.window));
        hold.windows.push(OperatorWindow {
            scope: b.scope.clone(),
            window: b.window.clone(),
            until: reset.clone(),
            request: request_id.to_owned(),
            place,
        });
    }

    if let Some(limit) = next.limit_reached.take() {
        hold.limit_reached.push(OperatorLimit {
            limit,
            request: request_id.to_owned(),
            place,
        });
    }
    hold.prune_limits();
    next.operator = Some(hold);
    next.validate()?;
    Ok(next)
}

/// Lift `doc.place` and any `operator` entries written by `request_id` to `evt_place`
/// once the override's `evt.usage.override` record appears on `EVT`.
/// Returns `true` if `record` changed.
pub fn advance_override_place(record: &mut UsageRecord, request_id: &str, evt_place: u64) -> bool {
    let mut changed = false;
    if evt_place > record.place {
        record.place = evt_place;
        changed = true;
    }
    if let Some(op) = &mut record.operator {
        for w in &mut op.windows {
            if w.request == request_id && evt_place > w.place {
                w.place = evt_place;
                changed = true;
            }
        }
        for l in &mut op.limit_reached {
            if l.request == request_id && evt_place > l.place {
                l.place = evt_place;
                changed = true;
            }
        }
    }
    changed
}

/// Extract `(runtime, account)` from `override.usage.v1` or `override-record.v1` `item`.
pub fn parse_override_item(item: &serde_json::Value) -> Result<(Runtime, String)> {
    let runtime: Runtime = serde_json::from_value(
        item.get("runtime")
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("missing item.runtime"))?,
    )?;
    let account = item
        .get("id")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("missing item.id"))?;
    check_account(account)?;
    Ok((runtime, account.to_owned()))
}
