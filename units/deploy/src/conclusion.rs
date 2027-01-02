//! Each unit's rollout conclusion (`doc.deploy.unit.v1`), written each round from `Plan`
//! and the round's host reports. Readers read it fresh instead of recomputing rollout state
//! from `doc.deploy.set` and `doc.deploy.host.*`.
use super::*;
use hgl_ai_kit::{
    hub::{is_head, is_host},
    key_token,
};
use proof::{Flight, Roll};
use service::Hosts;

pub(crate) const PREFIX: &str = "doc.deploy.unit.";
const MAX_REASON_CHARS: usize = 400;
const MAX_WAY_CHARS: usize = 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RollState {
    Rolled,
    Rolling,
    Waiting,
    Stalled,
    Blocked,
}

impl RollState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Rolled => "rolled",
            Self::Rolling => "rolling",
            Self::Waiting => "waiting",
            Self::Stalled => "stalled",
            Self::Blocked => "blocked",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostConclusion {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wanted: Option<String>,
    pub state: RollState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub way: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnitConclusion {
    pub unit: String,
    pub at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wanted: Option<String>,
    pub state: RollState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub way: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<String>,
    pub hosts: Map<String, HostConclusion>,
}

impl hgl_ai_kit::contract::Contract for UnitConclusion {
    const ID: &'static str = "doc.deploy.unit.v1";
    const KIND: &'static str = "doc.deploy.unit";
    const V: u32 = 1;
}

/// The document key of a unit's rollout conclusion (`doc.deploy.unit.<unit>`).
pub fn doc_key(unit: &str) -> Result<String> {
    Ok(format!(
        "{PREFIX}{}",
        key_token(unit).map_err(anyhow::Error::msg)?
    ))
}

fn is_unit(s: &str) -> bool {
    is_host(s) && s.starts_with(|c: char| c.is_ascii_lowercase())
}

fn is_order_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 160
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_stamp(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() == 16
        && bytes[8] == b'T'
        && bytes[15] == b'Z'
        && bytes[..8].iter().all(u8::is_ascii_digit)
        && bytes[9..15].iter().all(u8::is_ascii_digit)
}

fn valid_head(v: Option<&str>) -> Option<String> {
    v.filter(|s| is_head(s)).map(str::to_owned)
}

fn valid_order(id: &str) -> Option<String> {
    is_order_id(id).then(|| id.to_owned())
}

fn one_line(raw: &str, max_chars: usize) -> Option<String> {
    let mut out = String::with_capacity(raw.len());
    let mut prev_space = false;
    for ch in raw.chars() {
        if ch == '\r' || ch == '\n' {
            if !out.is_empty() && !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().count() <= max_chars {
        return Some(trimmed.to_owned());
    }
    let keep = max_chars.saturating_sub(3);
    let mut clipped: String = trimmed.chars().take(keep).collect();
    while clipped.ends_with(' ') {
        clipped.pop();
    }
    if clipped.is_empty() {
        clipped = trimmed.chars().take(max_chars).collect();
    } else {
        clipped.push_str("...");
    }
    Some(clipped)
}

fn clean_reason(raw: Option<&str>) -> Option<String> {
    raw.and_then(|s| one_line(s, MAX_REASON_CHARS))
}

fn clean_way(raw: Option<&str>) -> Option<String> {
    raw.and_then(|s| one_line(s, MAX_WAY_CHARS))
}

fn is_waiting_reason(reason: &str) -> bool {
    reason.starts_with("waiting for artifact ")
        || reason.starts_with("waiting for release tests of ")
        || reason.starts_with("waiting for verdict ")
        || reason.starts_with("waiting for landing ")
        || (reason.starts_with("landing of packed artifact ") && reason.ends_with(" not read yet"))
}

fn host_is_health_behind(plan: &Plan, host: &str) -> bool {
    plan.health
        .active
        .get(host)
        .is_some_and(|conds| conds.iter().any(|c| c.starts_with("behind-")))
}

fn signed_release_hosts<'a>(plan: &'a Plan, unit: &str) -> Option<Set<&'a str>> {
    if plan.release.units.len() != 1 {
        return None;
    }
    let entry = plan.release.units.get(unit)?;
    if plan.stalled_orders.get(unit) != Some(&entry.version) || entry.builds.len() != 1 {
        return None;
    }
    let build = entry.builds.values().next()?;
    if let Some(f) = &plan.flight
        && f.op().unit == unit
        && f.op().build == *build
    {
        return Some(Set::from([f.op().host.as_str()]));
    }
    let early_bail =
        plan.blocked.is_some() && plan.flight.is_none() && !plan.stalled.contains_key(unit);
    if early_bail {
        return None;
    }
    let hosts: Set<&str> = plan
        .asks
        .values()
        .filter_map(|r| {
            let op = &r.signed.as_ref()?.order.operation;
            (r.unit == unit && r.version == entry.version && op.build == *build)
                .then_some(op.host.as_str())
        })
        .collect();
    (!hosts.is_empty()).then_some(hosts)
}

fn signed_stall_hosts<'a>(plan: &'a Plan, unit: &str) -> Option<Set<&'a str>> {
    let ver = plan.stalled_orders.get(unit)?;
    let hosts: Set<&str> = plan
        .asks
        .values()
        .filter(|r| r.unit == unit && &r.version == ver)
        .filter_map(|r| r.signed.as_ref().map(|s| s.order.operation.host.as_str()))
        .collect();
    (!hosts.is_empty()).then_some(hosts)
}

struct UnitCtx<'a> {
    plan: &'a Plan,
    hosts: &'a Hosts,
    unreadable: &'a [String],
    unit: &'a str,
    unit_flight: Option<&'a Flight>,
    forced_ask: Option<&'a Roll>,
    ordinary_ask: Option<&'a Roll>,
    unit_way: Option<String>,
    non_flight_way: Option<String>,
    signed_release: Option<Set<&'a str>>,
    signed_stall: Option<Set<&'a str>>,
}

impl<'a> UnitCtx<'a> {
    fn new(plan: &'a Plan, hosts: &'a Hosts, unreadable: &'a [String], unit: &'a str) -> Self {
        let unit_flight = plan.flight.as_ref().filter(|f| f.op().unit == unit);
        let ordered_asks = admit::requests(plan);
        let forced_ask = ordered_asks
            .iter()
            .map(|(_, r)| *r)
            .chain(plan.asks.values())
            .find(|r| r.unit == unit && r.force.is_some());
        let ordinary_ask = ordered_asks
            .iter()
            .map(|(_, r)| *r)
            .chain(plan.asks.values())
            .find(|r| r.unit == unit && r.force.is_none() && r.signed.is_none());
        let unit_way = clean_way(plan.ways.get(unit).map(String::as_str));
        let flight_only_way = plan.pin_orders.contains_key(unit)
            || unit_way.as_deref().is_some_and(|w| {
                w.starts_with("hgl-ai deploy override end ")
                    || w.starts_with("hgl-ai rules set pins.")
            });
        let non_flight_way = (!flight_only_way).then(|| unit_way.clone()).flatten();
        Self {
            plan,
            hosts,
            unreadable,
            unit,
            unit_flight,
            forced_ask,
            ordinary_ask,
            unit_way,
            non_flight_way,
            signed_release: signed_release_hosts(plan, unit),
            signed_stall: signed_stall_hosts(plan, unit),
        }
    }

    fn signed_ask_for(&self, host: &str) -> Option<&'a Roll> {
        admit::requests(self.plan)
            .into_iter()
            .map(|(_, r)| r)
            .chain(self.plan.asks.values())
            .find(|r| {
                r.unit == self.unit
                    && r.signed
                        .as_ref()
                        .is_some_and(|s| s.order.operation.host == host)
            })
    }

    fn host_conclusion(&self, host_name: &str) -> HostConclusion {
        let plan = self.plan;
        let unit = self.unit;
        let host_doc = self.hosts.get(host_name);
        let rec = host_doc.and_then(|h| h.units.get(unit));
        let installed = valid_head(rec.and_then(|r| r.installed.as_deref()));
        let flight_here = self.unit_flight.filter(|f| f.op().host == host_name);
        let ended_here = plan.ended.get(host_name).filter(|f| f.op().unit == unit);
        let is_unreadable = self.unreadable.iter().any(|h| h == host_name);
        let signed_ask = self.signed_ask_for(host_name);
        let pin_order_here = plan.pin_orders.get(unit).filter(|id| {
            flight_here.is_some_and(|f| f.id() == id.as_str())
                || ended_here.is_some_and(|f| f.id() == id.as_str())
        });

        let wanted = valid_head(
            flight_here
                .map(|f| f.op().version.as_str())
                .or_else(|| signed_ask.map(|r| r.version.as_str()))
                .or_else(|| self.forced_ask.map(|r| r.version.as_str()))
                .or_else(|| plan.wanted.get(unit).map(String::as_str))
                .or_else(|| self.ordinary_ask.map(|r| r.version.as_str()))
                .or_else(|| ended_here.map(|f| f.op().version.as_str())),
        );

        let expected_build = if let Some(f) = flight_here {
            Some(f.op().build.as_str())
        } else if let Some(ask) = signed_ask {
            ask.signed
                .as_ref()
                .map(|s| s.order.operation.build.as_str())
        } else if let Some(ask) = self.forced_ask {
            host_doc
                .and_then(|h| ask.builds.get(&h.platform))
                .map(String::as_str)
        } else if let Some(want) = wanted.as_deref() {
            let other_signed = self
                .signed_release
                .as_ref()
                .is_some_and(|hs| !hs.contains(host_name));
            if other_signed {
                None
            } else {
                plan.release
                    .units
                    .get(unit)
                    .filter(|e| e.version == want)
                    .and_then(|e| host_doc.and_then(|h| e.builds.get(&h.platform)))
                    .map(String::as_str)
            }
        } else {
            None
        };

        let make = |state, reason: Option<String>, way: Option<String>, order: Option<String>| {
            HostConclusion {
                installed: installed.clone(),
                wanted: wanted.clone(),
                state,
                reason,
                way,
                order,
            }
        };

        // 1. Active flight on this host.
        if let Some(f) = flight_here {
            let order = valid_order(f.id());
            let end_cmd = ways::end(f.id());
            let flight_way = || {
                self.unit_way
                    .as_ref()
                    .filter(|w| {
                        **w == end_cmd
                            || (pin_order_here.is_some() && w.starts_with("hgl-ai rules set pins."))
                    })
                    .cloned()
            };
            let blocked_here = || {
                plan.blocked
                    .as_deref()
                    .filter(|b| b.contains(host_name) || b.contains(unit) || b.contains(f.id()))
                    .and_then(|b| clean_reason(Some(b)))
            };
            if is_unreadable {
                return make(
                    RollState::Blocked,
                    clean_reason(Some(&format!("unreadable host report for {host_name}"))),
                    None,
                    order,
                );
            }
            let Some(r) = rec else {
                let fallback = format!("missing host: {host_name} has no report of {unit}");
                let reason = blocked_here().or_else(|| clean_reason(Some(&fallback)));
                return make(RollState::Blocked, reason, flight_way(), order);
            };
            if r.state == State::Broken {
                let fallback = format!(
                    "{unit} broken on {host_name}: {}",
                    r.reason.as_deref().unwrap_or("no reason")
                );
                let reason = blocked_here().or_else(|| clean_reason(Some(&fallback)));
                return make(RollState::Blocked, reason, flight_way(), order);
            }
            if plan.health.missing(host_name) {
                return make(
                    RollState::Blocked,
                    clean_reason(Some(&format!("{host_name} does not report"))),
                    flight_way(),
                    order,
                );
            }
            if let Some(why) = host_doc.and_then(|h| clean_reason(h.blocked.as_deref())) {
                return make(RollState::Blocked, Some(why), flight_way(), order);
            }
            if plan.ended.contains_key(host_name) {
                let reason = blocked_here()
                    .or_else(|| clean_reason(plan.away(host_name).as_deref()))
                    .or_else(|| Some("host has an ended order".into()));
                return make(RollState::Blocked, reason, flight_way(), order);
            }
            if pin_order_here.is_some() {
                let fallback = format!(
                    "{unit} was rolled back on {host_name}, rollback pin requires operator action"
                );
                let reason = blocked_here().or_else(|| clean_reason(Some(&fallback)));
                return make(RollState::Blocked, reason, flight_way(), order);
            }
            if let Some(why) = clean_reason(f.blocked.as_deref()) {
                return make(RollState::Blocked, Some(why), flight_way(), order);
            }
            return if order.is_some() {
                make(RollState::Rolling, None, None, order)
            } else {
                make(
                    RollState::Waiting,
                    Some("order in flight".into()),
                    None,
                    None,
                )
            };
        }

        // 2. Ended flight on this host for this unit.
        if let Some(f) = ended_here {
            let order = valid_order(f.id());
            let (reason, way) = if is_unreadable {
                (
                    clean_reason(Some(&format!("unreadable host report for {host_name}"))),
                    None,
                )
            } else if pin_order_here.is_some() {
                let fallback = format!(
                    "{unit} was rolled back on {host_name}, rollback pin requires operator action"
                );
                let why = plan
                    .blocked
                    .as_deref()
                    .filter(|b| b.contains(host_name) || b.contains(unit) || b.contains(f.id()))
                    .and_then(|b| clean_reason(Some(b)))
                    .or_else(|| clean_reason(Some(&fallback)));
                let pin_way = self
                    .unit_way
                    .as_ref()
                    .filter(|w| w.starts_with("hgl-ai rules set pins."))
                    .cloned();
                (why, pin_way)
            } else if let Some(r) = rec.filter(|r| r.state == State::Broken) {
                let why = format!(
                    "{unit} broken on {host_name}: {}",
                    r.reason.as_deref().unwrap_or("no reason")
                );
                (clean_reason(Some(&why)), None)
            } else {
                let why = end::awaiting_agent(host_name, unit, f.id());
                (clean_reason(Some(&why)), None)
            };
            return make(
                RollState::Blocked,
                reason.or_else(|| Some("ended order awaiting host".into())),
                way,
                order,
            );
        }

        // 3. Unreadable host report.
        if is_unreadable {
            return make(
                RollState::Blocked,
                clean_reason(Some(&format!("unreadable host report for {host_name}"))),
                None,
                None,
            );
        }

        // 4. Unit record is broken without an active/ended flight.
        if let Some(r) = rec.filter(|r| r.state == State::Broken) {
            let fallback = format!("{unit} broken on {host_name}");
            let reason =
                clean_reason(r.reason.as_deref()).or_else(|| clean_reason(Some(&fallback)));
            return make(RollState::Blocked, reason, None, None);
        }

        // 5. No version wanted on this host yet.
        let Some(want) = wanted.as_deref() else {
            if rec.is_some_and(|r| !r.at_rest()) {
                let reason = host_doc
                    .and_then(|h| clean_reason(h.busy(host_name).as_deref()))
                    .or_else(|| Some(format!("host {host_name} not idle")));
                return make(RollState::Blocked, reason, None, None);
            }
            return make(RollState::Waiting, None, None, None);
        };

        // 6. Already on the wanted version (and build, where known).
        if let Some(r) = rec
            && r.at_rest()
            && r.installed.as_deref() == Some(want)
        {
            let matches_build = match expected_build {
                Some(b) => r.build == b,
                None => {
                    !(plan.stalled.contains_key(unit)
                        && r.without.is_empty()
                        && host_doc.is_some_and(|h| {
                            plan.latest_attempt(unit, want, &h.platform, None)
                                .is_some_and(|(id, _)| id != &r.build)
                        }))
                }
            };
            if matches_build {
                return make(RollState::Rolled, None, None, None);
            }
        }

        // 7. Host-local faults preventing this host from taking orders.
        if let Some(why) = host_doc.and_then(|h| clean_reason(h.blocked.as_deref())) {
            return make(RollState::Blocked, Some(why), None, None);
        }
        if plan.ended.contains_key(host_name) {
            let reason = clean_reason(plan.away(host_name).as_deref())
                .or_else(|| Some(format!("{host_name} has an ended order")));
            return make(RollState::Blocked, reason, None, None);
        }
        if let Some(r) = rec.filter(|r| !r.at_rest()) {
            let reason = host_doc
                .and_then(|h| clean_reason(h.busy(host_name).as_deref()))
                .or_else(|| clean_reason(r.reason.as_deref()))
                .or_else(|| Some(format!("host {host_name} not idle")));
            return make(RollState::Blocked, reason, None, None);
        }
        let other_flight_here = plan
            .flight
            .as_ref()
            .is_some_and(|f| f.op().host == host_name);
        if !other_flight_here
            && let Some(why) = host_doc.and_then(|h| clean_reason(h.busy(host_name).as_deref()))
        {
            return make(RollState::Blocked, Some(why), None, None);
        }
        if plan.health.missing(host_name) {
            let reason = clean_reason(plan.away(host_name).as_deref())
                .or_else(|| Some(format!("{host_name} gets no order until it reports again")));
            return make(RollState::Stalled, reason, None, None);
        }

        // 8a. Another host is currently rolling this unit.
        if let Some(f) = self.unit_flight {
            return make(
                RollState::Waiting,
                clean_reason(Some(&format!("waiting for {}", f.op().host))),
                None,
                None,
            );
        }

        let is_requested = signed_ask.is_some() || self.forced_ask.is_some();
        let behind = host_is_health_behind(plan, host_name)
            && host_doc.is_some_and(|h| h.units.values().all(|r| r.work.is_none()))
            && !plan.hold.held;

        // 8b. Host keeps a newer or unknown-age version (when compared in this round).
        if !is_requested
            && let Some(r) = rec
            && let Some(inst) = &r.installed
            && plan
                .ages
                .get(&(unit.to_owned(), inst.clone(), r.build.clone()))
                .is_some_and(|(beside, age)| {
                    beside == want && matches!(age, proof::Age::Newer | proof::Age::Unknown(_))
                })
            && let Some(why) = plan.stays(host_name, unit, r, want)
        {
            let reason =
                clean_reason(Some(&why)).or_else(|| Some("installed version is newer".into()));
            return make(RollState::Stalled, reason, None, None);
        }

        // 8c. Previous failure of the target build on this host.
        if self.forced_ask.is_none()
            && let Some(r) = rec
        {
            let target_build = expected_build.or_else(|| {
                host_doc
                    .and_then(|h| plan.latest_attempt(unit, want, &h.platform, None))
                    .map(|(id, _)| id.as_str())
            });
            if let Some(b) = target_build.filter(|b| r.failed_builds.contains(*b)) {
                let fallback = format!("{b} failed before");
                let reason = clean_reason(plan.stalled.get(unit).map(String::as_str))
                    .or_else(|| clean_reason(r.reason.as_deref()))
                    .or_else(|| clean_reason(Some(&fallback)));
                return make(
                    RollState::Stalled,
                    reason,
                    self.non_flight_way.clone(),
                    None,
                );
            }
        }

        // 8d. Admission stall or proof wait for this unit (superseded by a forced override).
        let stall_applies = self.forced_ask.is_none()
            && self
                .signed_stall
                .as_ref()
                .is_none_or(|hs| hs.contains(host_name));
        if stall_applies && let Some(why) = plan.stalled.get(unit) {
            let reason = clean_reason(Some(why));
            if is_waiting_reason(why) && !behind {
                return make(RollState::Waiting, reason, None, None);
            }
            return make(
                RollState::Stalled,
                reason.or_else(|| Some("roll stalled".into())),
                self.non_flight_way.clone(),
                None,
            );
        }

        // 8e. Cancelled order for the current build.
        if let Some(c) = plan.cancelled.get(unit)
            && expected_build.is_none_or(|b| b == c.build)
        {
            let reason = clean_reason(Some(&c.reason)).or_else(|| Some("roll cancelled".into()));
            return make(
                RollState::Stalled,
                reason,
                self.non_flight_way.clone(),
                None,
            );
        }

        // 8f. Forced override or signed ask stalled on a replaced/waiting build or refusal.
        if let Some(ask) = self.forced_ask {
            let held_build = ask
                .builds
                .values()
                .any(|b| plan.retried.contains_key(b) || plan.waiting_for(b, false));
            if ask.put_back > 0 || held_build {
                let reason = plan
                    .blocked
                    .as_deref()
                    .filter(|b| b.contains(unit) || b.contains(host_name))
                    .and_then(|b| clean_reason(Some(b)))
                    .or_else(|| Some("override roll stalled".into()));
                return make(
                    RollState::Stalled,
                    reason,
                    self.non_flight_way.clone(),
                    None,
                );
            }
        }
        if let Some(ask) = signed_ask
            && let Some(signed) = &ask.signed
        {
            let b = &signed.order.operation.build;
            if plan.retried.contains_key(b) || plan.waiting_for(b, true) {
                let fallback = format!("signed order build {b} waiting for fresh proof");
                let reason = clean_reason(plan.stalled.get(unit).map(String::as_str))
                    .or_else(|| clean_reason(Some(&fallback)));
                return make(
                    RollState::Stalled,
                    reason,
                    self.non_flight_way.clone(),
                    None,
                );
            }
            if plan.flight.is_none()
                && plan.stalled_orders.get(unit) == Some(&ask.version)
                && let Some(why) = plan.blocked.as_deref()
            {
                let reason = clean_reason(Some(why));
                if is_waiting_reason(why) && !behind {
                    return make(RollState::Waiting, reason, None, None);
                }
                return make(
                    RollState::Stalled,
                    reason.or_else(|| Some("signed order stalled".into())),
                    self.non_flight_way.clone(),
                    None,
                );
            }
        }

        // 8g. Another unit currently has the fleet flight.
        if let Some(f) = &plan.flight {
            let why = format!("waiting for {} on {}", f.op().unit, f.op().host);
            return make(RollState::Waiting, clean_reason(Some(&why)), None, None);
        }

        // 8h. Deploy is held and this unit is queued to roll when released.
        if plan.hold.held && plan.would.as_ref().is_some_and(|w| w.contains_key(unit)) {
            return make(
                RollState::Waiting,
                Some("deploy is held".into()),
                None,
                None,
            );
        }

        // 8i. Fleet-wide blocker from an unreadable host or missing/invalid rules.
        if !self.unreadable.is_empty() {
            let fallback = format!("unreadable host reports for {}", self.unreadable.join(", "));
            let reason =
                clean_reason(plan.blocked.as_deref()).or_else(|| clean_reason(Some(&fallback)));
            return make(RollState::Blocked, reason, None, None);
        }
        if let Some(why) = plan.blocked.as_deref()
            && (why == "missing rules" || why == "invalid doc.rules.v2")
        {
            return make(RollState::Blocked, clean_reason(Some(why)), None, None);
        }
        if plan.hold.held {
            return make(
                RollState::Waiting,
                Some("deploy is held".into()),
                None,
                None,
            );
        }

        // 8j. Behind health threshold without an active flight.
        if behind {
            let reason =
                clean_reason(plan.blocked.as_deref()).or_else(|| Some("roll behind".into()));
            return make(
                RollState::Stalled,
                reason,
                self.non_flight_way.clone(),
                None,
            );
        }

        // 8k. Waiting for its turn.
        make(
            RollState::Waiting,
            Some("waiting for its turn".into()),
            None,
            None,
        )
    }

    fn unreadable_reason(&self) -> Option<String> {
        if self.unreadable.is_empty() {
            return None;
        }
        let fallback = format!("unreadable host reports for {}", self.unreadable.join(", "));
        self.plan
            .blocked
            .as_deref()
            .filter(|b| b.starts_with("unreadable host reports for "))
            .and_then(|b| clean_reason(Some(b)))
            .or_else(|| clean_reason(Some(&fallback)))
    }

    fn build(&self, at: &str) -> UnitConclusion {
        let mut target_hosts = Set::new();
        for (name, host) in self.hosts {
            if host.units.contains_key(self.unit) && is_host(name) {
                target_hosts.insert(name.as_str());
            }
        }
        if let Some(f) = self.unit_flight
            && is_host(&f.op().host)
        {
            target_hosts.insert(f.op().host.as_str());
        }
        for (name, f) in &self.plan.ended {
            if f.op().unit == self.unit && is_host(name) {
                target_hosts.insert(name.as_str());
            }
        }
        for ask in self.plan.asks.values() {
            if ask.unit == self.unit
                && let Some(signed) = &ask.signed
                && is_host(&signed.order.operation.host)
            {
                target_hosts.insert(signed.order.operation.host.as_str());
            }
        }

        let mut host_map = Map::new();
        for host_name in target_hosts {
            host_map.insert(host_name.to_owned(), self.host_conclusion(host_name));
        }

        let first_ask = admit::requests(self.plan)
            .into_iter()
            .map(|(_, r)| r)
            .chain(self.plan.asks.values())
            .find(|r| r.unit == self.unit);

        let wanted = valid_head(
            self.unit_flight
                .map(|f| f.op().version.as_str())
                .or_else(|| self.forced_ask.map(|r| r.version.as_str()))
                .or_else(|| self.plan.wanted.get(self.unit).map(String::as_str))
                .or_else(|| first_ask.map(|r| r.version.as_str()))
                .or_else(|| host_map.values().find_map(|h| h.wanted.as_deref())),
        );

        let unreadable_reason = self.unreadable_reason();
        let (state, reason, way, order) = if host_map.is_empty() {
            if let Some(why) = unreadable_reason {
                (RollState::Blocked, Some(why), None, None)
            } else if let Some(why) = self.plan.stalled.get(self.unit) {
                let reason = clean_reason(Some(why));
                if is_waiting_reason(why) {
                    (RollState::Waiting, reason, None, None)
                } else {
                    (
                        RollState::Stalled,
                        reason.or_else(|| Some("roll stalled".into())),
                        self.non_flight_way.clone(),
                        None,
                    )
                }
            } else {
                (RollState::Waiting, None, None, None)
            }
        } else if let Some(primary) = self
            .unit_flight
            .and_then(|f| host_map.get(&f.op().host))
            .filter(|h| h.state == RollState::Blocked)
            .or_else(|| {
                self.plan
                    .ended
                    .iter()
                    .filter(|(_, f)| f.op().unit == self.unit)
                    .find_map(|(name, _)| {
                        host_map.get(name).filter(|h| h.state == RollState::Blocked)
                    })
            })
            .or_else(|| host_map.values().find(|h| h.state == RollState::Blocked))
        {
            let order = self
                .unit_flight
                .and_then(|f| valid_order(f.id()))
                .or_else(|| primary.order.clone());
            (
                RollState::Blocked,
                primary
                    .reason
                    .clone()
                    .or_else(|| Some("roll blocked".into())),
                primary.way.clone(),
                order,
            )
        } else if let Some(rolling) = host_map.values().find(|h| h.state == RollState::Rolling) {
            (RollState::Rolling, None, None, rolling.order.clone())
        } else if let Some(primary) = host_map.values().find(|h| h.state == RollState::Stalled) {
            let reason = self
                .forced_ask
                .is_none()
                .then(|| self.plan.stalled.get(self.unit))
                .flatten()
                .filter(|why| !is_waiting_reason(why))
                .and_then(|why| clean_reason(Some(why)))
                .or_else(|| primary.reason.clone())
                .or_else(|| Some("roll stalled".into()));
            let way = primary.way.clone().or_else(|| self.non_flight_way.clone());
            (RollState::Stalled, reason, way, None)
        } else if let Some(why) = unreadable_reason {
            (RollState::Blocked, Some(why), None, None)
        } else if let Some(primary) = host_map.values().find(|h| h.state == RollState::Waiting) {
            let reason = self
                .forced_ask
                .is_none()
                .then(|| self.plan.stalled.get(self.unit))
                .flatten()
                .filter(|why| is_waiting_reason(why))
                .and_then(|why| clean_reason(Some(why)))
                .or_else(|| primary.reason.clone());
            (RollState::Waiting, reason, None, None)
        } else if wanted.is_some() {
            (RollState::Rolled, None, None, None)
        } else {
            (RollState::Waiting, None, None, None)
        };

        UnitConclusion {
            unit: self.unit.to_owned(),
            at: at.to_owned(),
            wanted,
            state,
            reason,
            way,
            order,
            hosts: host_map,
        }
    }
}

/// Compute the rollout conclusion for every known unit from `plan` and the round's host reports.
pub(crate) fn build_all(
    plan: &Plan,
    hosts: &Hosts,
    unreadable: &[String],
    at: &str,
) -> Map<String, UnitConclusion> {
    let mut units = Set::new();
    units.extend(plan.wanted.keys().cloned());
    units.extend(plan.release.units.keys().cloned());
    units.extend(plan.stalled.keys().cloned());
    units.extend(plan.stalled_orders.keys().cloned());
    units.extend(plan.ways.keys().cloned());
    units.extend(plan.cancelled.keys().cloned());
    units.extend(plan.asks.values().map(|r| r.unit.clone()));
    if let Some(f) = &plan.flight {
        units.insert(f.op().unit.clone());
    }
    units.extend(plan.ended.values().map(|f| f.op().unit.clone()));
    if let Some(would) = &plan.would {
        units.extend(would.keys().cloned());
    }
    for host in hosts.values() {
        units.extend(host.units.keys().cloned());
    }
    units.retain(|u| is_unit(u));

    let mut out = Map::new();
    for unit in units {
        let built = UnitCtx::new(plan, hosts, unreadable, &unit).build(at);
        out.insert(unit, built);
    }
    out
}

async fn set_is_at(h: &dyn Hub, at: Revision) -> Result<bool> {
    Ok(h.doc_get(SET).await?.is_some_and(|doc| doc.revision == at))
}

/// Write each unit's `doc.deploy.unit.<unit>` conclusion after `doc.deploy.set` has been
/// saved at `set_rev`. Stops without overwriting if a newer round has already updated the set.
pub(crate) async fn sync(
    h: &dyn Hub,
    schemas: &Schemas,
    plan: &Plan,
    hosts: &Hosts,
    unreadable: &[String],
    set_rev: Revision,
) -> Result<()> {
    let at = if is_stamp(&plan.last_round) {
        plan.last_round.clone()
    } else {
        stamp(h)
    };
    let docs = build_all(plan, hosts, unreadable, &at);
    let mut keys = Set::new();
    for (unit, doc) in &docs {
        let key = doc_key(unit)?;
        let value = serde_json::to_value(doc)?;
        schemas.check("doc.deploy.unit.v1", &value)?;
        keys.insert(key.clone());
        loop {
            // Read the target revision BEFORE checking `SET` and always write so a
            // newer round advances the document revision and a stale round paused
            // mid-sync cannot commit after it.
            let revision = h.doc_get(&key).await?.map_or(Revision(0), |d| d.revision);
            if !set_is_at(h, set_rev).await? {
                return Ok(());
            }
            match put(h, &key, value.clone(), revision).await {
                Ok(_) => break,
                Err(e) if conflict(&e) => continue,
                Err(e) => return Err(e),
            }
        }
    }
    // Only delete retired unit documents when every host report was readable.
    if unreadable.is_empty() {
        for key in h.doc_keys(PREFIX).await? {
            if keys.contains(&key) {
                continue;
            }
            loop {
                let Some(existing) = h.doc_get(&key).await? else {
                    break;
                };
                if !set_is_at(h, set_rev).await? {
                    return Ok(());
                }
                match h.doc_delete(&key, existing.revision).await {
                    Ok(()) => break,
                    Err(HubError::Conflict { .. }) => continue,
                    Err(e) => return Err(e.into()),
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::clock::parse_stamp;
    use hgl_ai_kit::hub::memory::MemoryHub;
    use proof::{Age, Artifact, Cancelled};
    use proto::Order;

    const AT: &str = "20270102T120000Z";
    const V1: &str = "4c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f";
    const V2: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678";
    const B1: &str = "20270102-110000-111111";
    const B2: &str = "20270102-120000-222222";

    fn host_with(platform: &str, units: &[(&str, Option<&str>, &str)]) -> Host {
        let mut h = Host {
            platform: platform.into(),
            ..Host::default()
        };
        for &(unit, installed, build) in units {
            let r = Record {
                deploy: DeployRecord {
                    installed: installed.map(str::to_owned),
                    ..DeployRecord::default()
                },
                build: build.into(),
                ..Record::default()
            };
            h.units.insert(unit.into(), r);
        }
        h
    }

    fn flight(id: &str, host: &str, unit: &str, version: &str, prior: &str, build: &str) -> Flight {
        Flight {
            signed: SignedOrder {
                order: Order {
                    id: id.into(),
                    operation: Operation {
                        unit: unit.into(),
                        host: host.into(),
                        version: version.into(),
                        prior: prior.into(),
                        build: build.into(),
                    },
                },
                signer: "signer".into(),
                signature: "signature".into(),
            },
            prior_build: B1.into(),
            platform: "linux-x86_64".into(),
            without: vec![],
            force: None,
            request: None,
            proof: None,
            blocked: None,
        }
    }

    fn check_all(schemas: &Schemas, docs: &Map<String, UnitConclusion>) {
        for (unit, doc) in docs {
            let value = serde_json::to_value(doc).unwrap();
            schemas
                .check("doc.deploy.unit.v1", &value)
                .unwrap_or_else(|e| panic!("{unit} failed schema: {e}: {value}"));
        }
    }

    #[test]
    fn rolled_rolling_waiting_stalled_blocked_and_no_wanted() {
        let schemas = Schemas::built().unwrap();

        // 1. Rolled across two hosts.
        let mut plan = Plan::default();
        plan.wanted.insert("bridge".into(), V2.into());
        let mut hosts = Hosts::new();
        hosts.insert(
            "host-a".into(),
            host_with("linux-x86_64", &[("bridge", Some(V2), B2)]),
        );
        hosts.insert(
            "host-b".into(),
            host_with("linux-x86_64", &[("bridge", Some(V2), B2)]),
        );
        let docs = build_all(&plan, &hosts, &[], AT);
        check_all(&schemas, &docs);
        let bridge = &docs["bridge"];
        assert_eq!(bridge.state, RollState::Rolled);
        assert_eq!(bridge.wanted.as_deref(), Some(V2));
        assert!(bridge.reason.is_none() && bridge.way.is_none() && bridge.order.is_none());
        assert_eq!(bridge.hosts["host-a"].state, RollState::Rolled);
        assert_eq!(bridge.hosts["host-b"].state, RollState::Rolled);

        // 2. Rolling on host-a, waiting on host-b.
        hosts
            .get_mut("host-a")
            .unwrap()
            .units
            .get_mut("bridge")
            .unwrap()
            .installed = Some(V1.into());
        hosts
            .get_mut("host-b")
            .unwrap()
            .units
            .get_mut("bridge")
            .unwrap()
            .installed = Some(V1.into());
        plan.flight = Some(flight("order-0001-a1b2c3", "host-a", "bridge", V2, V1, B2));
        let docs = build_all(&plan, &hosts, &[], AT);
        check_all(&schemas, &docs);
        let bridge = &docs["bridge"];
        assert_eq!(bridge.state, RollState::Rolling);
        assert_eq!(bridge.order.as_deref(), Some("order-0001-a1b2c3"));
        assert!(bridge.reason.is_none());
        assert_eq!(bridge.hosts["host-a"].state, RollState::Rolling);
        assert_eq!(
            bridge.hosts["host-a"].order.as_deref(),
            Some("order-0001-a1b2c3")
        );
        assert_eq!(bridge.hosts["host-b"].state, RollState::Waiting);
        assert_eq!(
            bridge.hosts["host-b"].reason.as_deref(),
            Some("waiting for host-a")
        );

        // 3. Waiting for release tests on host-a.
        let mut plan = Plan::default();
        plan.wanted.insert("tester".into(), V2.into());
        plan.stalled.insert(
            "tester".into(),
            format!("waiting for release tests of {B2}"),
        );
        plan.ways.insert(
            "tester".into(),
            format!("hgl-ai deploy override roll tester@{V2} --reason TEXT"),
        );
        let mut hosts = Hosts::new();
        hosts.insert(
            "host-a".into(),
            host_with("macos-arm64", &[("tester", Some(V1), B1)]),
        );
        let docs = build_all(&plan, &hosts, &[], AT);
        check_all(&schemas, &docs);
        let tester = &docs["tester"];
        assert_eq!(tester.state, RollState::Waiting);
        assert_eq!(
            tester.reason.as_deref(),
            Some(format!("waiting for release tests of {B2}").as_str())
        );
        assert!(tester.way.is_none());
        assert_eq!(tester.hosts["host-a"].state, RollState::Waiting);

        // Once FleetHealth flags `behind-`, that same wait becomes `stalled` with `way`.
        plan.health
            .active
            .insert("host-a".into(), Set::from([format!("behind-{V2}")]));
        let docs = build_all(&plan, &hosts, &[], AT);
        check_all(&schemas, &docs);
        let tester = &docs["tester"];
        assert_eq!(tester.state, RollState::Stalled);
        assert!(tester.way.as_deref().unwrap().contains("override roll"));
        assert_eq!(tester.hosts["host-a"].state, RollState::Stalled);

        // 4. Stalled on host-a, rolled on host-b.
        let mut plan = Plan::default();
        plan.wanted.insert("builder".into(), V2.into());
        plan.stalled.insert(
            "builder".into(),
            "run 20270102-120100-333333 did not pass".into(),
        );
        plan.ways.insert(
            "builder".into(),
            format!("hgl-ai deploy override roll builder@{V2} --reason TEXT"),
        );
        let mut hosts = Hosts::new();
        hosts.insert(
            "host-a".into(),
            host_with("linux-x86_64", &[("builder", Some(V1), B1)]),
        );
        hosts.insert(
            "host-b".into(),
            host_with("macos-arm64", &[("builder", Some(V2), B2)]),
        );
        let docs = build_all(&plan, &hosts, &[], AT);
        check_all(&schemas, &docs);
        let builder = &docs["builder"];
        assert_eq!(builder.state, RollState::Stalled);
        assert_eq!(
            builder.reason.as_deref(),
            Some("run 20270102-120100-333333 did not pass")
        );
        assert!(
            builder
                .way
                .as_deref()
                .unwrap()
                .starts_with("hgl-ai deploy override roll ")
        );
        assert_eq!(builder.hosts["host-a"].state, RollState::Stalled);
        assert_eq!(builder.hosts["host-b"].state, RollState::Rolled);

        // 5. Blocked flight because host-a does not report.
        let mut plan = Plan::default();
        plan.wanted.insert("deploy".into(), V2.into());
        plan.flight = Some(flight("order-0002-d4e5f6", "host-a", "deploy", V2, V1, B2));
        plan.ways.insert(
            "deploy".into(),
            "hgl-ai deploy override end order-0002-d4e5f6 --reason TEXT".into(),
        );
        let now = parse_stamp(AT).unwrap();
        let mut hosts = Hosts::new();
        hosts.insert(
            "host-a".into(),
            host_with("linux-x86_64", &[("deploy", Some(V1), B1)]),
        );
        plan.health.observe(
            "host-a",
            None,
            V2,
            &Map::new(),
            now,
            &limits::Limits::default(),
        );
        let docs = build_all(&plan, &hosts, &[], AT);
        check_all(&schemas, &docs);
        let deploy_doc = &docs["deploy"];
        assert_eq!(deploy_doc.state, RollState::Blocked);
        assert_eq!(deploy_doc.reason.as_deref(), Some("host-a does not report"));
        assert_eq!(
            deploy_doc.way.as_deref(),
            Some("hgl-ai deploy override end order-0002-d4e5f6 --reason TEXT")
        );
        assert_eq!(deploy_doc.order.as_deref(), Some("order-0002-d4e5f6"));
        assert_eq!(deploy_doc.hosts["host-a"].state, RollState::Blocked);
        assert_eq!(
            deploy_doc.hosts["host-a"].order.as_deref(),
            Some("order-0002-d4e5f6")
        );

        // 6. No wanted version on a host -> waiting (never rolled).
        let plan = Plan::default();
        let mut hosts = Hosts::new();
        hosts.insert(
            "host-a".into(),
            host_with("linux-x86_64", &[("watcher", Some(V1), B1)]),
        );
        let docs = build_all(&plan, &hosts, &[], AT);
        check_all(&schemas, &docs);
        assert_eq!(docs["watcher"].state, RollState::Waiting);
        assert!(docs["watcher"].wanted.is_none());
        assert_eq!(docs["watcher"].hosts["host-a"].state, RollState::Waiting);
    }

    #[test]
    fn held_cancelled_newer_ended_unreadable_and_multiline_sanitization() {
        let schemas = Schemas::built().unwrap();

        // Deploy held with a queued unit.
        let mut plan = Plan::default();
        plan.wanted.insert("bridge".into(), V2.into());
        plan.hold.held = true;
        plan.would = Some(Map::from([(
            "bridge".into(),
            Would {
                version: V2.into(),
                host: "host-a".into(),
                build: B2.into(),
                next: true,
            },
        )]));
        let mut hosts = Hosts::new();
        hosts.insert(
            "host-a".into(),
            host_with("linux-x86_64", &[("bridge", Some(V1), B1)]),
        );
        let docs = build_all(&plan, &hosts, &[], AT);
        check_all(&schemas, &docs);
        assert_eq!(docs["bridge"].state, RollState::Waiting);
        assert_eq!(docs["bridge"].reason.as_deref(), Some("deploy is held"));

        // Host keeps newer installed version -> stalled without way.
        let mut plan = Plan::default();
        plan.wanted.insert("bridge".into(), V1.into());
        plan.ages.insert(
            ("bridge".into(), V2.into(), B2.into()),
            (V1.into(), Age::Newer),
        );
        let mut hosts = Hosts::new();
        hosts.insert(
            "host-a".into(),
            host_with("linux-x86_64", &[("bridge", Some(V2), B2)]),
        );
        let docs = build_all(&plan, &hosts, &[], AT);
        check_all(&schemas, &docs);
        assert_eq!(docs["bridge"].state, RollState::Stalled);
        assert!(docs["bridge"].way.is_none());

        // Rebuild of same version stalled while host still has old build -> stalled.
        let mut plan = Plan::default();
        plan.wanted.insert("bridge".into(), V2.into());
        plan.stalled
            .insert("bridge".into(), "artifact failed".into());
        plan.builds.insert(
            B2.into(),
            Artifact {
                unit: "bridge".into(),
                version: V2.into(),
                platform: "linux-x86_64".into(),
                without: vec![],
                passed: false,
                evidence: "doc.builder.build.x".into(),
                seq: 10,
                names: None,
            },
        );
        let mut hosts = Hosts::new();
        hosts.insert(
            "host-a".into(),
            host_with("linux-x86_64", &[("bridge", Some(V2), B1)]),
        );
        let docs = build_all(&plan, &hosts, &[], AT);
        check_all(&schemas, &docs);
        assert_eq!(docs["bridge"].state, RollState::Stalled);
        assert_eq!(docs["bridge"].hosts["host-a"].state, RollState::Stalled);

        // Ended flight with pin repair way -> blocked with order and way.
        let mut plan = Plan::default();
        plan.wanted.insert("bridge".into(), V2.into());
        plan.ended.insert(
            "host-a".into(),
            flight("order-0005-abcdef", "host-a", "bridge", V2, V1, B2),
        );
        plan.pin_orders
            .insert("bridge".into(), "order-0005-abcdef".into());
        plan.ways.insert(
            "bridge".into(),
            "hgl-ai rules set pins.bridge '{}' --reason TEXT".into(),
        );
        plan.blocked = Some("bridge was rolled back on host-a, rules refuse its pin".into());
        let mut hosts = Hosts::new();
        hosts.insert(
            "host-a".into(),
            host_with("linux-x86_64", &[("bridge", Some(V1), B1)]),
        );
        let docs = build_all(&plan, &hosts, &[], AT);
        check_all(&schemas, &docs);
        assert_eq!(docs["bridge"].state, RollState::Blocked);
        assert_eq!(docs["bridge"].order.as_deref(), Some("order-0005-abcdef"));
        assert!(
            docs["bridge"]
                .way
                .as_deref()
                .unwrap()
                .starts_with("hgl-ai rules set pins.")
        );

        // Multiline and overlong reason is sanitized to valid single-line <= 400 chars.
        let mut plan = Plan::default();
        plan.wanted.insert("bridge".into(), V2.into());
        plan.cancelled.insert(
            "bridge".into(),
            Cancelled {
                build: B2.into(),
                order: 3,
                reason: format!("line one\nline two\r\n{}", "x".repeat(500)),
            },
        );
        let docs = build_all(&plan, &hosts, &[], AT);
        check_all(&schemas, &docs);
        let reason = docs["bridge"].reason.as_deref().unwrap();
        assert!(!reason.contains('\n') && !reason.contains('\r'));
        assert!(reason.chars().count() <= MAX_REASON_CHARS);

        // Unreadable host report blocks unrolled hosts while leaving rolled hosts rolled.
        let mut plan = Plan::default();
        plan.wanted.insert("bridge".into(), V2.into());
        plan.blocked = Some("unreadable host reports for host-bad".into());
        let mut hosts = Hosts::new();
        hosts.insert(
            "host-a".into(),
            host_with("linux-x86_64", &[("bridge", Some(V1), B1)]),
        );
        hosts.insert(
            "host-b".into(),
            host_with("linux-x86_64", &[("bridge", Some(V2), B2)]),
        );
        let docs = build_all(&plan, &hosts, &["host-bad".into()], AT);
        check_all(&schemas, &docs);
        assert_eq!(docs["bridge"].state, RollState::Blocked);
        assert_eq!(docs["bridge"].hosts["host-a"].state, RollState::Blocked);
        assert_eq!(docs["bridge"].hosts["host-b"].state, RollState::Rolled);
    }

    #[tokio::test(start_paused = true)]
    async fn sync_writes_updates_deletes_and_yields_to_newer_set_revision() {
        let schemas = Schemas::built().unwrap();
        let (memory, _) = MemoryHub::scripted();
        let hub = memory.connect("deploy");

        let mut plan = Plan {
            last_round: AT.into(),
            ..Plan::default()
        };
        plan.wanted.insert("bridge".into(), V2.into());
        plan.wanted.insert("builder".into(), V2.into());
        let mut hosts = Hosts::new();
        hosts.insert(
            "host-a".into(),
            host_with(
                "linux-x86_64",
                &[("bridge", Some(V2), B2), ("builder", Some(V1), B1)],
            ),
        );
        let rev1 = plan.save(&hub, Revision(0)).await.unwrap();
        sync(&hub, &schemas, &plan, &hosts, &[], rev1)
            .await
            .unwrap();

        let bridge_doc = hub
            .doc_get("doc.deploy.unit.bridge")
            .await
            .unwrap()
            .unwrap();
        let bridge: UnitConclusion = serde_json::from_value(bridge_doc.value.clone()).unwrap();
        assert_eq!(bridge.state, RollState::Rolled);
        let builder_doc = hub
            .doc_get("doc.deploy.unit.builder")
            .await
            .unwrap()
            .unwrap();
        let builder: UnitConclusion = serde_json::from_value(builder_doc.value.clone()).unwrap();
        assert_eq!(builder.state, RollState::Waiting);

        // Retiring `builder` removes `doc.deploy.unit.builder` when all hosts are readable.
        plan.wanted.remove("builder");
        hosts.get_mut("host-a").unwrap().units.remove("builder");
        let rev2 = plan.save(&hub, rev1).await.unwrap();
        // With an unreadable host, retired docs are preserved.
        sync(&hub, &schemas, &plan, &hosts, &["host-x".into()], rev2)
            .await
            .unwrap();
        assert!(
            hub.doc_get("doc.deploy.unit.builder")
                .await
                .unwrap()
                .is_some()
        );
        sync(&hub, &schemas, &plan, &hosts, &[], rev2)
            .await
            .unwrap();
        assert!(
            hub.doc_get("doc.deploy.unit.builder")
                .await
                .unwrap()
                .is_none()
        );

        // Stale sync paused right before writing cannot overwrite a newer round even when the
        // newer round keeps the same rolled conclusion.
        let mut stale_plan = plan.clone_for_test();
        stale_plan
            .stalled
            .insert("bridge".into(), "stale failure".into());
        let mut stale_hosts = Hosts::new();
        stale_hosts.insert(
            "host-a".into(),
            host_with("linux-x86_64", &[("bridge", Some(V1), B1)]),
        );

        let gate = memory.gate("put:doc.deploy.unit.bridge");
        let stale_sync = sync(&hub, &schemas, &stale_plan, &stale_hosts, &[], rev2);
        tokio::pin!(stale_sync);
        tokio::select! {
            () = gate.reached() => {}
            result = &mut stale_sync => panic!("stale sync passed gated write: {result:?}"),
        }

        // Newer round saves `SET` at `rev3` and finishes its sync while stale sync is paused.
        let rev3 = plan.save(&hub, rev2).await.unwrap();
        gate.open();
        let newer_sync = sync(&hub, &schemas, &plan, &hosts, &[], rev3);
        let (stale_res, newer_res) = tokio::join!(stale_sync, newer_sync);
        stale_res.unwrap();
        newer_res.unwrap();

        let after: UnitConclusion = serde_json::from_value(
            hub.doc_get("doc.deploy.unit.bridge")
                .await
                .unwrap()
                .unwrap()
                .value,
        )
        .unwrap();
        assert_eq!(after.state, RollState::Rolled);
    }

    #[test]
    fn unreadable_forced_signed_refusal_and_flight_way_scoping() {
        let schemas = Schemas::built().unwrap();

        // 1. Unreadable host prevents concluding Rolled (all readable hosts rolled) or bare Waiting (no readable hosts).
        let mut plan = Plan {
            blocked: Some("unreadable host reports for host-bad".into()),
            ..Plan::default()
        };
        plan.wanted.insert("bridge".into(), V2.into());
        plan.wanted.insert("watcher".into(), V2.into());
        let mut hosts = Hosts::new();
        hosts.insert(
            "host-a".into(),
            host_with("linux-x86_64", &[("bridge", Some(V2), B2)]),
        );
        let docs = build_all(&plan, &hosts, &["host-bad".into()], AT);
        check_all(&schemas, &docs);
        assert_eq!(docs["bridge"].state, RollState::Blocked);
        assert_eq!(
            docs["bridge"].reason.as_deref(),
            Some("unreadable host reports for host-bad")
        );
        assert_eq!(docs["bridge"].hosts["host-a"].state, RollState::Rolled);
        assert_eq!(docs["watcher"].state, RollState::Blocked);
        assert_eq!(
            docs["watcher"].reason.as_deref(),
            Some("unreadable host reports for host-bad")
        );

        // 2. Healthy forced override queued behind another unit's flight is Waiting, not Stalled on old ordinary stall.
        let mut plan = Plan::default();
        plan.wanted.insert("builder".into(), V2.into());
        plan.stalled.insert(
            "builder".into(),
            "release test failed on linux-x86_64".into(),
        );
        plan.flight = Some(flight("order-0001-aaaa", "host-a", "bridge", V2, V1, B2));
        plan.asks.insert(
            "ov-1".into(),
            Roll {
                unit: "builder".into(),
                version: V2.into(),
                force: Some("ov-1".into()),
                builds: Map::from([("linux-x86_64".into(), B2.into())]),
                ..Roll::default()
            },
        );
        let mut hosts = Hosts::new();
        hosts.insert(
            "host-a".into(),
            host_with(
                "linux-x86_64",
                &[("bridge", Some(V1), B1), ("builder", Some(V1), B1)],
            ),
        );
        let docs = build_all(&plan, &hosts, &[], AT);
        check_all(&schemas, &docs);
        assert_eq!(docs["builder"].state, RollState::Waiting);
        assert_eq!(
            docs["builder"].reason.as_deref(),
            Some("waiting for bridge on host-a")
        );
        assert_eq!(docs["builder"].hosts["host-a"].state, RollState::Waiting);

        // 3. Signed roll request failing in Fleet::refusal surfaces plan.blocked (Stalled or Waiting).
        let signed = flight("signed-0001", "host-a", "tester", V2, V1, B2).signed;
        let mut plan = Plan {
            blocked: Some(format!("artifact {B2} failed")),
            ..Plan::default()
        };
        plan.stalled_orders.insert("tester".into(), V2.into());
        plan.asks.insert(
            "signed-0001".into(),
            Roll {
                unit: "tester".into(),
                version: V2.into(),
                signed: Some(signed),
                ..Roll::default()
            },
        );
        let mut hosts = Hosts::new();
        hosts.insert(
            "host-a".into(),
            host_with("linux-x86_64", &[("tester", Some(V1), B1)]),
        );
        let docs = build_all(&plan, &hosts, &[], AT);
        check_all(&schemas, &docs);
        assert_eq!(docs["tester"].state, RollState::Stalled);
        assert_eq!(
            docs["tester"].reason.as_deref(),
            Some(format!("artifact {B2} failed").as_str())
        );
        plan.blocked = Some(format!("waiting for landing {V2}"));
        let docs = build_all(&plan, &hosts, &[], AT);
        check_all(&schemas, &docs);
        assert_eq!(docs["tester"].state, RollState::Waiting);
        assert_eq!(
            docs["tester"].reason.as_deref(),
            Some(format!("waiting for landing {V2}").as_str())
        );

        // 4. Active flight blocked on host.blocked / broken / missing ignores unrelated way and unrelated plan.blocked.
        let mut plan = Plan {
            flight: Some(flight("order-0009-ffff", "host-a", "bridge", V2, V1, B2)),
            blocked: Some("unrelated fleet blocker for other-unit".into()),
            ..Plan::default()
        };
        plan.ways.insert(
            "bridge".into(),
            format!("hgl-ai deploy override roll bridge@{V2} --reason TEXT"),
        );
        let mut host_a = host_with("linux-x86_64", &[("bridge", Some(V1), B1)]);
        host_a.blocked = Some("legacy host block".into());
        let mut hosts = Hosts::new();
        hosts.insert("host-a".into(), host_a);
        let docs = build_all(&plan, &hosts, &[], AT);
        check_all(&schemas, &docs);
        assert_eq!(docs["bridge"].state, RollState::Blocked);
        assert_eq!(docs["bridge"].reason.as_deref(), Some("legacy host block"));
        assert!(docs["bridge"].way.is_none());

        // Broken unit on active flight ignores unrelated plan.blocked and uses its own fallback reason.
        let mut host_broken = host_with("linux-x86_64", &[("bridge", Some(V1), B1)]);
        let rec = host_broken.units.get_mut("bridge").unwrap();
        rec.state = State::Broken;
        rec.reason = Some("switch failed".into());
        hosts.insert("host-a".into(), host_broken);
        let docs = build_all(&plan, &hosts, &[], AT);
        check_all(&schemas, &docs);
        assert_eq!(docs["bridge"].state, RollState::Blocked);
        assert_eq!(
            docs["bridge"].reason.as_deref(),
            Some("bridge broken on host-a: switch failed")
        );
        assert!(docs["bridge"].way.is_none());
    }

    impl Plan {
        fn clone_for_test(&self) -> Self {
            serde_json::from_value(serde_json::to_value(self).unwrap()).unwrap()
        }
    }
}
