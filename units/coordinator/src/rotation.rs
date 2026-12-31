//! Account rotation, from routing/rotation.rs. A login identifies the account on
//! its serving host. A guard supplies the collection age and the windows to gate.
use crate::{Account, Cause, Refusal, Rules, Task, standing::Against};
use hgl_ai_kit::{Time, clock::parse_stamp};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Deserialize)]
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
    #[serde(skip)]
    pub(crate) cutoffs: Option<std::sync::Arc<crate::allowance::Cutoffs>>,
    pub buckets: Vec<Bucket>,
    #[serde(default)]
    pub exhaustion: Vec<Exhaustion>,
}
#[derive(Clone, Debug, Deserialize)]
pub struct Bucket {
    pub scope: String,
    pub window: String,
    pub used_pct: f64,
    pub resets_at: Option<String>,
}
#[derive(Clone, Debug, Deserialize)]
pub struct Exhaustion {
    scope: String,
    window: Option<String>,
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
    #[serde(default)]
    account: String,
    max_age_s: i64,
    limits: Vec<Limit>,
    #[serde(default)]
    waivers: Vec<Waiver>,
}
/// The owner's word that this guard's own stops do not hold a task.
#[derive(Debug, Deserialize)]
struct Waiver {
    task: Task,
    account: String,
}
impl Guard {
    fn waives(&self, task: &Task) -> bool {
        let same = |w: &Task| w.issue == task.issue && w.repo.eq_ignore_ascii_case(&task.repo);
        let mut waivers = self.waivers.iter();
        waivers.any(|w| w.account == self.account && same(&w.task))
    }

    /// The limits that count for this model: all of them for the guard's own,
    /// and for another those of the whole account (#6621).
    fn limits(&self, model: &str) -> impl Iterator<Item = &Limit> {
        let own = self.model == model;
        self.limits.iter().filter(move |l| own || l.scope == "all")
    }
}
#[derive(Debug, Deserialize)]
struct Limit {
    scope: String,
    window: String,
    stop_at_pct: Option<f64>,
}

const STALE: &str = "usage reading is stale";
const SPENT: &str = "account spent";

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

/// Prefer the login's own reading. Another host can have written the
/// vendor account's only document, but only a guard can identify it.
pub(crate) fn reading<'a>(
    login: &str,
    account: &Account,
    policy: &Policy,
    records: &'a [UsageRecord],
) -> Option<&'a UsageRecord> {
    // The bridge checks identity across all models before applying the
    // requested model's limits. An unnamed guard requires a local reading.
    let mut vendor = None;
    let mut local_only = false;
    for guard in policy.login_guards(login, &account.runtime) {
        if guard.account.is_empty() {
            local_only = true;
        } else if vendor.is_some_and(|v| v != guard.account) {
            return None;
        } else {
            vendor = Some(guard.account.as_str());
        }
    }
    let local = |r: &UsageRecord| {
        r.host == account.host
            && r.user.as_ref() == Some(&account.user)
            && r.login.as_deref() == Some(login)
    };
    records
        .iter()
        .filter(|r| r.runtime == account.runtime && r.replaced_by.is_none())
        .filter(|r| local(r) || (!local_only && Some(r.account.as_str()) == vendor))
        .max_by_key(|r| {
            (
                local(r),
                r.place,
                parse_stamp(&r.collected_at),
                parse_stamp(&r.observed_at),
                &r.account,
            )
        })
        // A login reporting a different account must stay closed.
        .filter(|r| vendor.is_none_or(|v| r.account == v))
}

impl Bucket {
    fn resets(&self) -> Option<Time> {
        self.resets_at.as_deref().and_then(parse_stamp)
    }

    fn spent(&self) -> Against {
        Against::new(Cause::Spent, SPENT)
            .until(self.resets())
            .window(&self.scope, Some(&self.window), None)
    }
}

impl Exhaustion {
    fn spent(&self) -> Against {
        Against::new(Cause::Spent, SPENT)
            .until(parse_stamp(&self.resets_at))
            .window(&self.scope, self.window.as_deref(), None)
    }
}

/// A window that is spent by its figure and by an earlier reading is one cause.
fn add_spent(found: &mut Vec<Against>, spent: Against) {
    match found.iter_mut().find(|a| a.same_window(&spent)) {
        Some(known) => known.extend(&spent),
        None => found.push(spent),
    }
}

/// The lowest stop figure of each window.
fn lowest<'a>(limits: impl Iterator<Item = &'a Limit>) -> BTreeMap<(&'a str, &'a str), f64> {
    let mut stops = BTreeMap::new();
    for limit in limits {
        if let Some(stop) = limit.stop_at_pct {
            let window = (limit.scope.as_str(), limit.window.as_str());
            let lowest = stops.entry(window).or_insert(stop);
            *lowest = stop.min(*lowest);
        }
    }
    stops
}

impl Policy {
    /// The next reset, reservation end or collection time that the clock
    /// can reach without another reading.
    pub(crate) fn next_release(&self, records: &[UsageRecord], now: Time) -> Option<Time> {
        let resets = records.iter().flat_map(|r| &r.exhaustion);
        let resets = resets.map(|e| e.resets_at.as_str());
        let ends = self.reservations.iter().filter_map(|r| r.until.as_deref());
        let collections = records.iter().map(|r| r.collected_at.as_str());
        resets
            .chain(ends)
            .chain(collections)
            .filter_map(parse_stamp)
            .filter(|t| *t > now)
            .min()
    }

    /// Each time at which what `against` says can change with no event.
    pub(crate) fn turns(&self, records: &[UsageRecord]) -> Vec<Time> {
        let mut stamps = Vec::new();
        let mut turns = Vec::new();
        for r in &self.reservations {
            stamps.push(Some(r.since.as_str()));
            stamps.push(r.until.as_deref());
        }
        for r in records {
            stamps.push(Some(r.collected_at.as_str()));
            stamps.extend(r.exhaustion.iter().map(|e| Some(e.resets_at.as_str())));
            stamps.extend(r.buckets.iter().map(|b| b.resets_at.as_deref()));
            let own = |g: &&Guard| {
                g.runtime == r.runtime
                    && if g.account.is_empty() {
                        r.login.as_ref() == Some(&g.profile)
                    } else {
                        g.account == r.account
                    }
            };
            for guard in self.guards.values().filter(own) {
                // It is too old once more than this many whole seconds passed.
                let age = chrono::TimeDelta::try_seconds(guard.max_age_s.saturating_add(1));
                let read = [&r.observed_at, &r.collected_at].map(|at| parse_stamp(at));
                let old = read.into_iter().flatten();
                turns.extend(old.filter_map(|at| at.checked_add_signed(age?)));
            }
        }
        turns.extend(stamps.into_iter().flatten().filter_map(parse_stamp));
        turns
    }

    fn login_guards(&self, login: &str, runtime: &str) -> impl Iterator<Item = &Guard> {
        self.guards
            .values()
            .filter(move |g| g.profile == login && g.runtime == runtime)
    }

    /// The guards that have a limit for this model.
    fn guards(&self, login: &str, runtime: &str, model: &str) -> impl Iterator<Item = &Guard> {
        self.login_guards(login, runtime)
            .filter(move |g| g.limits(model).next().is_some())
    }

    /// The rules' own stop figure of each window, the lowest where two guards
    /// give one.
    pub(crate) fn stops(
        &self,
        login: &str,
        runtime: &str,
        model: &str,
    ) -> BTreeMap<(&str, &str), f64> {
        let guards = self.guards(login, runtime, model);
        lowest(guards.flat_map(|g| g.limits(model)))
    }

    /// Whether a window of this scope counts for the model. A vendor may report a
    /// model under a scope of its own (AGY: `gemini`). Only a guard says which scope
    /// holds the model.
    fn applies(&self, login: &str, runtime: &str, model: &str, scope: &str) -> bool {
        scope == "all"
            || scope == model
            || self
                .guards(login, runtime, model)
                .any(|g| g.limits(model).any(|l| l.scope == scope))
    }
}

/// What is used of a window, and the figure at which it stops the model.
#[derive(Clone, Debug)]
pub(crate) struct Used {
    pub window: String,
    pub pct: f64,
    /// 100 where the rules have no figure.
    pub stop: f64,
}

impl Used {
    /// Far below the figures of a vendor, and far above the error of a float.
    const EXACT: f64 = 1e-9;

    /// What is left, as a share of the stop in percent.
    pub fn left(&self) -> f64 {
        if self.stop > 0.0 {
            (self.stop - self.pct) / self.stop * 100.0
        } else {
            0.0
        }
    }

    /// What is used where just this share is left.
    fn used_at(&self, share: f64) -> f64 {
        self.stop * (100.0 - share) / 100.0
    }

    /// How far from a margin a figure still counts as at it: 75.05 of 79 has just 5%
    /// left, and no float says so. It is less than half of what lies between the two
    /// margins, so that no figure is at both.
    fn exact(&self, leave: f64, back: f64) -> f64 {
        let between = self.used_at(leave) - self.used_at(back);
        Self::EXACT.min(between.max(0.0) / 4.0)
    }

    /// Whether more is left than the share at which a role leaves. `back` is the one at
    /// which it returns.
    pub fn over(&self, leave: f64, back: f64) -> bool {
        self.pct < self.used_at(leave) - self.exact(leave, back)
    }

    /// Whether a role that left at the one share comes back at the other. Never where it
    /// would leave again, also where no float lies between the two.
    pub fn returns(&self, leave: f64, back: f64) -> bool {
        self.over(leave, back) && self.pct <= self.used_at(back) + self.exact(leave, back)
    }
}

impl Rules {
    /// Each window that counts for this model on the account, by its newest reading.
    /// Whether that reading is good is what `against` says.
    pub(crate) fn windows(
        &self,
        login: &str,
        account: &Account,
        model: &str,
        records: &[UsageRecord],
    ) -> Vec<Used> {
        let policy = &self.usage_dispatch;
        let Some(record) = reading(login, account, policy, records) else {
            return Vec::new();
        };
        let stops = policy.stops(login, &account.runtime, model);
        let applies = |b: &&Bucket| policy.applies(login, &account.runtime, model, &b.scope);
        let used = |b: &Bucket| Used {
            window: format!("{} {}", b.scope, b.window),
            pct: b.used_pct,
            stop: *stops
                .get(&(b.scope.as_str(), b.window.as_str()))
                .unwrap_or(&100.0),
        };
        record.buckets.iter().filter(applies).map(used).collect()
    }

    /// A quota end on any login guarded by this vendor account invalidates
    /// earlier readings for all of them. Use each login's current host.
    fn spent_by_turn(
        &self,
        login: &str,
        account: &Account,
        record: &UsageRecord,
        collected: Time,
    ) -> bool {
        let Some(cutoffs) = &record.cutoffs else {
            return false;
        };
        cutoffs.spent(&account.host, login, collected)
            || record
                .login
                .as_deref()
                .is_some_and(|writer| cutoffs.spent(&record.host, writer, collected))
            || self.usage_dispatch.guards.values().any(|g| {
                g.runtime == record.runtime
                    && g.account == record.account
                    && self.accounts.get(&g.profile).is_some_and(|peer| {
                        peer.runtime == g.runtime
                            && cutoffs.spent(&peer.host, &g.profile, collected)
                    })
            })
    }

    /// Until when the bridge starts no turn of this task's worker at the least, by the
    /// windows of this account on this host. It goes by no reservation, and a waiver of
    /// the task sets the stops aside. None: no window is in the way, or none has an end.
    pub(crate) fn spent_until(
        &self,
        task: &Task,
        o: &crate::allowance::Offered,
        host: &str,
        records: &[UsageRecord],
        now: Time,
    ) -> Option<Time> {
        let account = self.accounts.get(&o.account).filter(|a| a.host == host)?;
        let against = self.against_for(Some(task), &o.account, account, &o.model, records, now);
        // All of it must end, so the last end that is known counts.
        against.err()?.iter().filter_map(Against::resets).max()
    }

    /// The fullest applicable bucket, for ordering accounts that pass, or all
    /// that usage holds against the model. The first of it is the refusal.
    pub(crate) fn against(
        &self,
        login: &str,
        account: &Account,
        model: &str,
        records: &[UsageRecord],
        now: Time,
    ) -> Result<f64, Vec<Against>> {
        self.against_for(None, login, account, model, records, now)
    }

    /// The same, but without the stops that a waiver sets aside for this task.
    fn against_for(
        &self,
        task: Option<&Task>,
        login: &str,
        account: &Account,
        model: &str,
        records: &[UsageRecord],
        now: Time,
    ) -> Result<f64, Vec<Against>> {
        let policy = &self.usage_dispatch;
        let Some(record) = reading(login, account, policy, records) else {
            return Err(vec![Against::new(Cause::Unread, "no collected usage")]);
        };
        let stale = || Against::new(Cause::Unread, STALE);
        let mut found = Vec::new();
        let read = parse_stamp(&record.observed_at)
            .zip(parse_stamp(&record.collected_at))
            .filter(|(observed, collected)| observed <= collected && *collected <= now);
        if read.is_none() {
            found.push(stale());
        }
        for r in &policy.reservations {
            let until = r.until.as_deref().and_then(parse_stamp);
            if r.runtime == record.runtime
                && r.account == record.account
                && parse_stamp(&r.since).is_none_or(|t| t <= now)
                && until.is_none_or(|t| now < t)
            {
                found.push(Against::new(Cause::Reserved, "account reserved").until(until));
            }
        }
        // No figure of such a reading says anything.
        let Some((observed, collected)) = read else {
            return Err(found);
        };
        let exhausted = |scope: &str| {
            let own = record.exhaustion.iter().filter(|e| e.scope == scope);
            own.filter(|e| parse_stamp(&e.resets_at).is_none_or(|t| now < t))
                .map(Exhaustion::spent)
                .collect::<Vec<_>>()
        };
        for spent in exhausted("all").into_iter().chain(exhausted(model)) {
            add_spent(&mut found, spent);
        }
        let before_guards = found.len();
        let fresh = |g: &Guard| {
            (now - observed).num_seconds() <= g.max_age_s
                && (now - collected).num_seconds() <= g.max_age_s
        };
        // A model with guards of its own keeps to the age that these take. Only
        // a guard that accepts the reading has a stop in force.
        let guards: Vec<&Guard> = policy.guards(login, &record.runtime, model).collect();
        let own = |g: &Guard| g.model == model;
        let named = guards.iter().any(|g| own(g));
        let own_fresh = guards.iter().any(|g| own(g) && fresh(g));
        let mut accept = Vec::new();
        for guard in guards {
            if named && !own(guard) {
                accept.extend(own_fresh.then_some(guard));
            } else if fresh(guard) {
                accept.push(guard);
            } else {
                found.push(stale());
            }
        }
        // Guards that name one window are one stop, at the lowest figure.
        // A waiver of the model's own guard also sets the stops of the others aside.
        let waives = |g: &Guard| task.is_some_and(|t| g.waives(t));
        let waived = accept.iter().any(|g| own(g) && waives(g));
        let stands = |g: &Guard| if own(g) { !waives(g) } else { !waived };
        let standing = accept.iter().filter(|g| stands(g));
        let stops = lowest(standing.flat_map(|g| g.limits(model)));
        for guard in accept {
            for limit in guard.limits(model) {
                let own = |b: &&Bucket| b.scope == limit.scope && b.window == limit.window;
                let buckets: Vec<_> = record.buckets.iter().filter(own).collect();
                let pct = match used(buckets.iter().map(|b| b.used_pct)) {
                    Ok(pct) => pct,
                    Err(why) => {
                        found.push(why.into());
                        continue;
                    }
                };
                for spent in exhausted(&limit.scope) {
                    add_spent(&mut found, spent);
                }
                if pct >= 100.0 {
                    for b in buckets.iter().filter(|b| b.used_pct >= 100.0) {
                        add_spent(&mut found, b.spent());
                    }
                } else if let Some(&stop) =
                    stops.get(&(limit.scope.as_str(), limit.window.as_str()))
                    && pct >= stop
                {
                    let why = format!(
                        "{} {} is {pct}% used (rotation limit {stop}%)",
                        limit.scope, limit.window
                    );
                    let over = buckets.iter().filter(|b| b.used_pct >= stop);
                    let stopped = Against::new(Cause::Stop, why)
                        .until(over.filter_map(|b| b.resets()).max())
                        .window(&limit.scope, Some(&limit.window), Some(stop));
                    if !found.iter().any(|a| a.same_window(&stopped)) {
                        found.push(stopped);
                    }
                }
            }
        }
        let applies = |b: &&Bucket| policy.applies(login, &record.runtime, model, &b.scope);
        let counted: Vec<_> = record.buckets.iter().filter(applies).collect();
        let pct = if counted.is_empty() && !record.buckets.is_empty() {
            let scopes: BTreeSet<_> = record.buckets.iter().map(|b| &b.scope).collect();
            let why = format!(
                "no collected usage for {model}: the reading has only the scopes {scopes:?}, and no guard names one"
            );
            Err(Refusal::new(Cause::Unread, why))
        } else {
            used(counted.iter().map(|b| b.used_pct))
        };
        match &pct {
            Ok(_) => {
                for b in counted.iter().filter(|b| b.used_pct >= 100.0) {
                    add_spent(&mut found, b.spent());
                }
            }
            Err(why) => found.push(why.clone().into()),
        }
        if record.limit_reached.is_some() || self.spent_by_turn(login, account, record, collected) {
            // The vendor names no window. It is the spent one that the reading
            // shows, if any, and is refused before what a guard says.
            let shown = found.iter().position(Against::is_spent);
            let limit = match shown {
                Some(at) => found.remove(at),
                None => Against::new(Cause::Spent, SPENT),
            };
            found.insert(shown.unwrap_or(before_guards).min(before_guards), limit);
        }
        match pct {
            Ok(pct) if found.is_empty() => Ok(pct),
            _ => Err(found),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_margin_is_met_at_its_exact_decimal() {
        let used = |stop, pct| Used {
            window: "all week".into(),
            pct,
            stop,
        };
        let (leave, back) = (5.0, 20.0);
        for (stop, pct) in [(79.0, 75.05), (80.0, 76.0)] {
            assert!(!used(stop, pct).over(leave, back), "{pct}");
            assert!(used(stop, pct - 0.01).over(leave, back), "{pct}");
        }
        for (stop, pct) in [(79.0, 63.2), (80.0, 64.0)] {
            assert!(used(stop, pct).returns(leave, back), "{pct}");
            assert!(!used(stop, pct + 0.01).returns(leave, back), "{pct}");
        }
        // Margins closer than `EXACT`: each holds at its own figure, and never both.
        let back = 5.000_000_000_5;
        assert!(!used(100.0, 95.0).over(leave, back));
        assert!(!used(100.0, 95.0).returns(leave, back));
        assert!(used(100.0, 94.999_999_999_5).over(leave, back));
        assert!(used(100.0, 94.999_999_999_5).returns(leave, back));
        // No float of the figures lies between these two.
        let back = 5.0_f64.next_up();
        assert!(!used(100.0, 95.0).returns(leave, back));
    }

    #[test]
    fn a_future_collection_is_due_once() {
        let at = "20261223T160102Z";
        let records = [serde_json::from_value(serde_json::json!({
            "place": 1, "runtime": "claude", "account": "000000000001", "host": "host-a",
            "login": "claude-b", "observed_at": at, "collected_at": at,
            "buckets": [{"scope": "all", "window": "5h", "used_pct": 10.0}]
        }))
        .unwrap()];
        let policy = Policy::default();
        let collected = parse_stamp(at).unwrap();
        let before = collected - chrono::Duration::seconds(1);
        assert_eq!(policy.next_release(&records, before), Some(collected));
        assert_eq!(policy.next_release(&records, collected), None);
    }

    #[test]
    fn a_wait_counts_the_windows_that_hold_the_task_and_nothing_else() {
        use serde_json::json;
        let now = parse_stamp("20261223T160000Z").unwrap();
        let (soon, late) = ("20261223T160500Z", "20261224T000000Z");
        let task = |repo: &str, issue| Task {
            repo: repo.into(),
            issue,
        };
        let until = |spent: serde_json::Value, reservations: serde_json::Value, task: &Task| {
            let rules: Rules = serde_json::from_value(json!({
                "accounts":{"claude-b":{"host":"host-a","user":"hgl","runtime":"claude"}},
                "usage_dispatch":{"reservations":reservations,"guards":{"g":{
                    "runtime":"claude","profile":"claude-b","model":"model-a",
                    "account":"000000000001","max_age_s":1800,
                    "limits":[{"scope":"all","window":"5h"},
                        {"scope":"all","window":"week","stop_at_pct":85}],
                    "waivers":[{"task":{"repo":"Demo","issue":12},"account":"000000000001",
                        "owner_comment":1}]}}}
            }))
            .unwrap();
            let at = "20261223T160000Z";
            let records = [serde_json::from_value(json!({
                "place":1,"runtime":"claude","account":"000000000001","host":"host-a",
                "login":"claude-b","user":"hgl","observed_at":at,"collected_at":at,
                "buckets":spent
            }))
            .unwrap()];
            let offered = crate::allowance::Offered {
                account: "claude-b".into(),
                model: "model-a".into(),
            };
            rules.spent_until(task, &offered, "host-a", &records, now)
        };
        let buckets = |week: f64| {
            json!([{"scope":"all","window":"5h","used_pct":100,"resets_at":soon},
                {"scope":"all","window":"week","used_pct":week,"resets_at":late}])
        };
        let (soon, late) = (parse_stamp(soon), parse_stamp(late));
        let reserved = json!([{"runtime":"claude","account":"000000000001",
            "since":"20261223T150000Z","until":"20261224T000000Z"}]);
        let other = task("demo", 13);
        // The bridge goes by no reservation.
        assert_eq!(until(buckets(10.0), reserved, &other), soon);
        // The rules' stop holds a task without a waiver.
        assert_eq!(until(buckets(90.0), json!([]), &other), late);
        assert_eq!(until(buckets(90.0), json!([]), &task("demo", 12)), soon);
        // A waiver opens no spent window.
        assert_eq!(until(buckets(100.0), json!([]), &task("demo", 12)), late);
    }
}
