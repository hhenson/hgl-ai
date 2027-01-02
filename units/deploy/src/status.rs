//! Filtering and human-readable display for `hgl-ai deploy status`.
//!
//! Rollout conclusions are read fresh from `doc.deploy.unit.<unit>` (`doc.deploy.unit.v1`)
//! via the typed contract reader instead of recomputing rollout state from `doc.deploy.set`.
use super::*;
use hgl_ai_kit::command::{Done, Usage};
use hgl_ai_kit::hub::{is_head, is_host};

pub const USAGE: &str =
    "usage: hgl-ai deploy status [--host HOST] [--unit UNIT] [--waiting] [--stalled]";

const FLIGHT_HEADERS: &[&str] = &["KIND", "ID", "HOST", "UNIT", "VERSION", "DETAIL"];
const UNIT_HEADERS: &[&str] = &[
    "HOST",
    "UNIT",
    "INSTALLED",
    "PRIOR",
    "KIT",
    "KIT-AGE",
    "STATE",
    "REASON",
];
const WAY_HEADERS: &[&str] = &["UNIT", "COMMAND"];
const WOULD_HEADERS: &[&str] = &["UNIT", "HOST", "VERSION", "BUILD", "ORDER"];
const RESTART_HEADERS: &[&str] = &["HOST", "HOLD", "STATE", "COMMAND"];

/// A unit's name, as `file.unit.v1` has it: `^[a-z][a-z0-9-]{0,31}$`.
fn is_unit(s: &str) -> bool {
    is_host(s) && s.starts_with(|c: char| c.is_ascii_lowercase())
}

pub(crate) fn host_name(doc_key: &str) -> &str {
    doc_key.strip_prefix("doc.deploy.host.").unwrap_or(doc_key)
}

fn unit_doc_name(doc_key: &str) -> &str {
    doc_key.strip_prefix(conclusion::PREFIX).unwrap_or(doc_key)
}

pub(crate) fn short_ver(v: Option<&str>) -> String {
    match v {
        None | Some("") => "-".into(),
        Some(s) if is_head(s) => s[..12].into(),
        Some(s) => s.into(),
    }
}

fn escape_cell(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.extend(c.escape_default()),
            c => out.push(c),
        }
    }
    out
}

fn is_waiting_state(state: RollState) -> bool {
    state != RollState::Rolled
}

fn is_stalled_state(state: RollState) -> bool {
    matches!(state, RollState::Stalled | RollState::Blocked)
}

fn read_unit_doc(key_unit: &str, value: &Value) -> Option<UnitConclusion> {
    let doc: UnitConclusion = hgl_ai_kit::contract::read(value).ok()?;
    if doc.unit != key_unit || !doc.hosts.keys().all(|h| is_host(h)) {
        return None;
    }
    Some(doc)
}

fn parse_unit_docs(units_val: &Value) -> (Map<String, UnitConclusion>, Set<String>) {
    let mut parsed = Map::new();
    let mut unreadable = Set::new();
    if let Some(map) = units_val.as_object() {
        for (unit, val) in map {
            match read_unit_doc(unit, val) {
                Some(doc) => {
                    parsed.insert(unit.clone(), doc);
                }
                None => {
                    unreadable.insert(unit.clone());
                }
            }
        }
    }
    (parsed, unreadable)
}

/// Re-summarize a unit conclusion for a filtered subset of its hosts so JSON never pairs a
/// narrowed `hosts` map with another host's `state`, `reason`, `way`, or `order`.
fn summarize_unit_doc(
    doc: &UnitConclusion,
    kept_hosts: Map<String, HostConclusion>,
    host_scoped: bool,
    force_resummarize: bool,
) -> UnitConclusion {
    if kept_hosts.is_empty() {
        return UnitConclusion {
            hosts: kept_hosts,
            ..doc.clone()
        };
    }
    if !host_scoped && !force_resummarize && kept_hosts.len() == doc.hosts.len() {
        return doc.clone();
    }
    let unit_fallback_way = |hosts: &Map<String, HostConclusion>| {
        let owned_by_other = doc.way.as_ref().is_some_and(|w| {
            doc.hosts
                .iter()
                .any(|(h, other)| !hosts.contains_key(h) && other.way.as_ref() == Some(w))
        });
        (!owned_by_other).then(|| doc.way.clone()).flatten()
    };
    if host_scoped {
        let hc = kept_hosts.values().next().expect("non-empty kept_hosts");
        let wanted = hc.wanted.clone().or_else(|| doc.wanted.clone());
        let state = if hc.state == RollState::Rolled && wanted.is_none() {
            RollState::Waiting
        } else {
            hc.state
        };
        let way = hc.way.clone().or_else(|| {
            is_stalled_state(state)
                .then(|| unit_fallback_way(&kept_hosts))
                .flatten()
        });
        return UnitConclusion {
            unit: doc.unit.clone(),
            at: doc.at.clone(),
            wanted,
            state,
            reason: hc.reason.clone(),
            way,
            order: hc.order.clone(),
            hosts: kept_hosts,
        };
    }
    // Preserve unit-level aggregate block/stall (e.g. unreadable peer host while readable
    // hosts are rolled) when neither the original nor kept hosts carry a stalled/blocked state.
    if is_stalled_state(doc.state)
        && !doc.hosts.values().any(|hc| is_stalled_state(hc.state))
        && !kept_hosts.values().any(|hc| is_stalled_state(hc.state))
    {
        return UnitConclusion {
            hosts: kept_hosts,
            ..doc.clone()
        };
    }
    let (state, reason, way, order) = if let Some(hc) = kept_hosts
        .values()
        .find(|hc| hc.state == RollState::Blocked)
    {
        (
            RollState::Blocked,
            hc.reason.clone().or_else(|| Some("roll blocked".into())),
            hc.way.clone().or_else(|| unit_fallback_way(&kept_hosts)),
            hc.order.clone(),
        )
    } else if let Some(hc) = kept_hosts
        .values()
        .find(|hc| hc.state == RollState::Rolling)
    {
        (RollState::Rolling, None, None, hc.order.clone())
    } else if let Some(hc) = kept_hosts
        .values()
        .find(|hc| hc.state == RollState::Stalled)
    {
        (
            RollState::Stalled,
            hc.reason.clone().or_else(|| Some("roll stalled".into())),
            hc.way.clone().or_else(|| unit_fallback_way(&kept_hosts)),
            None,
        )
    } else if let Some(hc) = kept_hosts
        .values()
        .find(|hc| hc.state == RollState::Waiting)
    {
        (RollState::Waiting, hc.reason.clone(), None, None)
    } else if doc.wanted.is_some() {
        (RollState::Rolled, None, None, None)
    } else {
        (RollState::Waiting, None, None, None)
    };
    UnitConclusion {
        unit: doc.unit.clone(),
        at: doc.at.clone(),
        wanted: doc.wanted.clone(),
        state,
        reason,
        way,
        order,
        hosts: kept_hosts,
    }
}

#[derive(Clone)]
struct FlightInfo {
    id: String,
    host: String,
    unit: String,
    build: String,
    platform: String,
}

fn flight_info(flight: &Value) -> Option<FlightInfo> {
    let order = &flight["signed"]["order"];
    let host = order["host"].as_str()?;
    let unit = order["unit"].as_str()?;
    Some(FlightInfo {
        id: order["id"].as_str().unwrap_or_default().to_owned(),
        host: host.to_owned(),
        unit: unit.to_owned(),
        build: order["build"].as_str().unwrap_or_default().to_owned(),
        platform: flight["platform"].as_str().unwrap_or_default().to_owned(),
    })
}

fn collect_ended(set: &Value) -> Map<String, FlightInfo> {
    let mut out = Map::new();
    if let Some(map) = set["ended"].as_object() {
        for (host, flight) in map {
            if let Some(info) = flight_info(flight) {
                out.insert(host.clone(), info);
            }
        }
    }
    out
}

fn collect_pending_ends(set: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Some(map) = set["ends"].as_object() {
        for end in map.values() {
            if end["state"] != "pending" {
                continue;
            }
            if let (Some(host), Some(unit)) = (end["host"].as_str(), end["unit"].as_str()) {
                out.push((host.to_owned(), unit.to_owned()));
            }
        }
    }
    out
}

fn collect_missing_hosts(set: &Value) -> Set<String> {
    let mut out = Set::new();
    if let Some(arr) = set["health"]["missing"].as_array() {
        for host in arr.iter().filter_map(Value::as_str) {
            out.insert(host.to_owned());
        }
    }
    if let Some(map) = set["health"]["active"].as_object() {
        for (host, conds) in map {
            if conds.as_array().is_some_and(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .any(|c| c.starts_with("missing-round"))
            }) {
                out.insert(host.clone());
            }
        }
    }
    out
}

#[derive(Default)]
struct IdMeta {
    unit: Map<String, String>,
    platform: Map<String, String>,
    build: Map<String, String>,
}

fn copy_id_meta(meta: &mut IdMeta, src: &str, dst: &str) -> bool {
    let mut changed = false;
    for map in [&mut meta.unit, &mut meta.platform, &mut meta.build] {
        if !map.contains_key(dst)
            && let Some(val) = map.get(src).cloned()
        {
            map.insert(dst.to_owned(), val);
            changed = true;
        }
    }
    changed
}

/// Map build and run IDs in `set` to their owning unit, platform, and build for display and scoping.
fn collect_id_meta(set: &Value) -> IdMeta {
    let mut meta = IdMeta::default();
    if let Some(units) = set["units"].as_object() {
        for (unit, entry) in units {
            let mut builds = Map::new();
            if let Some(ids) = entry["builds"].as_object() {
                for (plat, id) in ids {
                    if let Some(id) = id.as_str() {
                        builds.insert(plat.clone(), id.to_owned());
                        meta.unit.insert(id.to_owned(), unit.clone());
                        meta.platform.insert(id.to_owned(), plat.clone());
                        meta.build.insert(id.to_owned(), id.to_owned());
                    }
                }
            }
            if let Some(ids) = entry["runs"].as_object() {
                for (plat, id) in ids {
                    if let Some(id) = id.as_str() {
                        meta.unit.insert(id.to_owned(), unit.clone());
                        meta.platform.insert(id.to_owned(), plat.clone());
                        if let Some(b) = builds.get(plat) {
                            meta.build.insert(id.to_owned(), b.clone());
                        }
                    }
                }
            }
        }
    }
    for key in ["builds", "unbuilt"] {
        if let Some(builds) = set[key].as_object() {
            for (id, art) in builds {
                if let Some(unit) = art["unit"].as_str() {
                    meta.unit.insert(id.clone(), unit.to_owned());
                }
                if let Some(plat) = art["platform"].as_str().filter(|s| !s.is_empty()) {
                    meta.platform.insert(id.clone(), plat.to_owned());
                }
                meta.build.insert(id.clone(), id.clone());
            }
        }
    }
    if let Some(f) = flight_info(&set["flight"])
        && !f.build.is_empty()
    {
        meta.unit.entry(f.build.clone()).or_insert(f.unit);
        if !f.platform.is_empty() {
            meta.platform.entry(f.build.clone()).or_insert(f.platform);
        }
        meta.build.entry(f.build.clone()).or_insert(f.build);
    }
    if let Some(asks) = set["asks"].as_object() {
        for roll in asks.values() {
            let Some(unit) = roll["unit"].as_str() else {
                continue;
            };
            if let Some(builds) = roll["builds"].as_object() {
                for (plat, id) in builds {
                    if let Some(id) = id.as_str() {
                        meta.unit
                            .entry(id.to_owned())
                            .or_insert_with(|| unit.to_owned());
                        meta.platform
                            .entry(id.to_owned())
                            .or_insert_with(|| plat.clone());
                        meta.build
                            .entry(id.to_owned())
                            .or_insert_with(|| id.to_owned());
                    }
                }
            }
            if let Some(id) = roll["signed"]["order"]["build"].as_str() {
                meta.unit
                    .entry(id.to_owned())
                    .or_insert_with(|| unit.to_owned());
                meta.build
                    .entry(id.to_owned())
                    .or_insert_with(|| id.to_owned());
            }
        }
    }
    loop {
        let mut changed = false;
        if let Some(runs) = set["runs"].as_object() {
            for (build_id, run_id) in runs {
                if let Some(run_id) = run_id.as_str() {
                    changed |= copy_id_meta(&mut meta, build_id, run_id);
                }
            }
        }
        if let Some(displaced) = set["fences"]["displaced"].as_object() {
            for (build_id, runs) in displaced {
                for run_id in runs
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    changed |= copy_id_meta(&mut meta, build_id, run_id);
                }
            }
        }
        if let Some(retried) = set["retried"].as_object() {
            for (old_id, new_id) in retried {
                if let Some(new_id) = new_id.as_str() {
                    changed |= copy_id_meta(&mut meta, old_id, new_id);
                    changed |= copy_id_meta(&mut meta, new_id, old_id);
                }
            }
        }
        if !changed {
            break;
        }
    }
    meta
}

/// `(unit, version)` pairs with more than one signed ask in `set["asks"]`, mapped to their
/// target hosts. Used to prevent ambiguous signed stalls from being attributed to one ask.
fn collect_ambiguous_signed(set: &Value) -> Map<(String, String), Set<String>> {
    let mut counts: Map<(String, String), (usize, Set<String>)> = Map::new();
    if let Some(asks) = set["asks"].as_object() {
        for roll in asks.values() {
            if let (Some(unit), Some(ver), Some(host)) = (
                roll["unit"].as_str(),
                roll["version"].as_str(),
                roll["signed"]["order"]["host"].as_str(),
            ) {
                let entry = counts.entry((unit.to_owned(), ver.to_owned())).or_default();
                entry.0 += 1;
                entry.1.insert(host.to_owned());
            }
        }
    }
    counts
        .into_iter()
        .filter(|(_, (count, _))| *count > 1)
        .map(|(k, (_, hosts))| (k, hosts))
        .collect()
}

/// Hosts targeted by `set["units"][unit]` when that release entry was populated for a signed
/// order round (`conclusion.rs:signed_release_hosts`).
fn signed_release_hosts(set: &Value, unit: &str) -> Option<Set<String>> {
    let units = set["units"].as_object()?;
    if units.len() != 1 {
        return None;
    }
    let entry = units.get(unit)?;
    let ver = entry["version"].as_str()?;
    if set["stalled_orders"][unit].as_str() != Some(ver) {
        return None;
    }
    let builds = entry["builds"].as_object()?;
    if builds.len() != 1 {
        return None;
    }
    let build = builds.values().next()?.as_str()?;
    if let Some(f) = flight_info(&set["flight"])
        && f.unit == unit
        && f.build == build
    {
        return Some(Set::from([f.host]));
    }
    let blocked = set["blocked"].as_str().is_some_and(|s| !s.is_empty());
    let stalled = set["stalled"][unit].as_str().is_some_and(|s| !s.is_empty());
    if blocked && set["flight"].is_null() && !stalled {
        return None;
    }
    let mut hosts = Set::new();
    if let Some(asks) = set["asks"].as_object() {
        for roll in asks.values() {
            let order = &roll["signed"]["order"];
            if roll["unit"].as_str() == Some(unit)
                && roll["version"].as_str() == Some(ver)
                && order["build"].as_str() == Some(build)
                && let Some(h) = order["host"].as_str()
            {
                hosts.insert(h.to_owned());
            }
        }
    }
    (!hosts.is_empty()).then_some(hosts)
}

fn is_other_host_signed_release(set: &Value, host: &str, unit: &str) -> bool {
    signed_release_hosts(set, unit).is_some_and(|hs| !hs.contains(host))
}

/// True when `id` (a build id or one of its release-test run ids) belongs to signed ask(s)
/// targeting other hosts and is not also used by `host` via its active flight, a forced
/// override, an ordinary release entry, or an unadmitted ordinary build for `host`'s platform.
fn is_exclusively_other_host_signed_id(
    set: &Value,
    id_meta: &IdMeta,
    host: &str,
    platform: &str,
    unit: &str,
    id: &str,
) -> bool {
    let build_id = id_meta.build.get(id).map(String::as_str).unwrap_or(id);
    let mut any_signed = false;
    let mut for_host = false;
    if let Some(asks) = set["asks"].as_object() {
        for roll in asks.values() {
            let order = &roll["signed"]["order"];
            if let Some(sh) = order["host"].as_str()
                && order["build"].as_str() == Some(build_id)
            {
                any_signed = true;
                if sh == host {
                    for_host = true;
                }
            }
            if roll["unit"].as_str() == Some(unit)
                && roll["signed"].is_null()
                && !platform.is_empty()
                && roll["builds"][platform].as_str() == Some(build_id)
            {
                for_host = true;
            }
        }
    }
    if !any_signed || for_host {
        return false;
    }
    if let Some(f) = flight_info(&set["flight"])
        && f.host == host
        && f.build == build_id
    {
        return false;
    }
    if !platform.is_empty()
        && !is_other_host_signed_release(set, host, unit)
        && set["units"][unit]["builds"][platform].as_str() == Some(build_id)
    {
        return false;
    }
    if !platform.is_empty()
        && (set["units"][unit]["builds"][platform].is_null()
            || is_other_host_signed_release(set, host, unit))
        && let Some(art) = set["builds"].get(build_id)
        && art["unit"].as_str() == Some(unit)
        && art["platform"].as_str() == Some(platform)
        && art["without"].as_array().is_none_or(Vec::is_empty)
        && art["version"].as_str().is_some_and(|v| {
            set["wanted"][unit].as_str() == Some(v) || has_unsigned_ask_for(set, unit, v)
        })
    {
        return false;
    }
    true
}

fn signed_stall_hosts(set: &Value, unit: &str) -> Option<Set<String>> {
    let ver = set["stalled_orders"][unit].as_str()?;
    let mut hosts = Set::new();
    if let Some(asks) = set["asks"].as_object() {
        for roll in asks.values() {
            if roll["unit"].as_str() == Some(unit)
                && roll["version"].as_str() == Some(ver)
                && let Some(h) = roll["signed"]["order"]["host"].as_str()
            {
                hosts.insert(h.to_owned());
            }
        }
    }
    (!hosts.is_empty()).then_some(hosts)
}

fn has_signed_stall_for(set: &Value, unit: &str, ver: &str) -> bool {
    if set["stalled_orders"][unit].as_str() != Some(ver) {
        return false;
    }
    set["asks"].as_object().is_some_and(|asks| {
        asks.values().any(|roll| {
            roll["unit"].as_str() == Some(unit)
                && roll["version"].as_str() == Some(ver)
                && roll["signed"]["order"]["host"].is_string()
        })
    })
}

fn signed_ask_settled(
    host_val: Option<&Value>,
    unit: &str,
    ver: &str,
    build: Option<&str>,
) -> bool {
    let Some(rec) = host_val.and_then(|h| h["units"].get(unit)) else {
        return false;
    };
    rec["installed"].as_str() == Some(ver)
        && build.is_some_and(|b| rec["build"].as_str() == Some(b))
}

/// Target build for a same-version rollout mismatch on `(host, platform, unit, version)`,
/// used only for display (`wanted build <id>` / `awaiting proof for <ver>`) since
/// `doc.deploy.unit.v1` carries the wanted commit hash rather than a build id.
fn same_version_build<'a>(
    set: &'a Value,
    host: &str,
    platform: &str,
    unit: &str,
    ver: &str,
) -> Option<&'a str> {
    if let Some(order) = set["flight"]["signed"]["order"].as_object()
        && order.get("host").and_then(Value::as_str) == Some(host)
        && order.get("unit").and_then(Value::as_str) == Some(unit)
        && order.get("version").and_then(Value::as_str) == Some(ver)
        && let Some(b) = order
            .get("build")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    {
        return Some(b);
    }
    if let Some(asks) = set["asks"].as_object() {
        for roll in asks.values() {
            if roll["unit"].as_str() != Some(unit) || roll["version"].as_str() != Some(ver) {
                continue;
            }
            let order = &roll["signed"]["order"];
            if order["host"].as_str() == Some(host)
                && let Some(b) = order["build"].as_str().filter(|s| !s.is_empty())
            {
                return Some(b);
            }
            if !roll["force"].is_null()
                && !platform.is_empty()
                && let Some(b) = roll["builds"][platform].as_str().filter(|s| !s.is_empty())
            {
                return Some(b);
            }
        }
    }
    if !platform.is_empty()
        && !is_other_host_signed_release(set, host, unit)
        && set["units"][unit]["version"].as_str() == Some(ver)
        && let Some(b) = set["units"][unit]["builds"][platform]
            .as_str()
            .filter(|s| !s.is_empty())
    {
        return Some(b);
    }
    None
}

fn has_unsigned_ask_for(set: &Value, unit: &str, ver: &str) -> bool {
    set["asks"].as_object().is_some_and(|asks| {
        asks.values().any(|roll| {
            roll["unit"].as_str() == Some(unit)
                && roll["version"].as_str() == Some(ver)
                && roll["signed"].is_null()
                && roll["force"].is_null()
        })
    })
}

fn restart_unfinished(v: &Value) -> bool {
    !matches!(v.as_str(), Some("Done" | "Refused"))
}

fn has_unfinished_host_restart(host: &Value) -> bool {
    host["restarts"]
        .as_object()
        .is_some_and(|m| m.values().any(restart_unfinished))
}

fn restart_state_label(v: &Value) -> &'static str {
    if let Some(s) = v.as_str() {
        return match s {
            "Done" => "done",
            "Refused" => "refused",
            _ => "pending",
        };
    }
    if let Some(map) = v.as_object() {
        if map.contains_key("Waiting") {
            return "waiting";
        }
        if map.contains_key("Rebooting") {
            return "rebooting";
        }
    }
    "pending"
}

fn object_keys(v: &Value) -> Set<String> {
    v.as_object()
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default()
}

fn host_schemas() -> Option<&'static Schemas> {
    static SCHEMAS: std::sync::OnceLock<Option<Schemas>> = std::sync::OnceLock::new();
    SCHEMAS.get_or_init(|| Schemas::built().ok()).as_ref()
}

fn set_doc_unreadable(set: &Value) -> bool {
    if set.is_null() {
        return false;
    }
    if !set.as_object().is_some_and(|m| m.contains_key("units")) {
        return true;
    }
    serde_json::from_value::<Plan>(set.clone()).is_err()
}

fn host_doc_unreadable(host_val: &Value) -> bool {
    if let Some(schemas) = host_schemas()
        && schemas.check("doc.deploy.host.v1", host_val).is_err()
    {
        return true;
    }
    serde_json::from_value::<Host>(host_val.clone()).is_err()
}

fn unit_rec_unreadable(rec: &Value) -> bool {
    if serde_json::from_value::<Record>(rec.clone()).is_err() {
        return true;
    }
    if let Some(schemas) = host_schemas() {
        let probe = json!({
            "running_version": "0.0.0",
            "updated_at": "20261225T000000Z",
            "units": {"u": rec},
        });
        if schemas.check("doc.deploy.host.v1", &probe).is_err() {
            return true;
        }
    }
    false
}

fn unit_rec_state_stalled(rec: &Value) -> bool {
    unit_rec_unreadable(rec)
        || !matches!(
            rec["state"].as_str(),
            Some("idle" | "building" | "checking" | "installing" | "verifying")
        )
}

fn restart_hold_id(cmd: &str) -> Option<&str> {
    cmd.strip_prefix("hgl-ai hold clear ")
        .and_then(|rest| rest.split_whitespace().next())
}

fn host_stalled_restart_ids(
    host: &str,
    host_val: &Value,
    raw_restarts: &Value,
    missing_hosts: &Set<String>,
) -> Set<String> {
    let mut active_holds = Set::new();
    if let Some(cmds) = raw_restarts[host].as_array() {
        for cmd in cmds.iter().filter_map(Value::as_str) {
            if let Some(id) = restart_hold_id(cmd) {
                active_holds.insert(id.to_owned());
            }
        }
    }
    let mut stalled = Set::new();
    if let Some(refused) = host_val["refused_clears"].as_object() {
        for (id, count) in refused {
            if count.as_u64().unwrap_or(0) > 0 && active_holds.contains(id) {
                stalled.insert(id.clone());
            }
        }
    }
    if missing_hosts.contains(host) {
        stalled.extend(active_holds.iter().cloned());
        if let Some(restarts) = host_val["restarts"].as_object() {
            for (id, state) in restarts {
                if restart_unfinished(state) {
                    stalled.insert(id.clone());
                }
            }
        }
    }
    if let Some(restarts) = host_val["restarts"].as_object() {
        for id in &active_holds {
            if restarts.get(id).and_then(Value::as_str) == Some("Refused") {
                stalled.insert(id.clone());
            }
        }
    }
    stalled
}

fn scope_unreadable_blocked(
    blocked: &str,
    want_host: Option<&str>,
    kept_hosts: Option<&Set<String>>,
) -> Option<String> {
    let list = blocked.strip_prefix("unreadable host reports for ")?;
    let mut matched = Vec::new();
    for host in list.split(", ").map(str::trim).filter(|h| !h.is_empty()) {
        if want_host.is_some_and(|w| w != host) {
            continue;
        }
        if kept_hosts.is_some_and(|kept| !kept.contains(host)) {
            continue;
        }
        matched.push(host);
    }
    (!matched.is_empty()).then(|| format!("unreadable host reports for {}", matched.join(", ")))
}

fn collect_unreadable_hosts(hosts_val: &Value) -> Set<String> {
    let mut out = Set::new();
    if let Some(hosts) = hosts_val.as_object() {
        for (doc_key, host_val) in hosts {
            if host_doc_unreadable(host_val) {
                out.insert(host_name(doc_key).to_owned());
            }
        }
    }
    out
}

fn row6(a: &str, b: &str, c: &str, d: &str, e: &str, f: &str) -> Vec<String> {
    [a, b, c, d, e, f].into_iter().map(str::to_owned).collect()
}

fn row4(a: &str, b: &str, c: &str, d: &str) -> Vec<String> {
    [a, b, c, d].into_iter().map(str::to_owned).collect()
}

pub fn is_status_args(args: &[String]) -> bool {
    matches!(args, [a, b, ..] if a == "deploy" && b == "status")
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct StatusFilter {
    pub host: Option<String>,
    pub unit: Option<String>,
    pub waiting: bool,
    pub stalled: bool,
}

impl StatusFilter {
    pub fn is_empty(&self) -> bool {
        self.host.is_none() && self.unit.is_none() && !self.waiting && !self.stalled
    }

    pub fn parse(args: &[&str]) -> Result<Self, Usage> {
        let mut filter = Self::default();
        let mut it = args.iter().copied();
        while let Some(arg) = it.next() {
            if arg == "--waiting" {
                if filter.waiting {
                    return Err(Usage(format!("duplicate option --waiting; {USAGE}")));
                }
                filter.waiting = true;
                continue;
            }
            if arg == "--stalled" {
                if filter.stalled {
                    return Err(Usage(format!("duplicate option --stalled; {USAGE}")));
                }
                filter.stalled = true;
                continue;
            }
            let (flag, value) = if let Some(value) = arg.strip_prefix("--host=") {
                if value.is_empty() {
                    return Err(Usage(format!("--host needs a value; {USAGE}")));
                }
                ("--host", value)
            } else if let Some(value) = arg.strip_prefix("--unit=") {
                if value.is_empty() {
                    return Err(Usage(format!("--unit needs a value; {USAGE}")));
                }
                ("--unit", value)
            } else if matches!(arg, "--host" | "--unit") {
                let Some(value) = it.next() else {
                    return Err(Usage(format!("{arg} needs a value; {USAGE}")));
                };
                if value.is_empty() || value.starts_with('-') {
                    return Err(Usage(format!("{arg} needs a value; {USAGE}")));
                }
                (arg, value)
            } else if arg.starts_with('-') {
                return Err(Usage(format!("unknown option {arg}; {USAGE}")));
            } else {
                return Err(Usage(format!("unexpected argument {arg}; {USAGE}")));
            };
            match flag {
                "--host" => {
                    if filter.host.is_some() {
                        return Err(Usage(format!("duplicate option --host; {USAGE}")));
                    }
                    if !is_host(value) {
                        return Err(Usage(format!("invalid host {value:?}; {USAGE}")));
                    }
                    filter.host = Some(value.to_owned());
                }
                "--unit" => {
                    if filter.unit.is_some() {
                        return Err(Usage(format!("duplicate option --unit; {USAGE}")));
                    }
                    if !is_unit(value) {
                        return Err(Usage(format!("invalid unit {value:?}; {USAGE}")));
                    }
                    filter.unit = Some(value.to_owned());
                }
                _ => unreachable!(),
            }
        }
        Ok(filter)
    }
}

pub fn parse_args(args: &[String]) -> Result<StatusFilter, Usage> {
    let flags: Vec<&str> = args.iter().map(String::as_str).collect();
    StatusFilter::parse(&flags)
}

async fn fetch_raw(h: &dyn Hub, filter: &StatusFilter) -> Result<Value> {
    let mut hosts = Map::new();
    if let Some(host) = &filter.host {
        let key = host_key(host);
        if let Some(doc) = h.doc_get(&key).await? {
            hosts.insert(key, doc.value);
        }
    } else {
        for name in h.doc_keys("doc.deploy.host.").await? {
            if let Some(doc) = h.doc_get(&name).await? {
                hosts.insert(name, doc.value);
            }
        }
    }
    let mut units = Map::new();
    if let Some(unit) = &filter.unit {
        let key = conclusion::doc_key(unit)?;
        if let Some(doc) = h.doc_get(&key).await? {
            units.insert(unit.clone(), doc.value);
        }
    } else {
        for key in h.doc_keys(conclusion::PREFIX).await? {
            if let Some(doc) = h.doc_get(&key).await? {
                units.insert(unit_doc_name(&key).to_owned(), doc.value);
            }
        }
    }
    // Not every reader of the status can read the rules.
    let rules = h.doc_get(RULES).await;
    let set = h.doc_get(SET).await?.map(|d| d.value);
    match rules {
        Ok(doc) => {
            let rules = doc.map(|d| d.value).unwrap_or_default();
            let restarts = ways::restarts(&rules, &hosts);
            Ok(json!({"set": set, "hosts": hosts, "units": units, "restarts": restarts}))
        }
        Err(error) => Ok(json!({
            "set": set,
            "hosts": hosts,
            "units": units,
            "restarts": null,
            "restarts_error": format!("cannot read {RULES}: {error}")
        })),
    }
}

pub async fn query(h: &dyn Hub, filter: &StatusFilter) -> Result<Value> {
    let mut value = fetch_raw(h, filter).await?;
    apply_filter(&mut value, filter);
    value["kits"] = kits::installed(h, &value["hosts"]).await;
    Ok(value)
}

struct RawContext {
    set_unreadable: bool,
    unreadable_hosts: Set<String>,
    unreadable_units: Set<String>,
    ambiguous_signed: Map<(String, String), Set<String>>,
    show_stalled_faults: bool,
}

pub async fn query_done(h: &dyn Hub, filter: &StatusFilter) -> Result<Done> {
    let mut value = fetch_raw(h, filter).await?;
    let (_, unreadable_units) = parse_unit_docs(&value["units"]);
    let raw = RawContext {
        set_unreadable: set_doc_unreadable(&value["set"]),
        unreadable_hosts: collect_unreadable_hosts(&value["hosts"]),
        unreadable_units,
        ambiguous_signed: collect_ambiguous_signed(&value["set"]),
        show_stalled_faults: filter.stalled,
    };
    apply_filter(&mut value, filter);
    value["kits"] = kits::installed(h, &value["hosts"]).await;
    let text = render_with_context(&value, Some(&raw));
    Ok(Done::new(value, text))
}

#[allow(clippy::too_many_arguments)]
fn is_flight_stalled(
    flight: Option<&FlightInfo>,
    set: &Value,
    unit_docs: &Map<String, UnitConclusion>,
    unreadable_units: &Set<String>,
    hosts_val: &Value,
    ended: &Map<String, FlightInfo>,
    missing_hosts: &Set<String>,
    filter_host: Option<&str>,
) -> bool {
    let Some(f) = flight else {
        return false;
    };
    // Only trust a published unit conclusion for this flight when it names the same order;
    // the set is saved before `conclusion::sync`, so an older conclusion must not mask a new flight.
    if let Some(hc) = unit_docs.get(&f.unit).and_then(|d| d.hosts.get(&f.host))
        && !f.id.is_empty()
        && hc.order.as_deref() == Some(f.id.as_str())
    {
        return is_stalled_state(hc.state);
    }
    if unreadable_units.contains(&f.unit) {
        return true;
    }
    if missing_hosts.contains(&f.host) || ended.contains_key(&f.host) {
        return true;
    }
    if let Some(why) = set["blocked"].as_str().filter(|s| !s.is_empty())
        && !why.starts_with("unreadable host reports for ")
        && (why.contains(&f.host) || (!f.id.is_empty() && why.contains(&f.id)))
    {
        return true;
    }
    let Some(host_val) = hosts_val.get(host_key(&f.host)) else {
        return filter_host.is_none_or(|w| w == f.host);
    };
    if host_doc_unreadable(host_val) {
        return true;
    }
    if host_val["blocked"].as_str().is_some_and(|s| !s.is_empty()) {
        return true;
    }
    let Some(rec) = host_val["units"].get(&f.unit) else {
        return true;
    };
    unit_rec_state_stalled(rec)
}

fn is_order_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 160
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn clean_one_line(s: &str, max: usize) -> Option<String> {
    let cleaned: String = s
        .chars()
        .map(|c| if c == '\r' || c == '\n' { ' ' } else { c })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.chars().take(max).collect())
}

fn stale_flight_conclusion(
    hc: &HostConclusion,
    f: &FlightInfo,
    flight_stalled: bool,
    set: &Value,
    hosts_val: &Value,
) -> HostConclusion {
    let host_val = hosts_val.get(host_key(&f.host));
    let rec = host_val.and_then(|h| h["units"].get(&f.unit));
    let installed = rec
        .and_then(|r| r["installed"].as_str())
        .filter(|s| is_head(s))
        .map(str::to_owned)
        .or_else(|| hc.installed.clone());
    let wanted = set["flight"]["signed"]["order"]["version"]
        .as_str()
        .filter(|s| is_head(s))
        .map(str::to_owned)
        .or_else(|| hc.wanted.clone());
    let order = is_order_id(&f.id).then(|| f.id.clone());
    if flight_stalled {
        let raw_reason = set["blocked"]
            .as_str()
            .filter(|s| {
                !s.is_empty()
                    && !s.starts_with("unreadable host reports for ")
                    && (s.contains(&f.host)
                        || s.contains(&f.unit)
                        || (!f.id.is_empty() && s.contains(&f.id)))
            })
            .or_else(|| {
                host_val
                    .and_then(|h| h["blocked"].as_str())
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| {
                rec.and_then(|r| r["reason"].as_str())
                    .filter(|s| !s.is_empty())
            })
            .and_then(|s| clean_one_line(s, 400))
            .or_else(|| {
                host_val
                    .is_some_and(host_doc_unreadable)
                    .then(|| format!("unreadable host report for {}", f.host))
            })
            .unwrap_or_else(|| "roll blocked".into());
        HostConclusion {
            installed,
            wanted,
            state: RollState::Blocked,
            reason: Some(raw_reason),
            way: None,
            order,
        }
    } else if order.is_some() {
        HostConclusion {
            installed,
            wanted,
            state: RollState::Rolling,
            reason: None,
            way: None,
            order,
        }
    } else {
        HostConclusion {
            installed,
            wanted,
            state: RollState::Waiting,
            reason: Some("order in flight".into()),
            way: None,
            order: None,
        }
    }
}

fn unit_waiting(
    host: &str,
    unit: &str,
    rec: &Value,
    unit_docs: &Map<String, UnitConclusion>,
    unreadable_units: &Set<String>,
) -> bool {
    let local_active = rec["state"].as_str() != Some("idle")
        || !rec["work"].is_null()
        || !rec["pending"].is_null();
    if local_active || unreadable_units.contains(unit) || unit_rec_unreadable(rec) {
        return true;
    }
    unit_docs
        .get(unit)
        .and_then(|d| d.hosts.get(host))
        .is_some_and(|hc| is_waiting_state(hc.state))
}

fn unit_stalled(
    host: &str,
    unit: &str,
    rec: &Value,
    unit_docs: &Map<String, UnitConclusion>,
    unreadable_units: &Set<String>,
    flight: Option<&FlightInfo>,
    flight_stalled: bool,
) -> bool {
    if unit_rec_state_stalled(rec) || unreadable_units.contains(unit) {
        return true;
    }
    if let Some(f) = flight
        && f.host == host
        && f.unit == unit
    {
        return flight_stalled;
    }
    unit_docs
        .get(unit)
        .and_then(|d| d.hosts.get(host))
        .is_some_and(|hc| is_stalled_state(hc.state))
}

fn collect_unit_orders(rec: &Value, out: &mut Set<String>) {
    if let Some(id) = rec["journal"]["change"]["id"].as_str() {
        out.insert(id.to_owned());
    }
    if let Some(id) = rec["order"]["signed"]["order"]["id"].as_str() {
        out.insert(id.to_owned());
    }
    if let Some(id) = rec["pending"].as_str() {
        out.insert(id.to_owned());
    }
    if let Some(id) = rec["cancelling"].as_str() {
        out.insert(id.to_owned());
    }
}

fn filter_host_fields(
    host: &str,
    host_val: &mut Value,
    flight: Option<&FlightInfo>,
    ended: &Map<String, FlightInfo>,
    filter: &StatusFilter,
    flight_stalled: bool,
) {
    if filter.unit.is_none() && !filter.waiting && !filter.stalled {
        return;
    }
    let kept_units = object_keys(&host_val["units"]);
    if let Some(services) = host_val.get_mut("services").and_then(Value::as_array_mut) {
        services.retain(|s| s.as_str().is_some_and(|u| kept_units.contains(u)));
    }
    let mut kept_orders = Set::new();
    if let Some(units) = host_val["units"].as_object() {
        for rec in units.values() {
            collect_unit_orders(rec, &mut kept_orders);
        }
    }
    let unit_ok = |u: &str| filter.unit.as_deref().is_none_or(|w| w == u);
    if (!filter.stalled || flight_stalled)
        && let Some(f) = flight
        && f.host == host
        && unit_ok(&f.unit)
    {
        kept_orders.insert(f.id.clone());
    }
    if let Some(f) = ended.get(host)
        && unit_ok(&f.unit)
    {
        kept_orders.insert(f.id.clone());
    }
    if let Some(active) = host_val.get_mut("active").and_then(Value::as_object_mut) {
        active.retain(|id, _| kept_orders.contains(id));
    }
}

struct HostInfo {
    platform: String,
    unreadable: bool,
    blocked: bool,
    stalled_restarts: Set<String>,
    units: Set<String>,
}

pub fn apply_filter(value: &mut Value, filter: &StatusFilter) {
    if filter.is_empty() {
        return;
    }
    let restart_hosts = object_keys(&value["restarts"]);
    let (unit_docs, unreadable_units) = parse_unit_docs(&value["units"]);
    let raw_set = value["set"].clone();
    let raw_hosts = value["hosts"].clone();
    let flight = flight_info(&raw_set["flight"]);
    let ended = collect_ended(&raw_set);
    let pending_ends = collect_pending_ends(&raw_set);
    let missing_hosts = collect_missing_hosts(&raw_set);
    let id_meta = collect_id_meta(&raw_set);
    let flight_stalled = is_flight_stalled(
        flight.as_ref(),
        &raw_set,
        &unit_docs,
        &unreadable_units,
        &raw_hosts,
        &ended,
        &missing_hosts,
        filter.host.as_deref(),
    );

    let mut known_hosts = Map::new();
    if let Some(hosts) = raw_hosts.as_object() {
        for (doc_key, host_val) in hosts {
            let name = host_name(doc_key).to_owned();
            known_hosts.insert(
                name.clone(),
                HostInfo {
                    platform: host_val["platform"].as_str().unwrap_or_default().to_owned(),
                    unreadable: host_doc_unreadable(host_val),
                    blocked: host_val["blocked"].as_str().is_some_and(|s| !s.is_empty()),
                    stalled_restarts: host_stalled_restart_ids(
                        &name,
                        host_val,
                        &value["restarts"],
                        &missing_hosts,
                    ),
                    units: object_keys(&host_val["units"]),
                },
            );
        }
    }

    let host_ok = |h: &str| filter.host.as_deref().is_none_or(|w| w == h);
    let unit_ok = |u: &str| filter.unit.as_deref().is_none_or(|w| w == u);
    let has_flight = |h: &str, u: &str| flight.as_ref().is_some_and(|f| f.host == h && f.unit == u);
    let has_ended = |h: &str, u: &str| ended.get(h).is_some_and(|f| f.unit == u);
    let has_pending_end = |h: &str, u: &str| pending_ends.iter().any(|(eh, eu)| eh == h && eu == u);
    let host_active = |h: &str| {
        flight.as_ref().is_some_and(|f| f.host == h)
            || ended.contains_key(h)
            || pending_ends.iter().any(|(eh, _)| eh == h)
            || missing_hosts.contains(h)
    };

    // Original host membership for `--unit`, before `--waiting`/`--stalled` drop settled units.
    let mut unit_member_hosts = Set::new();
    if let Some(want_unit) = filter.unit.as_deref() {
        for (host, info) in &known_hosts {
            let has_unit = info.units.contains(want_unit);
            let flight_member = (!filter.stalled || flight_stalled) && has_flight(host, want_unit);
            let end_member = !filter.stalled && has_pending_end(host, want_unit);
            if has_unit || flight_member || has_ended(host, want_unit) || end_member {
                unit_member_hosts.insert(host.clone());
            }
        }
        if let Some(doc) = unit_docs.get(want_unit) {
            unit_member_hosts.extend(doc.hosts.keys().cloned());
        }
    }

    let mut kept_hosts = Set::new();
    let mut matched_units = Set::new();
    if let Some(units_map) = value["units"].as_object_mut() {
        units_map.retain(|unit, val| {
            if !unit_ok(unit) {
                return false;
            }
            if unreadable_units.contains(unit) {
                let in_scope = filter.host.as_deref().is_none_or(|h| {
                    known_hosts.get(h).is_some_and(|m| m.units.contains(unit))
                        || filter.unit.as_deref() == Some(unit.as_str())
                });
                if in_scope {
                    matched_units.insert(unit.clone());
                }
                return in_scope;
            }
            let Some(doc) = unit_docs.get(unit) else {
                return false;
            };
            let mut filtered_hosts = Map::new();
            let mut stale_flight_replaced = false;
            for (h, hc) in &doc.hosts {
                let effective = match flight.as_ref().filter(|f| f.host == *h && f.unit == *unit) {
                    Some(f) if !f.id.is_empty() && hc.order.as_deref() != Some(f.id.as_str()) => {
                        stale_flight_replaced = true;
                        stale_flight_conclusion(hc, f, flight_stalled, &raw_set, &raw_hosts)
                    }
                    _ => hc.clone(),
                };
                if !host_ok(h) {
                    continue;
                }
                let keep_host = if filter.stalled {
                    is_stalled_state(effective.state)
                } else if filter.waiting {
                    is_waiting_state(effective.state)
                } else {
                    true
                };
                if keep_host {
                    filtered_hosts.insert(h.clone(), effective);
                }
            }
            // In fleet or `--unit` views, keep a unit aggregate independently of host
            // pruning when it was unhosted or blocked/stalled without a stalled host entry
            // (e.g. unreadable peer host while readable hosts rolled).
            let aggregate_only =
                doc.hosts.is_empty() || !doc.hosts.values().any(|hc| is_stalled_state(hc.state));
            let aggregate_keep = filter.host.is_none()
                && aggregate_only
                && if filter.stalled {
                    is_stalled_state(doc.state)
                } else if filter.waiting {
                    is_waiting_state(doc.state)
                } else {
                    true
                };
            let keep = !filtered_hosts.is_empty() || aggregate_keep;
            if keep {
                let summarized = summarize_unit_doc(
                    doc,
                    filtered_hosts,
                    filter.host.is_some(),
                    stale_flight_replaced,
                );
                if let Ok(v) = serde_json::to_value(&summarized) {
                    *val = v;
                }
                matched_units.insert(unit.clone());
            }
            keep
        });
    }
    let (kept_unit_docs, _) = parse_unit_docs(&value["units"]);

    if let Some(hosts) = value["hosts"].as_object_mut() {
        hosts.retain(|doc_key, host_val| {
            let host = host_name(doc_key);
            if !host_ok(host) {
                return false;
            }
            let Some(info) = known_hosts.get(host) else {
                return false;
            };
            if let Some(units) = host_val.get_mut("units").and_then(Value::as_object_mut) {
                units.retain(|unit, rec| {
                    if !unit_ok(unit) {
                        return false;
                    }
                    if filter.stalled {
                        unit_stalled(
                            host,
                            unit,
                            rec,
                            &unit_docs,
                            &unreadable_units,
                            flight.as_ref(),
                            flight_stalled,
                        )
                    } else if filter.waiting {
                        unit_waiting(host, unit, rec, &unit_docs, &unreadable_units)
                    } else {
                        true
                    }
                });
            }
            filter_host_fields(
                host,
                host_val,
                flight.as_ref(),
                &ended,
                filter,
                flight_stalled,
            );
            if filter.stalled
                && let Some(restarts) = host_val.get_mut("restarts").and_then(Value::as_object_mut)
            {
                restarts.retain(|id, _| info.stalled_restarts.contains(id));
            }
            let has_units = host_val["units"].as_object().is_some_and(|u| !u.is_empty());
            let has_restart = has_unfinished_host_restart(host_val) || restart_hosts.contains(host);
            let keep = if filter.stalled {
                let host_fault = info.unreadable
                    || info.blocked
                    || !info.stalled_restarts.is_empty()
                    || missing_hosts.contains(host);
                if let Some(want) = filter.unit.as_deref() {
                    let member = unit_member_hosts.contains(host);
                    let flight_keep = flight_stalled && has_flight(host, want);
                    has_units || (member && host_fault) || flight_keep || has_ended(host, want)
                } else {
                    has_units
                        || host_fault
                        || (flight_stalled && flight.as_ref().is_some_and(|f| f.host == host))
                        || ended.contains_key(host)
                }
            } else if let Some(want) = filter.unit.as_deref() {
                let member = unit_member_hosts.contains(host);
                let restart_keep = filter.waiting && member && has_restart;
                has_units
                    || restart_keep
                    || has_flight(host, want)
                    || has_ended(host, want)
                    || has_pending_end(host, want)
            } else if filter.waiting {
                has_units || !host_val["blocked"].is_null() || has_restart || host_active(host)
            } else {
                true
            };
            if keep {
                kept_hosts.insert(host.to_owned());
                if let Some(units) = host_val["units"].as_object() {
                    matched_units.extend(units.keys().cloned());
                }
            }
            keep
        });
    }

    if let Some(restarts) = value["restarts"].as_object_mut() {
        restarts.retain(|host, cmds| {
            let scope_ok = match (&filter.host, &filter.unit) {
                (Some(want_host), Some(_)) => host == want_host && unit_member_hosts.contains(host),
                (Some(want_host), None) => host == want_host,
                (None, Some(_)) => unit_member_hosts.contains(host),
                (None, None) => true,
            };
            if !scope_ok {
                return false;
            }
            if !filter.stalled {
                return true;
            }
            if let Some(info) = known_hosts.get(host) {
                if !kept_hosts.contains(host) || info.stalled_restarts.is_empty() {
                    return false;
                }
                if let Some(list) = cmds.as_array_mut() {
                    list.retain(|v| {
                        v.as_str()
                            .and_then(restart_hold_id)
                            .is_some_and(|id| info.stalled_restarts.contains(id))
                    });
                    return !list.is_empty();
                }
                return true;
            }
            missing_hosts.contains(host)
        });
    }
    let kept_restart_hosts = object_keys(&value["restarts"]);

    let Some(set) = value["set"].as_object_mut() else {
        return;
    };

    let mut flight_excluded = false;
    let mut kept_flight_id = None;
    if let Some(flight_val) = set.get_mut("flight")
        && let Some(info) = flight_info(flight_val)
    {
        let keep_flight =
            host_ok(&info.host) && unit_ok(&info.unit) && (!filter.stalled || flight_stalled);
        if keep_flight {
            kept_flight_id = Some((info.id, info.host, info.unit.clone()));
            matched_units.insert(info.unit);
        } else {
            *flight_val = Value::Null;
            flight_excluded = true;
        }
    }

    let mut kept_ended = Map::new();
    if let Some(ended_map) = set.get_mut("ended").and_then(Value::as_object_mut) {
        ended_map.retain(|host, flight_val| {
            let Some(info) = flight_info(flight_val) else {
                return false;
            };
            let keep = host_ok(host) && unit_ok(&info.unit);
            if keep {
                matched_units.insert(info.unit.clone());
                kept_ended.insert(host.clone(), info);
            }
            keep
        });
    }

    if let Some(blocked) = set.get_mut("blocked") {
        let why = blocked
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if filter.stalled
            && let Some(why) = why.as_deref()
            && why.starts_with("unreadable host reports for ")
        {
            let kept_scope = filter.unit.is_some().then_some(&kept_hosts);
            match scope_unreadable_blocked(why, filter.host.as_deref(), kept_scope) {
                Some(scoped) => *blocked = json!(scoped),
                None => *blocked = Value::Null,
            }
        } else if flight_excluded {
            let kept_blocked_ended = kept_ended.iter().any(|(h, f)| {
                unit_docs
                    .get(&f.unit)
                    .and_then(|d| d.hosts.get(h))
                    .is_some_and(|hc| hc.state == RollState::Blocked)
            });
            if !kept_blocked_ended {
                *blocked = Value::Null;
            }
        }
    }

    if let Some(ends) = set.get_mut("ends").and_then(Value::as_object_mut) {
        ends.retain(|_, end| {
            let Some(host) = end["host"].as_str() else {
                return false;
            };
            let Some(unit) = end["unit"].as_str() else {
                return false;
            };
            let pending = !(filter.waiting || filter.stalled) || end["state"] == "pending";
            let keep = if filter.stalled {
                let end_flight = end["flight"].as_str().unwrap_or_default();
                let matches_kept_flight = kept_flight_id.as_ref().is_some_and(|(fid, fh, fu)| {
                    !end_flight.is_empty() && fid == end_flight && fh == host && fu == unit
                });
                let matches_ended = kept_ended.get(host).is_some_and(|f| {
                    !end_flight.is_empty() && f.id == end_flight && f.unit == unit
                });
                host_ok(host) && unit_ok(unit) && pending && (matches_kept_flight || matches_ended)
            } else {
                host_ok(host) && unit_ok(unit) && pending
            };
            if keep {
                matched_units.insert(unit.to_owned());
            }
            keep
        });
    }

    if let Some(asks) = set.get_mut("asks").and_then(Value::as_object_mut) {
        asks.retain(|_, roll| {
            let Some(unit) = roll["unit"].as_str() else {
                return filter.stalled && filter.unit.is_none() && filter.host.is_none();
            };
            if !unit_ok(unit) {
                return false;
            }
            let ver = roll["version"].as_str().unwrap_or_default();
            let order = &roll["signed"]["order"];
            let signed_host = order["host"].as_str();
            let signed_build = order["build"].as_str();
            if signed_host.is_some_and(|h| !host_ok(h)) {
                return false;
            }
            if filter.stalled && serde_json::from_value::<proof::Roll>(roll.clone()).is_err() {
                let h_ok = match signed_host {
                    Some(h) => host_ok(h),
                    None => filter
                        .host
                        .as_deref()
                        .is_none_or(|h| known_hosts.get(h).is_some_and(|m| m.units.contains(unit))),
                };
                if h_ok {
                    matched_units.insert(unit.to_owned());
                }
                return h_ok;
            }
            let keep = if filter.stalled {
                match signed_host {
                    Some(h) => {
                        if signed_ask_settled(raw_hosts.get(host_key(h)), unit, ver, signed_build) {
                            false
                        } else {
                            unreadable_units.contains(unit)
                                || unit_docs
                                    .get(unit)
                                    .and_then(|d| d.hosts.get(h))
                                    .is_some_and(|hc| {
                                        is_stalled_state(hc.state)
                                            && hc.wanted.as_deref().is_none_or(|w| w == ver)
                                    })
                        }
                    }
                    None => {
                        if has_signed_stall_for(&raw_set, unit, ver) {
                            false
                        } else {
                            kept_unit_docs.get(unit).map_or_else(
                                || matched_units.contains(unit),
                                |doc| {
                                    let host_matches = doc.hosts.values().any(|hc| {
                                        is_stalled_state(hc.state)
                                            && hc.wanted.as_deref() == Some(ver)
                                    });
                                    let agg_matches = doc.hosts.is_empty()
                                        && is_stalled_state(doc.state)
                                        && doc.wanted.as_deref() == Some(ver);
                                    host_matches || agg_matches
                                },
                            )
                        }
                    }
                }
            } else if filter.waiting {
                match signed_host {
                    Some(h) => {
                        if signed_ask_settled(raw_hosts.get(host_key(h)), unit, ver, signed_build) {
                            false
                        } else {
                            unit_docs
                                .get(unit)
                                .and_then(|d| d.hosts.get(h))
                                .is_none_or(|hc| is_waiting_state(hc.state))
                        }
                    }
                    None => {
                        let newly_queued = filter.host.is_none()
                            && !unit_docs.contains_key(unit)
                            && known_hosts.values().all(|m| !m.units.contains(unit));
                        matched_units.contains(unit) || newly_queued
                    }
                }
            } else {
                match (signed_host, filter.host.as_deref()) {
                    (Some(_), _) => true,
                    (None, Some(h)) => {
                        known_hosts.get(h).is_some_and(|m| m.units.contains(unit))
                            || unit_docs.get(unit).is_some_and(|d| d.hosts.contains_key(h))
                    }
                    (None, None) => true,
                }
            };
            if keep {
                matched_units.insert(unit.to_owned());
            }
            keep
        });
    }

    if filter.host.is_none()
        && let Some(unit) = &filter.unit
        && !filter.waiting
        && !filter.stalled
    {
        matched_units.insert(unit.clone());
    }

    for key in [
        "units",
        "wanted",
        "main_versions",
        "landed",
        "heads",
        "stalled",
        "stalled_orders",
        "ways",
        "cancelled",
        "unprovided",
        "would",
    ] {
        if let Some(map) = set.get_mut(key).and_then(Value::as_object_mut) {
            map.retain(|unit, val| {
                if matched_units.contains(unit) {
                    return true;
                }
                if filter.stalled
                    && key == "units"
                    && unit_ok(unit)
                    && serde_json::from_value::<Entry>(val.clone()).is_err()
                {
                    return filter.host.as_deref().is_none_or(|h| {
                        known_hosts.get(h).is_some_and(|m| m.units.contains(unit))
                    });
                }
                false
            });
        }
    }

    if let Some(want_host) = filter.host.as_deref() {
        let host_plat = known_hosts
            .get(want_host)
            .map(|h| h.platform.as_str())
            .unwrap_or_default();
        if let Some(units) = set.get_mut("units").and_then(Value::as_object_mut) {
            units.retain(|unit, _| !is_other_host_signed_release(&raw_set, want_host, unit));
        }
        if let Some(would) = set.get_mut("would").and_then(Value::as_object_mut) {
            would.retain(|_, w| w["host"] == want_host);
        }
        if let Some(cancelled) = set.get_mut("cancelled").and_then(Value::as_object_mut) {
            cancelled.retain(|unit, entry| {
                if kept_unit_docs
                    .get(unit)
                    .and_then(|d| d.hosts.get(want_host))
                    .is_some_and(|hc| hc.state == RollState::Rolled)
                {
                    return false;
                }
                if let Some(build) = entry["build"].as_str().filter(|s| !s.is_empty()) {
                    if is_exclusively_other_host_signed_id(
                        &raw_set, &id_meta, want_host, host_plat, unit, build,
                    ) {
                        return false;
                    }
                    if !host_plat.is_empty()
                        && let Some(bp) = id_meta.platform.get(build)
                        && bp != host_plat
                    {
                        return false;
                    }
                }
                true
            });
        }
    }

    if let Some(ways) = set.get_mut("ways").and_then(Value::as_object_mut) {
        ways.retain(|unit, _| match kept_unit_docs.get(unit) {
            Some(doc) => doc.way.is_some() || doc.hosts.values().any(|hc| hc.way.is_some()),
            None => !unit_docs.contains_key(unit),
        });
    }
    if filter.host.is_some() || filter.stalled {
        let stall_kept = |unit: &str| {
            if let Some(want_host) = filter.host.as_deref()
                && let Some(signed_hosts) = signed_stall_hosts(&raw_set, unit)
                && !signed_hosts.contains(want_host)
            {
                return false;
            }
            let raw_why = raw_set["stalled"][unit].as_str().filter(|s| !s.is_empty());
            match kept_unit_docs.get(unit) {
                Some(doc) => {
                    let host_match = |hc: &HostConclusion| {
                        is_stalled_state(hc.state)
                            || (!filter.stalled
                                && hc.reason.is_some()
                                && (raw_why.is_none() || hc.reason.as_deref() == raw_why))
                    };
                    doc.hosts.values().any(host_match)
                        || (doc.hosts.is_empty()
                            && (is_stalled_state(doc.state)
                                || (!filter.stalled
                                    && doc.reason.is_some()
                                    && (raw_why.is_none() || doc.reason.as_deref() == raw_why))))
                }
                None => !unit_docs.contains_key(unit),
            }
        };
        if let Some(stalled) = set.get_mut("stalled").and_then(Value::as_object_mut) {
            stalled.retain(|unit, _| stall_kept(unit));
        }
        if let Some(orders) = set.get_mut("stalled_orders").and_then(Value::as_object_mut) {
            orders.retain(|unit, _| stall_kept(unit));
        }
    }

    if let Some(mut orders) = set.remove("pin_orders") {
        if let Some(map) = orders.as_object_mut() {
            map.retain(|unit, _| set.get("ways").and_then(|ways| ways.get(unit)).is_some());
        }
        set.insert("pin_orders".into(), orders);
    }

    if let Some(waiting) = set.get_mut("waiting").and_then(Value::as_object_mut) {
        let keep_unmapped = !filter.stalled && filter.host.is_none() && filter.unit.is_none();
        let host_plat = filter
            .host
            .as_deref()
            .and_then(|h| known_hosts.get(h))
            .map(|h| h.platform.as_str())
            .unwrap_or_default();
        waiting.retain(|id, _| {
            let Some(unit) = id_meta.unit.get(id) else {
                return keep_unmapped;
            };
            if !matched_units.contains(unit) {
                return false;
            }
            if let Some(want_host) = filter.host.as_deref() {
                if kept_unit_docs
                    .get(unit)
                    .and_then(|d| d.hosts.get(want_host))
                    .is_some_and(|hc| hc.state == RollState::Rolled)
                {
                    return false;
                }
                if is_exclusively_other_host_signed_id(
                    &raw_set, &id_meta, want_host, host_plat, unit, id,
                ) {
                    return false;
                }
                if !host_plat.is_empty()
                    && let Some(p) = id_meta.platform.get(id)
                    && p != host_plat
                {
                    return false;
                }
            }
            true
        });
    }

    for key in ["builds", "unbuilt"] {
        if let Some(map) = set.get_mut(key).and_then(Value::as_object_mut) {
            map.retain(|_, art| {
                art["unit"]
                    .as_str()
                    .is_some_and(|u| matched_units.contains(u))
            });
        }
    }
    for key in [
        "origins",
        "runs",
        "verdicts",
        "retries",
        "retried",
        "refused_retries",
        "build_dispatches",
        "side_attempts",
    ] {
        if let Some(map) = set.get_mut(key).and_then(Value::as_object_mut) {
            map.retain(|id, _| {
                id_meta
                    .unit
                    .get(id)
                    .is_some_and(|u| matched_units.contains(u))
            });
        }
    }
    if let Some(sup) = set.get_mut("superseded_runs").and_then(Value::as_array_mut) {
        sup.retain(|id| {
            id.as_str()
                .and_then(|s| id_meta.unit.get(s))
                .is_some_and(|u| matched_units.contains(u))
        });
    }
    if let Some(closed) = set.get_mut("closed").and_then(Value::as_array_mut) {
        if filter.waiting || filter.stalled {
            closed.clear();
        } else {
            closed.retain(|item| {
                item["unit"]
                    .as_str()
                    .is_some_and(|u| matched_units.contains(u))
            });
        }
    }

    let host_in_scope = |h: &str| {
        if filter.stalled {
            if !host_ok(h) {
                return false;
            }
            match filter.unit.as_deref() {
                Some(want) => {
                    kept_hosts.contains(h)
                        || kept_restart_hosts.contains(h)
                        || (flight_stalled && has_flight(h, want))
                        || has_ended(h, want)
                }
                None => {
                    kept_hosts.contains(h)
                        || kept_restart_hosts.contains(h)
                        || (!known_hosts.contains_key(h) && missing_hosts.contains(h))
                }
            }
        } else {
            match filter.host.as_deref() {
                Some(want) => h == want,
                None => kept_hosts.contains(h) || kept_restart_hosts.contains(h),
            }
        }
    };
    if let Some(up) = set.get_mut("up").and_then(Value::as_object_mut) {
        up.retain(|host, units| {
            if !host_in_scope(host) {
                return false;
            }
            if let Some(units) = units.as_object_mut() {
                units.retain(|unit, _| matched_units.contains(unit));
            }
            true
        });
    }
    if let Some(fences) = set.get_mut("fences") {
        for key in ["reported", "restarting"] {
            if let Some(names) = fences.get_mut(key).and_then(Value::as_array_mut) {
                names.retain(|host| host.as_str().is_some_and(host_in_scope));
            }
        }
        if let Some(retired) = fences.get_mut("retired_up").and_then(Value::as_object_mut) {
            retired.retain(|host, _| host_in_scope(host));
        }
    }
    if let Some(drains) = set.get_mut("drains").and_then(Value::as_object_mut) {
        drains.retain(|host, _| host_in_scope(host));
    }
    if let Some(health) = set.get_mut("health").and_then(Value::as_object_mut) {
        for key in ["active", "behind", "unanswered"] {
            if let Some(map) = health.get_mut(key).and_then(Value::as_object_mut) {
                map.retain(|host, _| host_in_scope(host));
            }
        }
        if let Some(missing) = health.get_mut("missing").and_then(Value::as_array_mut) {
            missing.retain(|h| h.as_str().is_some_and(host_in_scope));
        }
    }
}

fn format_table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let cols = headers.len();
    let escaped: Vec<Vec<String>> = rows
        .iter()
        .map(|row| row.iter().map(|cell| escape_cell(cell)).collect())
        .collect();
    let mut widths: Vec<usize> = headers.iter().map(|h| h.chars().count()).collect();
    for row in &escaped {
        for (i, cell) in row.iter().enumerate().take(cols) {
            widths[i] = widths[i].max(cell.chars().count());
        }
    }
    let mut out = String::new();
    let write_row = |out: &mut String, cells: &[&str]| {
        for (i, cell) in cells.iter().enumerate() {
            if i > 0 {
                out.push_str("  ");
            }
            out.push_str(cell);
            if i + 1 < cells.len() {
                let pad = widths[i].saturating_sub(cell.chars().count());
                for _ in 0..pad {
                    out.push(' ');
                }
            }
        }
        out.push('\n');
    };
    write_row(&mut out, headers);
    for row in &escaped {
        let cells: Vec<&str> = row.iter().map(String::as_str).collect();
        write_row(&mut out, &cells);
    }
    out
}

fn ask_detail(
    set: &Value,
    unit_docs: &Map<String, UnitConclusion>,
    ambiguous_signed: &Map<(String, String), Set<String>>,
    unit: &str,
    roll: &Value,
) -> String {
    let ver = roll["version"].as_str().unwrap_or_default();
    let signed_host = roll["signed"]["order"]["host"].as_str();
    let is_ambiguous =
        signed_host.is_some() && ambiguous_signed.contains_key(&(unit.to_owned(), ver.to_owned()));
    if !is_ambiguous {
        if let Some(doc) = unit_docs.get(unit) {
            let reason = match signed_host {
                Some(h) => doc
                    .hosts
                    .get(h)
                    .filter(|hc| is_stalled_state(hc.state) && hc.wanted.as_deref() == Some(ver))
                    .and_then(|hc| hc.reason.as_deref()),
                None => {
                    if has_signed_stall_for(set, unit, ver) {
                        None
                    } else if doc.hosts.is_empty() {
                        (is_stalled_state(doc.state) && doc.wanted.as_deref() == Some(ver))
                            .then_some(doc.reason.as_deref())
                            .flatten()
                    } else {
                        doc.hosts
                            .values()
                            .find(|hc| {
                                is_stalled_state(hc.state) && hc.wanted.as_deref() == Some(ver)
                            })
                            .and_then(|hc| hc.reason.as_deref())
                    }
                }
            };
            if let Some(why) = reason {
                return why.to_owned();
            }
        } else if signed_host.is_none()
            && !has_signed_stall_for(set, unit, ver)
            && let Some(why) = set["stalled"][unit].as_str().filter(|s| !s.is_empty())
        {
            return why.to_owned();
        }
    }
    if let Some(awaits) = roll["awaits"].as_str().filter(|s| !s.is_empty()) {
        return format!("awaiting {awaits}");
    }
    if let Some(since) = roll["since"].as_str().filter(|s| !s.is_empty()) {
        return format!("since {since}");
    }
    "-".into()
}

fn flight_rows(
    set: &Value,
    unit_docs: &Map<String, UnitConclusion>,
    id_meta: &IdMeta,
    ambiguous_signed: &Map<(String, String), Set<String>>,
) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    if let Some(info) = flight_info(&set["flight"]) {
        let flight = &set["flight"];
        let order = &flight["signed"]["order"];
        let id = order["id"].as_str().unwrap_or("-");
        let ver = short_ver(order["version"].as_str());
        let prior = short_ver(order["prior"].as_str());
        let build = order["build"].as_str().unwrap_or("-");
        let mut detail = format!("build {build} (prior {prior})");
        if !flight["force"].is_null() {
            detail.push_str("; override");
        }
        rows.push(row6("active", id, &info.host, &info.unit, &ver, &detail));
    }
    if let Some(ended) = set["ended"].as_object() {
        for (host, flight) in ended {
            let Some(info) = flight_info(flight) else {
                continue;
            };
            let order = &flight["signed"]["order"];
            let id = order["id"].as_str().unwrap_or("-");
            let ver = short_ver(order["version"].as_str());
            rows.push(row6("ended", id, host, &info.unit, &ver, "awaiting host"));
        }
    }
    if let Some(ends) = set["ends"].as_object() {
        for (id, end) in ends {
            if end["state"] != "pending" {
                continue;
            }
            let host = end["host"].as_str().unwrap_or("-");
            let unit = end["unit"].as_str().unwrap_or("-");
            let flight = end["flight"].as_str().unwrap_or("-");
            let note = format!("ending flight {flight}");
            rows.push(row6("end", id, host, unit, "-", &note));
        }
    }
    if let Some(asks) = set["asks"].as_object() {
        for (id, roll) in asks {
            let kind = if !roll["force"].is_null() {
                "override"
            } else if !roll["signed"].is_null() {
                "signed"
            } else {
                "waiting"
            };
            let host = roll["signed"]["order"]["host"].as_str().unwrap_or("*");
            let unit = roll["unit"].as_str().unwrap_or("-");
            let ver = short_ver(roll["version"].as_str());
            let detail = ask_detail(set, unit_docs, ambiguous_signed, unit, roll);
            rows.push(row6(kind, id, host, unit, &ver, &detail));
        }
    }
    if let Some(waiting) = set["waiting"].as_object() {
        for (id, cause) in waiting {
            let unit = id_meta.unit.get(id).map_or("-", String::as_str);
            let cause = cause.as_str().unwrap_or("-");
            let detail = if cause == id {
                "refused (still in force)".into()
            } else {
                format!("waiting on {cause}")
            };
            rows.push(row6("retry", id, "-", unit, "-", &detail));
        }
    }
    rows
}

fn push_unique(reasons: &mut Vec<String>, item: String) {
    if !reasons.contains(&item) {
        reasons.push(item);
    }
}

fn unit_rows(
    value: &Value,
    unit_docs: &Map<String, UnitConclusion>,
    ambiguous_signed: &Map<(String, String), Set<String>>,
) -> Vec<Vec<String>> {
    let set = &value["set"];
    // Multi-host ambiguous signed stalls: keep off individual host rows and print once as
    // `ambiguous (host-a, host-b): <reason>`.
    let mut ambiguous_multi: Map<String, (Vec<String>, String)> = Map::new();
    for ((unit, ver), hosts) in ambiguous_signed {
        if hosts.len() <= 1 || set["stalled_orders"][unit].as_str() != Some(ver.as_str()) {
            continue;
        }
        let why = set["stalled"][unit]
            .as_str()
            .filter(|s| !s.is_empty())
            .or_else(|| unit_docs.get(unit).and_then(|d| d.reason.as_deref()));
        if let Some(why) = why {
            ambiguous_multi.insert(
                unit.clone(),
                (hosts.iter().cloned().collect(), why.to_owned()),
            );
        }
    }

    let mut rows = Vec::new();
    let mut shown_pairs = Set::new();
    let mut shown_units = Set::new();
    let mut shown_stalled_units = Set::new();
    if let Some(hosts) = value["hosts"].as_object() {
        for (doc_key, host_val) in hosts {
            let host = host_name(doc_key);
            let platform = host_val["platform"].as_str().unwrap_or_default();
            let Some(units) = host_val["units"].as_object() else {
                continue;
            };
            for (unit, rec) in units {
                shown_pairs.insert((host.to_owned(), unit.clone()));
                shown_units.insert(unit.clone());
                let installed_raw = rec["installed"].as_str();
                let installed = short_ver(installed_raw);
                let prior = short_ver(rec["prior"].as_str());
                let state = rec["state"].as_str().unwrap_or("-");
                let mut reasons = Vec::new();
                if let Some(reason) = rec["reason"].as_str().filter(|s| !s.is_empty()) {
                    push_unique(&mut reasons, reason.to_owned());
                }
                if let Some(waits) = rec["takeover"]["shown"].as_str() {
                    push_unique(&mut reasons, waits.to_owned());
                }
                if let Some(pending) = rec["pending"].as_str().filter(|s| !s.is_empty()) {
                    push_unique(&mut reasons, format!("pending notify {pending}"));
                }
                if let Some(work) = rec["work"].as_str().filter(|s| !s.is_empty()) {
                    push_unique(&mut reasons, format!("work {}", short_ver(Some(work))));
                }
                if let Some(hc) = unit_docs.get(unit).and_then(|d| d.hosts.get(host))
                    && hc.state != RollState::Rolled
                {
                    if is_stalled_state(hc.state) {
                        shown_stalled_units.insert(unit.clone());
                    }
                    if let Some(want) = hc.wanted.as_deref() {
                        if installed_raw != Some(want) {
                            push_unique(&mut reasons, format!("wanted {}", short_ver(Some(want))));
                        } else if let Some(b) = same_version_build(set, host, platform, unit, want)
                        {
                            if rec["build"].as_str() != Some(b) {
                                push_unique(&mut reasons, format!("wanted build {b}"));
                            }
                        } else if has_unsigned_ask_for(set, unit, want) {
                            push_unique(
                                &mut reasons,
                                format!("awaiting proof for {}", short_ver(Some(want))),
                            );
                        }
                    }
                    // A same-version ordinary ask alongside a different fleet `wanted` version.
                    if let Some(inst) = installed_raw
                        && hc.wanted.as_deref() != Some(inst)
                        && has_unsigned_ask_for(set, unit, inst)
                        && let Some(b) = same_version_build(set, host, platform, unit, inst)
                        && rec["build"].as_str() != Some(b)
                    {
                        push_unique(&mut reasons, format!("wanted build {b}"));
                    }
                    if let Some(why) = hc.reason.as_deref() {
                        let hide_ambiguous = ambiguous_multi
                            .get(unit)
                            .is_some_and(|(_, amb_why)| amb_why == why);
                        if !hide_ambiguous {
                            push_unique(&mut reasons, why.to_owned());
                        }
                    }
                }
                let reason = if reasons.is_empty() {
                    "-".into()
                } else {
                    reasons.join("; ")
                };
                let [kit, age] = match rec["installed"].is_string() {
                    true => kits::cells(&value["kits"][host][unit]),
                    false => ["-".into(), "-".into()],
                };
                let row = [host, unit, &installed, &prior, &kit, &age, state, &reason];
                rows.push(row.map(str::to_owned).to_vec());
            }
        }
    }
    for (unit, doc) in unit_docs {
        for (host, hc) in &doc.hosts {
            if shown_pairs.contains(&(host.clone(), unit.clone())) {
                continue;
            }
            shown_units.insert(unit.clone());
            if is_stalled_state(hc.state) {
                shown_stalled_units.insert(unit.clone());
            }
            let installed = short_ver(hc.installed.as_deref());
            let mut reasons = Vec::new();
            if hc.state != RollState::Rolled {
                if let Some(want) = hc.wanted.as_deref()
                    && hc.installed.as_deref() != Some(want)
                {
                    push_unique(&mut reasons, format!("wanted {}", short_ver(Some(want))));
                }
                if let Some(why) = hc.reason.as_deref() {
                    let hide_ambiguous = ambiguous_multi
                        .get(unit)
                        .is_some_and(|(_, amb_why)| amb_why == why);
                    if !hide_ambiguous {
                        push_unique(&mut reasons, why.to_owned());
                    }
                }
            }
            let detail = if reasons.is_empty() {
                "-".into()
            } else {
                reasons.join("; ")
            };
            let row = [
                host.as_str(),
                unit.as_str(),
                &installed,
                "-",
                "-",
                "-",
                hc.state.as_str(),
                &detail,
            ];
            rows.push(row.map(str::to_owned).to_vec());
        }
        if let Some((amb_hosts, amb_why)) = ambiguous_multi.get(unit) {
            let detail = format!("ambiguous ({}): {amb_why}", amb_hosts.join(", "));
            let row = ["-", unit.as_str(), "-", "-", "-", "-", "stalled", &detail];
            rows.push(row.map(str::to_owned).to_vec());
            continue;
        }
        let show_aggregate = (!shown_units.contains(unit) && doc.state != RollState::Rolled)
            || (is_stalled_state(doc.state) && !shown_stalled_units.contains(unit));
        if show_aggregate {
            let mut reasons = Vec::new();
            if let Some(want) = doc.wanted.as_deref() {
                push_unique(&mut reasons, format!("wanted {}", short_ver(Some(want))));
            }
            if let Some(why) = doc.reason.as_deref() {
                push_unique(&mut reasons, why.to_owned());
            }
            let detail = if reasons.is_empty() {
                "-".into()
            } else {
                reasons.join("; ")
            };
            let row = [
                "-",
                unit.as_str(),
                "-",
                "-",
                "-",
                "-",
                doc.state.as_str(),
                &detail,
            ];
            rows.push(row.map(str::to_owned).to_vec());
        }
    }
    for (unit, (amb_hosts, amb_why)) in &ambiguous_multi {
        if !unit_docs.contains_key(unit) {
            let detail = format!("ambiguous ({}): {amb_why}", amb_hosts.join(", "));
            let row = ["-", unit.as_str(), "-", "-", "-", "-", "stalled", &detail];
            rows.push(row.map(str::to_owned).to_vec());
        }
    }
    rows
}

fn way_rows(set: &Value, unit_docs: &Map<String, UnitConclusion>) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut seen_units = Set::new();
    for (unit, doc) in unit_docs {
        let mut cmds = Vec::new();
        for hc in doc.hosts.values() {
            if let Some(w) = hc.way.as_deref().filter(|s| !s.is_empty()) {
                push_unique(&mut cmds, w.to_owned());
            }
        }
        if let Some(w) = doc.way.as_deref().filter(|s| !s.is_empty()) {
            push_unique(&mut cmds, w.to_owned());
        }
        for cmd in cmds {
            seen_units.insert(unit.clone());
            rows.push(vec![unit.clone(), cmd]);
        }
    }
    if let Some(ways) = set["ways"].as_object() {
        for (unit, cmd) in ways {
            if !seen_units.contains(unit)
                && !unit_docs.contains_key(unit)
                && let Some(cmd) = cmd.as_str().filter(|s| !s.is_empty())
            {
                rows.push(vec![unit.clone(), cmd.to_owned()]);
            }
        }
    }
    rows
}

/// What deploy would order if it was not held, the next order first.
fn would_rows(set: &Value) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    for (unit, w) in set["would"].as_object().into_iter().flatten() {
        let (at, order) = match w["next"] == true {
            true => (0, "next"),
            false => (rows.len(), "later"),
        };
        let cell = |key: &str| w[key].as_str().unwrap_or("-").to_owned();
        let version = short_ver(w["version"].as_str());
        let row = vec![
            unit.clone(),
            cell("host"),
            version,
            cell("build"),
            order.into(),
        ];
        rows.insert(at, row);
    }
    rows
}

fn restart_rows(value: &Value) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut seen = Set::new();
    if let Some(restarts) = value["restarts"].as_object() {
        for (host, cmds) in restarts {
            let host_restarts = value["hosts"][host_key(host)]["restarts"].as_object();
            let Some(list) = cmds.as_array() else {
                continue;
            };
            for cmd in list.iter().filter_map(Value::as_str) {
                let hold = restart_hold_id(cmd);
                let state = hold
                    .and_then(|id| host_restarts.and_then(|m| m.get(id)))
                    .map_or("pending", restart_state_label);
                if let Some(id) = hold {
                    seen.insert((host.clone(), id.to_owned()));
                }
                rows.push(row4(host, hold.unwrap_or("-"), state, cmd));
            }
        }
    }
    if let Some(hosts) = value["hosts"].as_object() {
        for (doc_key, host_val) in hosts {
            let host = host_name(doc_key);
            let Some(restarts) = host_val["restarts"].as_object() else {
                continue;
            };
            for (id, state) in restarts {
                if !restart_unfinished(state) || seen.contains(&(host.to_owned(), id.clone())) {
                    continue;
                }
                rows.push(row4(host, id, restart_state_label(state), "-"));
            }
        }
    }
    rows
}

fn render_with_context(value: &Value, raw: Option<&RawContext>) -> String {
    let set = &value["set"];
    let (unit_docs, unreadable_units) = parse_unit_docs(&value["units"]);
    let id_meta = collect_id_meta(set);
    let mut ambiguous_signed = collect_ambiguous_signed(set);
    if let Some(raw) = raw {
        for (k, hosts) in &raw.ambiguous_signed {
            let has_kept_ask = set["asks"].as_object().is_some_and(|asks| {
                asks.values().any(|roll| {
                    roll["unit"].as_str() == Some(k.0.as_str())
                        && roll["version"].as_str() == Some(k.1.as_str())
                        && roll["signed"]["order"]["host"].is_string()
                })
            });
            let has_kept_stall = set["stalled_orders"][&k.0].as_str() == Some(k.1.as_str())
                && set["stalled"][&k.0].as_str().is_some_and(|s| !s.is_empty());
            if has_kept_ask || has_kept_stall {
                ambiguous_signed
                    .entry(k.clone())
                    .or_default()
                    .extend(hosts.iter().cloned());
            }
        }
    }
    let show_stalled_faults = raw.is_some_and(|r| r.show_stalled_faults);
    let mut sections = Vec::new();

    let mut alerts = Vec::new();
    if show_stalled_faults && raw.is_some_and(|r| r.set_unreadable) {
        alerts.push("Set: unreadable".into());
    }
    let held = set["hold"]["held"] == true;
    if held {
        alerts.push(
            "Held: only an override rolls, until `held` in [deploy] of the service is false".into(),
        );
    }
    if let Some(why) = set["hold"]["refused"].as_str() {
        alerts.push(format!("Held: kept at {held}: {}", escape_cell(why)));
    }
    if let Some(newest) = set["unread"].as_u64() {
        alerts.push(format!(
            "Reading: no order before event {newest} is read, now at {}",
            set["seq"]
        ));
    }
    if let Some(why) = set["blocked"].as_str().filter(|s| !s.is_empty()) {
        alerts.push(format!("Blocked: {}", escape_cell(why)));
    }
    if let Some(hosts) = value["hosts"].as_object() {
        for (doc_key, host_val) in hosts {
            let host = host_name(doc_key);
            if show_stalled_faults && raw.is_some_and(|r| r.unreadable_hosts.contains(host)) {
                alerts.push(format!("Host {}: unreadable", escape_cell(host)));
            }
            if let Some(why) = host_val["blocked"].as_str().filter(|s| !s.is_empty()) {
                let clean = escape_cell(why);
                alerts.push(format!("Host {host} blocked: {clean}"));
            }
        }
    }
    if show_stalled_faults {
        for unit in &unreadable_units {
            if raw.is_none_or(|r| r.unreadable_units.contains(unit)) {
                alerts.push(format!("Unit {}: unreadable", escape_cell(unit)));
            }
        }
    }
    let mut missing_shown = Set::new();
    if let Some(arr) = set["health"]["missing"].as_array() {
        for host in arr.iter().filter_map(Value::as_str) {
            missing_shown.insert(host.to_owned());
            alerts.push(format!("Host {}: missing-round", escape_cell(host)));
        }
    }
    if show_stalled_faults && let Some(map) = set["health"]["active"].as_object() {
        for (host, conds) in map {
            if !missing_shown.contains(host)
                && conds.as_array().is_some_and(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .any(|c| c.starts_with("missing-round"))
                })
            {
                alerts.push(format!("Host {}: missing-round", escape_cell(host)));
            }
        }
    }
    if !alerts.is_empty() {
        sections.push(alerts.join("\n"));
    }

    let flights = flight_rows(set, &unit_docs, &id_meta, &ambiguous_signed);
    if flights.is_empty() {
        sections.push("Flights: none".into());
    } else {
        let table = format_table(FLIGHT_HEADERS, &flights);
        sections.push(format!("Flights:\n{}", table.trim_end()));
    }

    let would = would_rows(set);
    if held && set["would"].is_null() {
        let when = "not known yet, a tick looks once no order is under way";
        sections.push(format!("Without the hold: {when}"));
    } else if held && would.is_empty() {
        sections.push("Without the hold: no order".into());
    } else if held {
        let table = format_table(WOULD_HEADERS, &would);
        sections.push(format!("Without the hold:\n{}", table.trim_end()));
    }

    let units = unit_rows(value, &unit_docs, &ambiguous_signed);
    if units.is_empty() {
        sections.push("Units: none".into());
    } else {
        let table = format_table(UNIT_HEADERS, &units);
        sections.push(format!("Units:\n{}", table.trim_end()));
    }

    let ways = way_rows(set, &unit_docs);
    if !ways.is_empty() {
        let table = format_table(WAY_HEADERS, &ways);
        sections.push(format!("Ways:\n{}", table.trim_end()));
    }

    let restarts = restart_rows(value);
    if let Some(error) = value["restarts_error"].as_str() {
        sections.push(format!("Restarts: unknown ({})", escape_cell(error)));
    } else if restarts.is_empty() {
        sections.push("Restarts: none".into());
    }
    if !restarts.is_empty() {
        let table = format_table(RESTART_HEADERS, &restarts);
        sections.push(format!("Restarts:\n{}", table.trim_end()));
    }

    let sep = if sections.iter().any(|s| s.contains('\n')) {
        "\n\n"
    } else {
        "\n"
    };
    format!("{}\n", sections.join(sep))
}

pub fn render(value: &Value) -> String {
    render_with_context(value, None)
}

pub fn format_done(args: &[String], value: Value) -> Result<Done> {
    let text = if is_status_args(args) {
        render(&value)
    } else {
        serde_json::to_string_pretty(&value)?
    };
    Ok(Done::new(value, text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::command::{Command, Ctx, EXIT_OK, EXIT_USAGE, exit_code_for, run};
    use hgl_ai_kit::hub::memory::{MemoryClient, MemoryHub};

    const AT: &str = "20261225T000000Z";
    const V_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const V_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const V_0: &str = "0000000000000000000000000000000000000000";
    const V_1: &str = "1111111111111111111111111111111111111111";
    const V_2: &str = "2222222222222222222222222222222222222222";
    const V_3: &str = "3333333333333333333333333333333333333333";
    const V_4: &str = "4444444444444444444444444444444444444444";
    const B_DEPLOY: &str = "20261225-010000-abcdef";
    const B_OLD: &str = "20261225-000000-111111";
    const B_NEW: &str = "20261225-000100-222222";
    const B_RETRY: &str = "20261225-000200-333333";
    const B_BLD_1: &str = "20261225-000300-444444";
    const B_BLD_2: &str = "20261225-000400-555555";
    const B_MAC_1: &str = "20261225-000500-666666";
    const NONE_TEXT: &str = "Flights: none\nUnits: none\nRestarts: none\n";

    fn unit_rec(installed: &str, prior: &str, state: &str, work: Option<&str>) -> Value {
        json!({
            "installed": installed,
            "last_round": AT,
            "state": state,
            "work": work,
            "prior": prior,
            "failed": {},
            "seconds": {},
            "since_us": 0,
            "pending": null,
            "unconfirmed": [],
            "reason": null
        })
    }

    fn unit_rec_build(
        installed: &str,
        prior: &str,
        build: &str,
        state: &str,
        work: Option<&str>,
    ) -> Value {
        let mut rec = unit_rec(installed, prior, state, work);
        rec["build"] = json!(build);
        rec
    }

    fn host_doc_json(platform: &str, units: Value) -> Value {
        json!({"running_version": "0.1.0", "updated_at": AT, "active": {}, "blocked": null, "platform": platform, "units": units, "restarts": {}})
    }

    fn build_art_json(
        unit: &str,
        version: &str,
        platform: &str,
        evidence: &str,
        seq: u64,
    ) -> Value {
        json!({"unit": unit, "version": version, "platform": platform, "without": [], "passed": true, "evidence": evidence, "seq": seq})
    }

    async fn edit_doc(client: &MemoryClient, key: &str, f: impl FnOnce(&mut Value)) {
        let mut doc = get_doc(client, key).await;
        f(&mut doc.value);
        update_doc(client, key, doc.value, doc.revision).await;
    }

    fn signed_order_json(
        id: &str,
        host: &str,
        unit: &str,
        version: &str,
        prior: &str,
        build: &str,
    ) -> Value {
        json!({
            "order": {
                "id": id,
                "unit": unit,
                "host": host,
                "version": version,
                "prior": prior,
                "build": build
            },
            "signer": "U1",
            "signature": "00"
        })
    }

    fn flight_json(
        id: &str,
        host: &str,
        unit: &str,
        version: &str,
        prior: &str,
        build: &str,
    ) -> Value {
        json!({
            "signed": signed_order_json(id, host, unit, version, prior, build),
            "prior_build": B_OLD,
            "platform": "linux-x86_64",
            "without": [],
            "force": null,
            "request": null
        })
    }

    fn signed_ask_json(
        id: &str,
        host: &str,
        unit: &str,
        version: &str,
        prior: &str,
        build: &str,
        awaits: Option<&str>,
    ) -> Value {
        let mut ask = json!({
            "unit": unit,
            "version": version,
            "prior": prior,
            "signed": signed_order_json(id, host, unit, version, prior, build),
            "force": null,
            "builds": {},
            "since": AT
        });
        if let Some(a) = awaits {
            ask["awaits"] = json!(a);
        }
        ask
    }

    fn hc(
        installed: Option<&str>,
        wanted: Option<&str>,
        state: RollState,
        reason: Option<&str>,
        way: Option<&str>,
        order: Option<&str>,
    ) -> HostConclusion {
        HostConclusion {
            installed: installed.map(str::to_owned),
            wanted: wanted.map(str::to_owned),
            state,
            reason: reason.map(str::to_owned),
            way: way.map(str::to_owned),
            order: order.map(str::to_owned),
        }
    }

    fn uc(
        unit: &str,
        wanted: Option<&str>,
        state: RollState,
        reason: Option<&str>,
        way: Option<&str>,
        order: Option<&str>,
        hosts: impl IntoIterator<Item = (&'static str, HostConclusion)>,
    ) -> UnitConclusion {
        UnitConclusion {
            unit: unit.into(),
            at: AT.into(),
            wanted: wanted.map(str::to_owned),
            state,
            reason: reason.map(str::to_owned),
            way: way.map(str::to_owned),
            order: order.map(str::to_owned),
            hosts: hosts.into_iter().map(|(h, c)| (h.to_owned(), c)).collect(),
        }
    }

    fn hc_rolled(v: &str) -> HostConclusion {
        hc(Some(v), Some(v), RollState::Rolled, None, None, None)
    }

    fn hc_waiting(inst: &str, want: &str) -> HostConclusion {
        hc(Some(inst), Some(want), RollState::Waiting, None, None, None)
    }

    fn hc_stalled(inst: &str, want: &str, why: &str) -> HostConclusion {
        hc(
            Some(inst),
            Some(want),
            RollState::Stalled,
            Some(why),
            None,
            None,
        )
    }

    fn uc_stalled(
        unit: &str,
        want: &str,
        why: &str,
        hosts: impl IntoIterator<Item = (&'static str, HostConclusion)>,
    ) -> UnitConclusion {
        uc(
            unit,
            Some(want),
            RollState::Stalled,
            Some(why),
            None,
            None,
            hosts,
        )
    }

    fn hc_blocked(inst: &str, want: &str, why: &str, way: &str, order: &str) -> HostConclusion {
        hc(
            Some(inst),
            Some(want),
            RollState::Blocked,
            Some(why),
            Some(way),
            Some(order),
        )
    }

    fn words(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| (*s).to_owned()).collect()
    }

    fn keys(v: &Value) -> Vec<&str> {
        v.as_object().unwrap().keys().map(String::as_str).collect()
    }

    fn find_line<'a>(text: &'a str, prefix: &str) -> &'a str {
        text.lines().find(|l| l.starts_with(prefix)).unwrap()
    }

    async fn get_doc(client: &MemoryClient, key: &str) -> hgl_ai_kit::Doc {
        client.doc_get(key).await.unwrap().unwrap()
    }

    async fn put_doc(client: &MemoryClient, key: &str, val: Value) {
        client.doc_create(key, val).await.unwrap();
    }

    async fn update_doc(client: &MemoryClient, key: &str, val: Value, rev: Revision) {
        client.doc_update(key, val, rev).await.unwrap();
    }

    async fn status(client: &MemoryClient, flags: &[&str]) -> Value {
        let mut args = vec!["deploy", "status"];
        args.extend_from_slice(flags);
        command(client, &words(&args)).await.unwrap()
    }

    async fn put_unit_doc(client: &MemoryClient, doc: &UnitConclusion) {
        let key = conclusion::doc_key(&doc.unit).unwrap();
        let val = serde_json::to_value(doc).unwrap();
        hgl_ai_kit::contract::read::<UnitConclusion>(&val).unwrap();
        put_doc(client, &key, val).await;
    }

    async fn seed_sample(hub: &MemoryHub) {
        let deploy = hub.connect("deploy");
        let rules = hub.connect("rules");
        let recover_way = format!("hgl-ai deploy recover {B_OLD} --reason TEXT");
        let set = json!({
            "units": {
                "builder": {
                    "version": V_A,
                    "builds": {"linux-x86_64": B_BLD_1, "macos-arm64": B_MAC_1},
                    "runs": {}
                },
                "deploy": {
                    "version": V_2,
                    "builds": {"linux-x86_64": B_DEPLOY},
                    "runs": {}
                },
                "tester": {"version": V_3, "builds": {}, "runs": {}},
                "bridge": {"version": V_B, "builds": {}, "runs": {}}
            },
            "wanted": {
                "builder": V_A,
                "deploy": V_2,
                "tester": V_4,
                "bridge": V_B
            },
            "builds": {
                B_OLD: {
                    "unit": "tester",
                    "version": V_4,
                    "platform": "linux-x86_64",
                    "without": [],
                    "passed": true,
                    "evidence": "doc.builder.build.old",
                    "seq": 1
                },
                B_DEPLOY: {
                    "unit": "deploy",
                    "version": V_2,
                    "platform": "linux-x86_64",
                    "without": [],
                    "passed": true,
                    "evidence": "doc.builder.build.deploy",
                    "seq": 2
                }
            },
            "origins": {
                B_OLD: {"event": "evt-old"},
                B_DEPLOY: {"event": "evt-deploy"}
            },
            "runs": {},
            "verdicts": {},
            "retries": {B_OLD: "builder"},
            "retried": {B_OLD: B_RETRY},
            "refused_retries": {B_RETRY: 1},
            "build_dispatches": {B_RETRY: 3},
            "side_attempts": {},
            "superseded_runs": [],
            "waiting": {B_OLD: B_NEW, B_RETRY: B_RETRY},
            "flight": flight_json("f1", "host-a", "deploy", V_2, V_1, B_DEPLOY),
            "asks": {
                "ask-1": {
                    "unit": "tester",
                    "version": V_4,
                    "prior": null,
                    "signed": null,
                    "force": null,
                    "builds": {},
                    "since": AT
                }
            },
            "closed": [
                {
                    "id": "old-1",
                    "unit": "builder",
                    "version": V_0,
                    "reason": "superseded",
                    "at": "20261224T000000Z"
                }
            ],
            "stalled": {"tester": "waiting for artifact"},
            "ways": {"tester": recover_way},
            "ended": {},
            "ends": {},
            "up": {
                "host-a": {"builder": {}, "deploy": {}, "tester": {}},
                "host-b": {"bridge": {}, "builder": {}}
            },
            "drains": {"host-b": {}},
            "health": {"behind": {}, "active": {"host-a": [], "host-b": []}, "missing": []}
        });
        put_doc(&deploy, SET, set).await;

        let mut dep_rec = unit_rec_build(V_1, V_0, B_BLD_1, "installing", Some(V_2));
        dep_rec["journal"] = json!({
            "change": {
                "id": "f1",
                "prior": V_1,
                "target": V_2,
                "reverting": false,
                "unready": null
            },
            "results": {},
            "dirty": []
        });
        let host_a = json!({
            "running_version": "0.1.0",
            "updated_at": AT,
            "active": {"f1": "installing"},
            "blocked": null,
            "platform": "linux-x86_64",
            "services": ["builder", "deploy", "tester"],
            "units": {
                "builder": unit_rec_build(V_A, V_0, B_BLD_1, "idle", None),
                "deploy": dep_rec,
                "tester": unit_rec(V_3, V_2, "idle", None)
            },
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-a", host_a).await;

        let host_b = json!({
            "running_version": "0.1.0",
            "updated_at": AT,
            "active": {},
            "blocked": null,
            "platform": "macos-arm64",
            "services": ["bridge", "builder"],
            "units": {
                "bridge": unit_rec(V_B, V_A, "idle", None),
                "builder": unit_rec_build(V_A, V_0, B_MAC_1, "idle", None)
            },
            "restarts": {"7": {"Waiting": AT}}
        });
        put_doc(&deploy, "doc.deploy.host.host-b", host_b).await;

        for doc in [
            uc(
                "builder",
                Some(V_A),
                RollState::Rolled,
                None,
                None,
                None,
                [("host-a", hc_rolled(V_A)), ("host-b", hc_rolled(V_A))],
            ),
            uc(
                "deploy",
                Some(V_2),
                RollState::Rolling,
                None,
                None,
                Some("f1"),
                [(
                    "host-a",
                    hc(
                        Some(V_1),
                        Some(V_2),
                        RollState::Rolling,
                        None,
                        None,
                        Some("f1"),
                    ),
                )],
            ),
            uc(
                "tester",
                Some(V_4),
                RollState::Stalled,
                Some("waiting for artifact"),
                Some(&recover_way),
                None,
                [(
                    "host-a",
                    hc(
                        Some(V_3),
                        Some(V_4),
                        RollState::Stalled,
                        Some("waiting for artifact"),
                        Some(&recover_way),
                        None,
                    ),
                )],
            ),
            uc(
                "bridge",
                Some(V_B),
                RollState::Rolled,
                None,
                None,
                None,
                [("host-b", hc_rolled(V_B))],
            ),
        ] {
            put_unit_doc(&deploy, &doc).await;
        }

        let hold_b = json!({
            "id": 7,
            "host": "host-b",
            "restart": true,
            "reason": "kernel",
            "by": "deploy",
            "at": AT
        });
        let hold_c = json!({
            "id": 8,
            "host": "host-c",
            "restart": true,
            "reason": "offline",
            "by": "deploy",
            "at": AT
        });
        let doc = json!({"dispatch_hold": {"next": 9, "holds": [hold_b, hold_c]}});
        put_doc(&rules, RULES, doc).await;
    }

    #[test]
    fn unit_conclusion_contract_reads_all_ok_and_refuses_all_bad_examples() {
        let contracts = Contracts::open(&[PathBuf::from("../../contracts")]).unwrap();
        let (ok, bad) = contracts.examples("doc.deploy.unit.v1").unwrap();
        assert!(!ok.is_empty() && !bad.is_empty());
        for example in ok {
            let parsed: UnitConclusion = hgl_ai_kit::contract::read(&example.value)
                .unwrap_or_else(|e| panic!("ok example refused ({}): {e}", example.file.display()));
            assert_eq!(parsed.unit, example.value["unit"]);
        }
        for example in bad {
            assert!(
                hgl_ai_kit::contract::read::<UnitConclusion>(&example.value).is_err(),
                "bad example accepted: {}",
                example.file.display()
            );
        }
    }

    #[test]
    fn parse_accepts_valid_flags_and_orders() {
        assert_eq!(StatusFilter::parse(&[]).unwrap(), StatusFilter::default());
        let a = StatusFilter::parse(&["--host", "host-a"]).unwrap();
        assert_eq!(
            a,
            StatusFilter {
                host: Some("host-a".into()),
                unit: None,
                waiting: false,
                stalled: false,
            }
        );
        let b = StatusFilter::parse(&["--host=host-a", "--unit=seat-claude", "--waiting"]);
        assert_eq!(
            b.unwrap(),
            StatusFilter {
                host: Some("host-a".into()),
                unit: Some("seat-claude".into()),
                waiting: true,
                stalled: false,
            }
        );
        let c = StatusFilter::parse(&["--waiting", "--unit", "deploy", "--host", "host-1"]);
        assert_eq!(
            c.unwrap(),
            StatusFilter {
                host: Some("host-1".into()),
                unit: Some("deploy".into()),
                waiting: true,
                stalled: false,
            }
        );
        let d = StatusFilter::parse(&["--stalled"]).unwrap();
        assert_eq!(
            d,
            StatusFilter {
                host: None,
                unit: None,
                waiting: false,
                stalled: true,
            }
        );
        let e = StatusFilter::parse(&[
            "--stalled",
            "--host=host-a",
            "--unit",
            "tester",
            "--waiting",
        ]);
        assert_eq!(
            e.unwrap(),
            StatusFilter {
                host: Some("host-a".into()),
                unit: Some("tester".into()),
                waiting: true,
                stalled: true,
            }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn parse_rejects_invalid_duplicate_and_unknown_flags() {
        let (hub, _) = MemoryHub::scripted();
        let client = hub.connect("operator");
        let long_name = "a".repeat(33);
        let cases: Vec<Vec<&str>> = vec![
            vec!["--host", "host-a", "--host", "host-b"],
            vec!["--host=host-a", "--host", "host-b"],
            vec!["--unit", "deploy", "--unit", "tester"],
            vec!["--unit=deploy", "--unit=tester"],
            vec!["--waiting", "--waiting"],
            vec!["--waiting=true"],
            vec!["--stalled", "--stalled"],
            vec!["--stalled=true"],
            vec!["--stalled="],
            vec!["--unknown"],
            vec!["-h"],
            vec!["extra"],
            vec!["--host"],
            vec!["--unit"],
            vec!["--host", "--waiting"],
            vec!["--host", "--stalled"],
            vec!["--unit", "--stalled"],
            vec!["--host="],
            vec!["--unit="],
            vec!["--host", "BadHost"],
            vec!["--host", "host_under"],
            vec!["--host", "host.dot"],
            vec!["--host", "host/slash"],
            vec!["--host", "-lead"],
            vec!["--host", &long_name],
            vec!["--unit", "1bad"],
            vec!["--unit", "BadUnit"],
            vec!["--unit", "bad_unit"],
            vec!["--unit", "bad.unit"],
            vec!["--unit", &long_name],
        ];
        for flags in cases {
            assert!(StatusFilter::parse(&flags).is_err(), "{flags:?}");
            let mut full = vec!["deploy", "status"];
            full.extend(flags.iter().copied());
            let err = command(&client, &words(&full)).await.unwrap_err();
            assert_eq!(exit_code_for(&err), EXIT_USAGE, "{flags:?}: {err:#}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn unreadable_rules_leave_restart_holds_unknown_even_without_a_report() {
        let (hub, _) = MemoryHub::scripted();
        seed_sample(&hub).await;
        let client = hub.connect("deploy");
        let flags = ["--host", "host-c"];
        let known = status(&client, &flags).await;
        assert!(
            known["restarts"]["host-c"][0]
                .as_str()
                .unwrap()
                .contains("clear 8")
        );
        hub.reads("deploy", &[]);
        let partial = status(&client, &flags).await;
        assert_eq!(partial["set"], known["set"]);
        assert_eq!(partial["restarts"], Value::Null);
        let error = partial["restarts_error"].as_str().unwrap();
        assert!(error.contains(RULES), "{error}");
        let text = render(&partial);
        assert!(
            text.contains("Restarts: unknown") && text.contains(error),
            "{text}"
        );
        assert!(!text.contains("Restarts: none"));
    }

    #[tokio::test(start_paused = true)]
    async fn unfiltered_status_preserves_json_and_renders_concise_table() {
        let (hub, _) = MemoryHub::scripted();
        seed_sample(&hub).await;
        let client = hub.connect("operator");

        let value = status(&client, &[]).await;
        assert!(value["set"].is_object());
        assert_eq!(keys(&value["hosts"]).len(), 2);
        assert_eq!(keys(&value["units"]).len(), 4);
        assert_eq!(keys(&value["restarts"]).len(), 2);
        assert_eq!(value["set"]["flight"]["signed"]["order"]["id"], "f1");
        assert_eq!(value["set"]["waiting"][B_OLD], B_NEW);
        assert_eq!(value["set"]["waiting"][B_RETRY], B_RETRY);

        let text = render(&value);
        assert!(text.contains("Flights:\n"), "{text}");
        assert!(text.contains("active"), "{text}");
        assert!(text.contains("f1"), "{text}");
        assert!(text.contains("ask-1"), "{text}");
        assert!(text.contains(B_OLD), "{text}");
        // Refused retry ID linked only via `retried` resolves to unit `tester`.
        let retry_line = text.lines().find(|l| l.contains(B_RETRY)).unwrap();
        assert!(retry_line.contains("tester"), "{retry_line}");
        assert!(
            retry_line.contains("refused (still in force)"),
            "{retry_line}"
        );
        assert!(text.contains("Units:\n"), "{text}");
        assert!(text.contains(&V_A[..12]), "{text}");
        assert!(text.contains(&V_0[..12]), "{text}");
        assert!(text.contains("installing"), "{text}");
        assert!(text.contains("waiting for artifact"), "{text}");
        assert!(text.contains("Ways:\n"), "{text}");
        assert!(text.contains("Restarts:\n"), "{text}");
        assert!(text.contains("hgl-ai hold clear 7 --reason TEXT"), "{text}");
        assert!(text.contains("hgl-ai hold clear 8 --reason TEXT"), "{text}");
        for line in text.lines() {
            assert_eq!(line, line.trim_end(), "trailing whitespace: {line:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn filter_by_host_narrows_hosts_set_and_restarts() {
        let (hub, _) = MemoryHub::scripted();
        seed_sample(&hub).await;
        let client = hub.connect("operator");

        let a = status(&client, &["--host", "host-a"]).await;
        assert_eq!(keys(&a["hosts"]), vec!["doc.deploy.host.host-a"]);
        assert!(keys(&a["restarts"]).is_empty());
        assert_eq!(a["set"]["flight"]["signed"]["order"]["id"], "f1");
        assert_eq!(keys(&a["set"]["asks"]), vec!["ask-1"]);
        assert_eq!(keys(&a["set"]["stalled"]), vec!["tester"]);
        assert!(!keys(&a["set"]["wanted"]).contains(&"bridge"));
        assert_eq!(keys(&a["set"]["waiting"]), vec![B_OLD, B_RETRY]);

        let b = status(&client, &["--host", "host-b"]).await;
        assert_eq!(keys(&b["hosts"]), vec!["doc.deploy.host.host-b"]);
        assert_eq!(keys(&b["restarts"]), vec!["host-b"]);
        assert!(b["set"]["flight"].is_null());
        assert!(keys(&b["set"]["asks"]).is_empty());
        assert!(keys(&b["set"]["stalled"]).is_empty());
        assert!(keys(&b["set"]["waiting"]).is_empty());

        // Host without a report still keeps its pending restart hold.
        let c = status(&client, &["--host", "host-c"]).await;
        assert!(keys(&c["hosts"]).is_empty());
        assert_eq!(keys(&c["restarts"]), vec!["host-c"]);

        let missing = status(&client, &["--host", "host-z"]).await;
        assert!(keys(&missing["hosts"]).is_empty());
        assert!(keys(&missing["restarts"]).is_empty());
        assert_eq!(render(&missing), NONE_TEXT);
    }

    #[tokio::test(start_paused = true)]
    async fn filter_by_unit_narrows_hosts_units_and_work_indexes() {
        let (hub, _) = MemoryHub::scripted();
        seed_sample(&hub).await;
        let client = hub.connect("operator");

        let tester = status(&client, &["--unit", "tester"]).await;
        assert_eq!(keys(&tester["hosts"]), vec!["doc.deploy.host.host-a"]);
        let host_a = &tester["hosts"]["doc.deploy.host.host-a"];
        assert_eq!(keys(&host_a["units"]), vec!["tester"]);
        assert_eq!(host_a["services"], json!(["tester"]));
        assert!(keys(&host_a["active"]).is_empty());
        assert!(tester["set"]["flight"].is_null());
        assert_eq!(keys(&tester["set"]["asks"]), vec!["ask-1"]);
        assert_eq!(keys(&tester["set"]["stalled"]), vec!["tester"]);
        assert_eq!(keys(&tester["set"]["waiting"]), vec![B_OLD, B_RETRY]);
        assert_eq!(keys(&tester["set"]["origins"]), vec![B_OLD]);
        assert_eq!(keys(&tester["set"]["retries"]), vec![B_OLD]);
        assert_eq!(keys(&tester["set"]["retried"]), vec![B_OLD]);
        assert_eq!(keys(&tester["set"]["refused_retries"]), vec![B_RETRY]);
        assert_eq!(keys(&tester["set"]["build_dispatches"]), vec![B_RETRY]);
        assert!(keys(&tester["restarts"]).is_empty());

        let dep = status(&client, &["--unit", "deploy"]).await;
        let dep_host = &dep["hosts"]["doc.deploy.host.host-a"];
        assert_eq!(dep_host["services"], json!(["deploy"]));
        assert_eq!(keys(&dep_host["active"]), vec!["f1"]);
        assert_eq!(dep["set"]["flight"]["signed"]["order"]["id"], "f1");
        assert_eq!(keys(&dep["set"]["origins"]), vec![B_DEPLOY]);
        assert!(keys(&dep["set"]["asks"]).is_empty());
        assert!(keys(&dep["set"]["waiting"]).is_empty());
        assert!(keys(&dep["set"]["retries"]).is_empty());
        assert!(keys(&dep["set"]["retried"]).is_empty());
        assert!(keys(&dep["set"]["refused_retries"]).is_empty());
        assert!(keys(&dep["set"]["build_dispatches"]).is_empty());

        let bridge = status(&client, &["--unit", "bridge"]).await;
        assert_eq!(keys(&bridge["hosts"]), vec!["doc.deploy.host.host-b"]);
        assert_eq!(keys(&bridge["restarts"]), vec!["host-b"]);
    }

    #[tokio::test(start_paused = true)]
    async fn filter_by_waiting_keeps_active_stalled_behind_and_restarts() {
        let (hub, _) = MemoryHub::scripted();
        seed_sample(&hub).await;
        let client = hub.connect("operator");

        let waiting = status(&client, &["--waiting"]).await;
        let host_a = &waiting["hosts"]["doc.deploy.host.host-a"];
        assert_eq!(keys(&host_a["units"]), vec!["deploy", "tester"]);
        assert_eq!(host_a["services"], json!(["deploy", "tester"]));
        assert_eq!(keys(&host_a["active"]), vec!["f1"]);
        // host-b has only settled units, kept in hosts because it has a pending restart.
        let b_units = keys(&waiting["hosts"]["doc.deploy.host.host-b"]["units"]);
        assert!(b_units.is_empty());
        assert_eq!(keys(&waiting["restarts"]), vec!["host-b", "host-c"]);
        assert_eq!(waiting["set"]["flight"]["signed"]["order"]["id"], "f1");
        assert!(waiting["set"]["closed"].as_array().unwrap().is_empty());
        assert!(!keys(&waiting["set"]["wanted"]).contains(&"builder"));

        let text = render(&waiting);
        assert!(!text.contains("builder"), "{text}");
        assert!(!text.contains("bridge"), "{text}");
        assert!(text.contains("deploy"), "{text}");
        assert!(text.contains("tester"), "{text}");
        assert!(text.contains("host-b"), "{text}");
    }

    #[tokio::test(start_paused = true)]
    async fn combined_filters_and_settled_unit_pending_restart() {
        let (hub, _) = MemoryHub::scripted();
        seed_sample(&hub).await;
        let client = hub.connect("operator");

        let flags = ["--host", "host-a", "--unit", "tester", "--waiting"];
        let hit = status(&client, &flags).await;
        assert_eq!(keys(&hit["hosts"]), vec!["doc.deploy.host.host-a"]);
        let a_units = keys(&hit["hosts"]["doc.deploy.host.host-a"]["units"]);
        assert_eq!(a_units, vec!["tester"]);
        assert!(hit["set"]["flight"].is_null());
        assert_eq!(keys(&hit["set"]["asks"]), vec!["ask-1"]);
        assert_eq!(keys(&hit["set"]["waiting"]), vec![B_OLD, B_RETRY]);
        assert!(keys(&hit["restarts"]).is_empty());

        let flags = ["--host", "host-a", "--unit", "builder", "--waiting"];
        let settled = status(&client, &flags).await;
        assert!(keys(&settled["hosts"]).is_empty());
        assert!(keys(&settled["restarts"]).is_empty());
        assert!(settled["set"]["flight"].is_null());
        assert!(keys(&settled["set"]["asks"]).is_empty());
        assert!(keys(&settled["set"]["stalled"]).is_empty());
        assert!(keys(&settled["set"]["waiting"]).is_empty());
        assert!(keys(&settled["set"]["wanted"]).is_empty());
        assert_eq!(render(&settled), NONE_TEXT);

        // Settled unit on a host with a pending restart retains its restart hold.
        let bridge_w = status(&client, &["--unit", "bridge", "--waiting"]).await;
        assert_eq!(keys(&bridge_w["restarts"]), vec!["host-b"]);
        assert_eq!(keys(&bridge_w["hosts"]), vec!["doc.deploy.host.host-b"]);
        let text = render(&bridge_w);
        assert!(text.contains("Units: none"), "{text}");
        assert!(text.contains("hgl-ai hold clear 7 --reason TEXT"), "{text}");
        assert!(text.contains("waiting"), "{text}");
    }

    #[tokio::test(start_paused = true)]
    async fn pending_notify_and_control_chars_render_cleanly() {
        let (hub, _) = MemoryHub::scripted();
        let deploy = hub.connect("deploy");
        let set = json!({
            "units": {"builder": {"version": V_A, "builds": {}, "runs": {}}},
            "wanted": {"builder": V_A},
            "blocked": "line1\nline2\tbad\x1b[31m",
            "flight": null,
            "ended": {},
            "ends": {}
        });
        put_doc(&deploy, SET, set).await;

        let mut rec = unit_rec(V_A, V_0, "idle", None);
        rec["pending"] = json!("ord-99");
        let host_a = json!({
            "running_version": "0.1.0",
            "updated_at": AT,
            "active": {},
            "blocked": null,
            "platform": "linux-x86_64",
            "units": {"builder": rec},
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-a", host_a).await;

        let client = hub.connect("operator");
        let val = status(&client, &["--waiting"]).await;
        assert_eq!(keys(&val["hosts"]), vec!["doc.deploy.host.host-a"]);
        let text = render(&val);
        assert!(
            text.contains("Blocked: line1\\nline2\\tbad\\u{1b}[31m"),
            "{text}"
        );
        assert!(text.contains("pending notify ord-99"), "{text}");
        assert!(!text.contains('\t'), "{text}");
        assert!(!text.contains('\x1b'), "{text}");
    }

    #[tokio::test(start_paused = true)]
    async fn targeted_host_and_unit_queries_do_not_list_unrelated_docs() {
        let (hub, _) = MemoryHub::scripted();
        seed_sample(&hub).await;
        let allow = words(&[
            "doc.deploy.set",
            "doc.deploy.host.host-a",
            "doc.deploy.unit.>",
        ]);
        hub.reads("reader", &allow);
        let reader = hub.connect("reader");

        let a = status(&reader, &["--host", "host-a"]).await;
        assert_eq!(keys(&a["hosts"]), vec!["doc.deploy.host.host-a"]);
        assert_eq!(a["set"]["flight"]["signed"]["order"]["host"], "host-a");
        let refused = hub.refused_reads();
        assert!(
            !refused
                .iter()
                .any(|(_, k)| k.starts_with("doc.deploy.host")),
            "targeted --host should not enumerate or read other hosts: {refused:?}"
        );

        let allow_u = words(&[
            "doc.deploy.set",
            "doc.deploy.host.host-a",
            "doc.deploy.unit.tester",
        ]);
        hub.reads("unit-reader", &allow_u);
        let unit_reader = hub.connect("unit-reader");
        let t = status(&unit_reader, &["--host", "host-a", "--unit", "tester"]).await;
        assert_eq!(keys(&t["units"]), vec!["tester"]);
        let refused = hub.refused_reads();
        assert!(
            !refused
                .iter()
                .any(|(who, k)| who == "unit-reader" && k.starts_with("doc.deploy.unit")),
            "targeted --unit should not enumerate or read other units: {refused:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn status_handles_missing_set_document() {
        let (hub, _) = MemoryHub::scripted();
        let deploy = hub.connect("deploy");
        let host = json!({
            "running_version": "0.1.0",
            "updated_at": AT,
            "active": {},
            "blocked": null,
            "units": {"builder": unit_rec(V_A, V_0, "idle", None)},
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-a", host).await;
        let client = hub.connect("operator");

        let val = status(&client, &[]).await;
        assert!(val["set"].is_null());
        let text = render(&val);
        assert!(text.contains("Flights: none"), "{text}");
        assert!(text.contains("builder"), "{text}");

        let waiting = status(&client, &["--waiting"]).await;
        assert!(keys(&waiting["hosts"]).is_empty());
        assert_eq!(render(&waiting), NONE_TEXT);
    }

    struct TestCli {
        client: MemoryClient,
        runtime: tokio::runtime::Runtime,
    }

    impl Command for TestCli {
        fn unit(&self) -> &str {
            "deploy"
        }
        fn version(&self) -> &str {
            "0.1.0"
        }
        fn run(&self, ctx: &Ctx) -> Result<Done> {
            if is_status_args(&ctx.args) {
                let filter = parse_args(&ctx.args[2..])?;
                let fut = query_done(&self.client, &filter);
                return self.runtime.block_on(fut);
            }
            let value = self.runtime.block_on(command(&self.client, &ctx.args))?;
            format_done(&ctx.args, value)
        }
    }

    fn invoke(cli: &TestCli, args: &[&str]) -> (i32, String, String) {
        let args = words(args);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run(cli, &args, &mut std::io::empty(), &mut out, &mut err);
        let out = String::from_utf8(out).unwrap();
        let err = String::from_utf8(err).unwrap();
        (code, out, err)
    }

    #[test]
    fn json_parity_and_cli_exit_codes() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (hub, _) = MemoryHub::scripted();
        runtime.block_on(seed_sample(&hub));
        let cli = TestCli {
            client: hub.connect("operator"),
            runtime,
        };

        // Explicit expected-output checks for `--json` and tabular CLI output.
        let json_cmd = ["deploy", "status", "--unit", "tester", "--json"];
        let (code, json_out, err) = invoke(&cli, &json_cmd);
        assert_eq!((code, err.as_str()), (EXIT_OK, ""));
        let parsed: Value = serde_json::from_str(&json_out).unwrap();
        assert_eq!(keys(&parsed["hosts"]), vec!["doc.deploy.host.host-a"]);
        assert_eq!(keys(&parsed["set"]["waiting"]), vec![B_OLD, B_RETRY]);
        assert!(parsed["set"]["flight"].is_null());

        let (code, text_out, err) = invoke(&cli, &["deploy", "status", "--unit", "tester"]);
        assert_eq!((code, err.as_str()), (EXIT_OK, ""));
        assert!(text_out.contains("Flights:\n"), "{text_out}");
        assert!(text_out.contains("waiting  ask-1"), "{text_out}");
        assert!(text_out.contains(B_RETRY), "{text_out}");
        assert!(text_out.contains("host-a  tester"), "{text_out}");
        assert!(text_out.contains("Restarts: none"), "{text_out}");

        let combos: &[&[&str]] = &[
            &[],
            &["--host", "host-a"],
            &["--unit", "tester"],
            &["--waiting"],
            &["--stalled"],
            &["--waiting", "--stalled"],
            &["--host", "host-a", "--unit", "tester", "--waiting"],
            &["--host", "host-a", "--unit", "tester", "--stalled"],
            &["--host", "host-a", "--unit", "deploy", "--stalled"],
        ];
        for flags in combos {
            let mut base = vec!["deploy", "status"];
            base.extend_from_slice(flags);
            let mut json_args = base.clone();
            json_args.push("--json");
            let (code, json_out, err) = invoke(&cli, &json_args);
            assert_eq!((code, err.as_str()), (EXIT_OK, ""), "{base:?}");
            let parsed: Value = serde_json::from_str(&json_out).unwrap();
            let req = words(&base);
            let fut = command(&cli.client, &req);
            let direct = cli.runtime.block_on(fut).unwrap();
            assert_eq!(parsed, direct, "JSON parity failed for {base:?}");

            let (code, text_out, err) = invoke(&cli, &base);
            assert_eq!((code, err.as_str()), (EXIT_OK, ""), "{base:?}");
            assert!(
                serde_json::from_str::<Value>(&text_out).is_err(),
                "non-json output should be tabular text: {text_out}"
            );
            assert_eq!(text_out, render(&direct), "{base:?}");
        }

        let bad_cases: &[&[&str]] = &[
            &["deploy", "status", "--bogus"],
            &["deploy", "status", "--bogus", "--json"],
            &["deploy", "status", "--host", "BAD"],
            &["deploy", "status", "--waiting", "--waiting"],
            &["deploy", "status", "--stalled", "--stalled"],
            &["deploy", "status", "--stalled=true"],
        ];
        for bad in bad_cases {
            let (code, out, err) = invoke(&cli, bad);
            assert_eq!(code, EXIT_USAGE, "{bad:?}");
            assert!(out.is_empty(), "{bad:?}: {out}");
            assert!(err.contains(USAGE), "{bad:?}: {err}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn filter_by_stalled_drops_healthy_in_progress_and_composes_with_flags() {
        let (hub, _) = MemoryHub::scripted();
        seed_sample(&hub).await;
        // Also add a healthy queued rollout for `bridge` (waiting, no stall/fault)
        // to verify `--waiting` keeps it while `--stalled` drops it.
        let deploy = hub.connect("deploy");
        let set_doc = get_doc(&deploy, SET).await;
        let mut set_val = set_doc.value;
        set_val["wanted"]["bridge"] = json!(V_3);
        set_val["asks"]["ask-bridge"] = json!({
            "unit": "bridge",
            "version": V_3,
            "prior": null,
            "signed": null,
            "force": null,
            "builds": {},
            "since": AT
        });
        update_doc(&deploy, SET, set_val, set_doc.revision).await;
        let bridge_doc = get_doc(&deploy, "doc.deploy.unit.bridge").await;
        let waiting_bridge = uc(
            "bridge",
            Some(V_3),
            RollState::Waiting,
            Some("waiting for deploy on host-a"),
            None,
            None,
            [(
                "host-b",
                hc(
                    Some(V_B),
                    Some(V_3),
                    RollState::Waiting,
                    Some("waiting for deploy on host-a"),
                    None,
                    None,
                ),
            )],
        );
        update_doc(
            &deploy,
            "doc.deploy.unit.bridge",
            serde_json::to_value(&waiting_bridge).unwrap(),
            bridge_doc.revision,
        )
        .await;

        let client = hub.connect("operator");

        // `--waiting` keeps healthy in-progress `deploy` (flight f1), healthy queued `bridge`,
        // stalled `tester`, and healthy pending restarts on host-b/host-c.
        let waiting = status(&client, &["--waiting"]).await;
        assert_eq!(
            keys(&waiting["hosts"]["doc.deploy.host.host-a"]["units"]),
            vec!["deploy", "tester"]
        );
        assert_eq!(
            keys(&waiting["hosts"]["doc.deploy.host.host-b"]["units"]),
            vec!["bridge"]
        );
        assert_eq!(waiting["set"]["flight"]["signed"]["order"]["id"], "f1");
        assert_eq!(keys(&waiting["restarts"]), vec!["host-b", "host-c"]);

        // `--stalled` drops settled `builder`, healthy active flight `f1` (`deploy`),
        // healthy queued `bridge`, healthy restarts, and `closed`, keeping only stalled `tester`.
        let stalled = status(&client, &["--stalled"]).await;
        assert_eq!(keys(&stalled["hosts"]), vec!["doc.deploy.host.host-a"]);
        let host_a = &stalled["hosts"]["doc.deploy.host.host-a"];
        assert_eq!(keys(&host_a["units"]), vec!["tester"]);
        assert_eq!(host_a["services"], json!(["tester"]));
        assert!(keys(&host_a["active"]).is_empty());
        assert!(stalled["set"]["flight"].is_null());
        assert_eq!(keys(&stalled["set"]["asks"]), vec!["ask-1"]);
        assert_eq!(keys(&stalled["set"]["stalled"]), vec!["tester"]);
        assert_eq!(keys(&stalled["set"]["waiting"]), vec![B_OLD, B_RETRY]);
        assert_eq!(keys(&stalled["set"]["ways"]), vec!["tester"]);
        assert!(stalled["set"]["closed"].as_array().unwrap().is_empty());
        assert!(keys(&stalled["restarts"]).is_empty());

        let text = render(&stalled);
        assert!(!text.contains("f1"), "{text}");
        assert!(!text.contains("host-a  deploy"), "{text}");
        assert!(!text.contains("installing"), "{text}");
        assert!(!text.contains("builder"), "{text}");
        assert!(!text.contains("bridge"), "{text}");
        assert!(text.contains("host-a  tester"), "{text}");
        assert!(text.contains("waiting for artifact"), "{text}");
        assert!(text.contains("Restarts: none"), "{text}");

        // Combining `--waiting` and `--stalled` (in either order) equals `--stalled`.
        let ws = status(&client, &["--waiting", "--stalled"]).await;
        let sw = status(&client, &["--stalled", "--waiting"]).await;
        assert_eq!(ws, stalled);
        assert_eq!(sw, stalled);
        assert_eq!(render(&ws), text);

        // Composition with `--host` and `--unit`.
        let ha_s = status(&client, &["--host", "host-a", "--stalled"]).await;
        assert_eq!(ha_s, stalled);

        let hb_s = status(&client, &["--host", "host-b", "--stalled"]).await;
        assert!(keys(&hb_s["hosts"]).is_empty());
        assert!(keys(&hb_s["restarts"]).is_empty());
        assert!(keys(&hb_s["set"]["asks"]).is_empty());
        assert_eq!(render(&hb_s), NONE_TEXT);

        let dep_s = status(&client, &["--unit", "deploy", "--stalled"]).await;
        assert!(keys(&dep_s["hosts"]).is_empty());
        assert!(dep_s["set"]["flight"].is_null());
        assert_eq!(render(&dep_s), NONE_TEXT);

        let ha_dep_s = status(
            &client,
            &["--host", "host-a", "--unit", "deploy", "--stalled"],
        )
        .await;
        assert!(keys(&ha_dep_s["hosts"]).is_empty());
        assert_eq!(render(&ha_dep_s), NONE_TEXT);

        let ha_tst_s = status(
            &client,
            &["--host", "host-a", "--unit", "tester", "--stalled"],
        )
        .await;
        assert_eq!(keys(&ha_tst_s["hosts"]), vec!["doc.deploy.host.host-a"]);
        assert_eq!(
            keys(&ha_tst_s["hosts"]["doc.deploy.host.host-a"]["units"]),
            vec!["tester"]
        );
        assert_eq!(keys(&ha_tst_s["set"]["asks"]), vec!["ask-1"]);
        assert_eq!(keys(&ha_tst_s["set"]["stalled"]), vec!["tester"]);
    }

    #[tokio::test(start_paused = true)]
    async fn prints_unit_documents_aggregate_scoping_fallback_ways_and_waiting_unhosted() {
        let (hub, _) = MemoryHub::scripted();
        let deploy = hub.connect("deploy");
        let pin_way = "hgl-ai rules set pins.builder '{\"version\":\"a\"}' --reason TEXT";
        let end_way = "hgl-ai deploy override end f-blk --reason TEXT";
        let fallback_way = format!("hgl-ai deploy override roll tester@{V_3} --reason TEXT");
        let f_other = flight_json("f-other", "host-b", "builder", V_2, V_1, B_DEPLOY);
        let mut f_pin = f_other.clone();
        f_pin["signed"]["order"]["id"] = json!("f-pin");
        f_pin["signed"]["order"]["host"] = json!("host-a");
        f_pin["signed"]["order"]["build"] = json!(B_BLD_1);
        let set = json!({
            "units": {},
            "wanted": {
                "builder": V_2,
                "watcher": V_3,
                "deploy": V_2,
                "bridge": V_2,
                "tester": V_3
            },
            "flight": f_other,
            "ended": {"host-a": f_pin},
            "pin_orders": {"builder": "f-pin"},
            "ways": {"builder": pin_way, "deploy": end_way, "tester": fallback_way},
            "stalled": {"builder": "rollback pin refused", "tester": "run failed"},
            "asks": {
                "new-unit-ask": {
                    "unit": "brandnew",
                    "version": V_4,
                    "prior": null,
                    "signed": null,
                    "force": null,
                    "builds": {},
                    "since": AT
                }
            },
            "ends": {}
        });
        put_doc(&deploy, SET, set).await;

        let host_a = json!({
            "running_version": "0.1.0",
            "updated_at": AT,
            "active": {},
            "blocked": null,
            "platform": "linux-x86_64",
            "units": {
                "builder": unit_rec_build(V_1, V_0, B_OLD, "idle", None),
                "bridge": unit_rec_build(V_2, V_1, B_BLD_2, "idle", None),
                "tester": unit_rec_build(V_1, V_0, B_OLD, "idle", None)
            },
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-a", host_a).await;
        let host_b = json!({
            "running_version": "0.1.0",
            "updated_at": AT,
            "active": {"f-other": "installing"},
            "blocked": null,
            "platform": "linux-x86_64",
            "units": {"builder": unit_rec_build(V_1, V_0, B_OLD, "installing", Some(V_2))},
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-b", host_b).await;

        let host_c = json!({
            "running_version": "0.1.0",
            "updated_at": AT,
            "active": {},
            "blocked": null,
            "platform": "linux-x86_64",
            "units": {"signedunit": unit_rec_build(V_A, V_0, B_OLD, "idle", None)},
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-c", host_c).await;

        for doc in [
            // builder: blocked on host-a (ended order + pin way), healthy rolling on host-b.
            uc(
                "builder",
                Some(V_2),
                RollState::Blocked,
                Some("rollback pin refused"),
                Some(pin_way),
                Some("f-other"),
                [
                    (
                        "host-a",
                        hc_blocked(V_1, V_2, "rollback pin refused", pin_way, "f-pin"),
                    ),
                    (
                        "host-b",
                        hc(
                            Some(V_1),
                            Some(V_2),
                            RollState::Rolling,
                            None,
                            None,
                            Some("f-other"),
                        ),
                    ),
                ],
            ),
            // deploy: blocked on missing host-gone (no doc.deploy.host.host-gone).
            uc(
                "deploy",
                Some(V_2),
                RollState::Blocked,
                Some("host-gone does not report"),
                Some(end_way),
                Some("f-blk"),
                [(
                    "host-gone",
                    hc_blocked(V_1, V_2, "host-gone does not report", end_way, "f-blk"),
                )],
            ),
            // bridge: only readable host-a is rolled, yet aggregate is blocked by unreadable
            // host-bad (conclusion.rs:1488-1510).
            uc(
                "bridge",
                Some(V_2),
                RollState::Blocked,
                Some("unreadable host reports for host-bad"),
                None,
                None,
                [("host-a", hc_rolled(V_2))],
            ),
            // tester: hosted unit whose published way is carried at the unit level alone
            // (conclusion.rs:857).
            uc(
                "tester",
                Some(V_3),
                RollState::Stalled,
                Some("run failed"),
                Some(&fallback_way),
                None,
                [("host-a", hc_stalled(V_1, V_3, "run failed"))],
            ),
            // watcher: unhosted waiting unit with no reason (conclusion.rs:815).
            uc("watcher", None, RollState::Waiting, None, None, None, []),
        ] {
            put_unit_doc(&deploy, &doc).await;
        }

        let client = hub.connect("operator");

        // Unfiltered prints host-a, host-b, missing host-gone, blocked aggregate bridge,
        // unhosted waiting watcher (no reason), and all three ways (including tester's fallback).
        let full = status(&client, &[]).await;
        let text = render(&full);
        assert!(find_line(&text, "host-a     builder").contains("rollback pin refused"));
        assert!(find_line(&text, "host-gone  deploy").contains("host-gone does not report"));
        assert!(
            find_line(&text, "-          bridge").contains("unreadable host reports for host-bad")
        );
        assert!(find_line(&text, "-          watcher").contains("waiting"));
        assert!(text.contains(pin_way), "{text}");
        assert!(text.contains(end_way), "{text}");
        assert!(text.contains(&fallback_way), "{text}");

        // `--unit bridge --stalled` retains the blocked aggregate even when its only host is rolled.
        let bridge_s = status(&client, &["--unit", "bridge", "--stalled"]).await;
        assert_eq!(bridge_s["units"]["bridge"]["state"], "blocked");
        assert!(
            render(&bridge_s).contains("unreadable host reports for host-bad"),
            "{}",
            render(&bridge_s)
        );

        // `--unit watcher --waiting` retains the unhosted waiting unit and prints it (not `Units: none`).
        let watcher_w = status(&client, &["--unit", "watcher", "--waiting"]).await;
        assert_eq!(watcher_w["units"]["watcher"]["state"], "waiting");
        let w_text = render(&watcher_w);
        assert!(!w_text.contains("Units: none"), "{w_text}");
        assert!(find_line(&w_text, "-     watcher").contains("waiting"));

        // `--waiting` keeps a newly queued request (`brandnew`) before any round publishes a conclusion.
        let waiting = status(&client, &["--waiting"]).await;
        assert!(keys(&waiting["set"]["asks"]).contains(&"new-unit-ask"));
        assert!(render(&waiting).contains("new-unit-ask"));

        // `--host host-b` (and `--host host-b --waiting`) re-summarizes `units.builder` to
        // rolling with no host-a reason or way.
        for flags in [
            vec!["--host", "host-b"],
            vec!["--host", "host-b", "--waiting"],
        ] {
            let b_view = status(&client, &flags).await;
            assert_eq!(b_view["units"]["builder"]["state"], "rolling", "{flags:?}");
            assert!(b_view["units"]["builder"]["reason"].is_null(), "{flags:?}");
            assert!(b_view["units"]["builder"]["way"].is_null(), "{flags:?}");
            assert_eq!(b_view["units"]["builder"]["order"], "f-other", "{flags:?}");
            let b_text = render(&b_view);
            assert!(!b_text.contains(pin_way), "{flags:?}: {b_text}");
            assert!(
                !b_text.contains("rollback pin refused"),
                "{flags:?}: {b_text}"
            );
        }

        // `--host host-b --stalled` drops healthy rolling host-b, pin_way, and ended host-a.
        let b_s = status(&client, &["--host", "host-b", "--stalled"]).await;
        assert!(b_s["set"]["flight"].is_null());
        assert!(keys(&b_s["set"]["ways"]).is_empty());
        assert!(keys(&b_s["set"]["pin_orders"]).is_empty());
        assert!(keys(&b_s["set"]["ended"]).is_empty());
        assert_eq!(render(&b_s), NONE_TEXT);

        // `--host host-a --stalled` keeps host-a's blocked builder, tester's fallback way, and drops f-other.
        let a_s = status(&client, &["--host", "host-a", "--stalled"]).await;
        assert!(a_s["set"]["flight"].is_null());
        assert_eq!(a_s["set"]["ways"]["builder"], pin_way);
        assert_eq!(a_s["set"]["ways"]["tester"], fallback_way);
        assert_eq!(a_s["set"]["pin_orders"]["builder"], "f-pin");
        let a_text = render(&a_s);
        assert!(a_text.contains(pin_way), "{a_text}");
        assert!(a_text.contains(&fallback_way), "{a_text}");
        assert!(!a_text.contains(end_way), "{a_text}");
        assert!(!a_text.contains("watcher"), "{a_text}");
    }

    #[tokio::test(start_paused = true)]
    async fn preserves_wanted_build_awaiting_proof_ambiguous_signed_and_host_scoping() {
        let (hub, _) = MemoryHub::scripted();
        let deploy = hub.connect("deploy");
        let cancel_msg = "cancelled on host-a: helper error";
        let set = json!({
            "units": {
                "builder": {
                    "version": V_A,
                    "builds": {"linux-x86_64": B_BLD_2, "macos-arm64": B_MAC_1},
                    "runs": {}
                },
                "deploy": {
                    "version": V_2,
                    "builds": {"linux-x86_64": B_DEPLOY, "macos-arm64": B_MAC_1},
                    "runs": {}
                },
                "tester": {
                    "version": V_A,
                    "builds": {"linux-x86_64": B_BLD_2},
                    "runs": {}
                },
                "epsilon": {"version": V_3, "builds": {}, "runs": {}}
            },
            "wanted": {
                "builder": V_A,
                "deploy": V_2,
                "tester": V_B,
                "epsilon": V_3,
                "proofunit": V_A,
                "signedunit": V_A
            },
            "builds": {
                B_DEPLOY: build_art_json("deploy", V_2, "linux-x86_64", "doc.builder.build.dep", 1),
                B_BLD_2: build_art_json("signedunit", V_B, "linux-x86_64", "doc.builder.build.sb", 2)
            },
            "waiting": {B_BLD_2: B_NEW},
            "asks": {
                "ask-proof": {
                    "unit": "proofunit",
                    "version": V_A,
                    "prior": null,
                    "signed": null,
                    "force": null,
                    "builds": {},
                    "since": AT
                },
                "ord-t": {
                    "unit": "tester",
                    "version": V_A,
                    "prior": null,
                    "signed": null,
                    "force": null,
                    "builds": {},
                    "since": AT
                },
                "ask-eps": {
                    "unit": "epsilon",
                    "version": V_3,
                    "prior": null,
                    "signed": null,
                    "force": null,
                    "builds": {},
                    "since": AT
                },
                "ov-eps": {
                    "unit": "epsilon",
                    "version": V_4,
                    "prior": null,
                    "signed": null,
                    "force": "ov-eps",
                    "builds": {"linux-x86_64": B_BLD_2},
                    "since": AT
                },
                "s1": signed_ask_json("ord-a", "host-a", "signedunit", V_B, V_A, B_BLD_2, None),
                "s2": signed_ask_json("ord-b", "host-b", "signedunit", V_B, V_A, B_MAC_1, None),
                "ask-b1": signed_ask_json("ord-b1", "host-a", "samehost", V_B, V_A, B_BLD_1, Some("first-build")),
                "ask-b2": signed_ask_json("ord-b2", "host-a", "samehost", V_B, V_A, B_BLD_2, Some("second-build"))
            },
            "stalled": {
                "builder": "waiting for host-a",
                "deploy": cancel_msg,
                "proofunit": "missing verdict",
                "epsilon": "missing verdict",
                "signedunit": "signed wait",
                "samehost": "stall on same ver"
            },
            "stalled_orders": {"signedunit": V_B, "samehost": V_B},
            "cancelled": {"deploy": {"build": B_DEPLOY, "order": 1, "reason": cancel_msg}},
            "flight": null,
            "ended": {},
            "ends": {}
        });
        put_doc(&deploy, SET, set).await;

        let host_a = json!({
            "running_version": "0.1.0",
            "updated_at": AT,
            "active": {},
            "blocked": null,
            "platform": "linux-x86_64",
            "units": {
                "builder": unit_rec_build(V_A, V_0, B_BLD_1, "idle", None),
                "deploy": unit_rec_build(V_1, V_0, B_OLD, "idle", None),
                "tester": unit_rec_build(V_A, V_0, B_BLD_1, "idle", None),
                "proofunit": unit_rec_build(V_A, V_0, B_BLD_1, "idle", None),
                "epsilon": unit_rec_build(V_1, V_0, B_OLD, "idle", None),
                "signedunit": unit_rec_build(V_A, V_0, B_BLD_1, "idle", None),
                "samehost": unit_rec_build(V_B, V_A, B_BLD_1, "idle", None)
            },
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-a", host_a).await;

        let host_b = json!({
            "running_version": "0.1.0",
            "updated_at": AT,
            "active": {},
            "blocked": null,
            "platform": "macos-arm64",
            "units": {
                "builder": unit_rec_build(V_A, V_0, B_MAC_1, "idle", None),
                "deploy": unit_rec_build(V_1, V_0, B_OLD, "idle", None),
                "signedunit": unit_rec_build(V_A, V_0, B_OLD, "idle", None),
                "samehost": unit_rec_build(V_A, V_0, B_OLD, "idle", None)
            },
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-b", host_b).await;

        put_doc(
            &deploy,
            "doc.deploy.host.host-c",
            host_doc_json(
                "linux-x86_64",
                json!({"signedunit": unit_rec_build(V_A, V_0, B_OLD, "idle", None)}),
            ),
        )
        .await;

        for doc in [
            uc_stalled(
                "builder",
                V_A,
                "waiting for host-a",
                [
                    ("host-a", hc_stalled(V_A, V_A, "waiting for host-a")),
                    ("host-b", hc_rolled(V_A)),
                ],
            ),
            uc_stalled(
                "deploy",
                V_2,
                cancel_msg,
                [
                    ("host-a", hc_stalled(V_1, V_2, cancel_msg)),
                    ("host-b", hc_waiting(V_1, V_2)),
                ],
            ),
            uc(
                "tester",
                Some(V_B),
                RollState::Waiting,
                None,
                None,
                None,
                [("host-a", hc_waiting(V_A, V_B))],
            ),
            uc_stalled(
                "proofunit",
                V_A,
                "missing verdict",
                [("host-a", hc_stalled(V_A, V_A, "missing verdict"))],
            ),
            uc_stalled(
                "epsilon",
                V_3,
                "missing verdict",
                [("host-a", hc_stalled(V_1, V_3, "missing verdict"))],
            ),
            uc_stalled(
                "signedunit",
                V_A,
                "signed wait",
                [
                    ("host-a", hc_stalled(V_A, V_B, "signed wait")),
                    ("host-b", hc_stalled(V_A, V_B, "signed wait")),
                    (
                        "host-c",
                        hc(
                            Some(V_A),
                            Some(V_B),
                            RollState::Waiting,
                            Some("waiting for its turn"),
                            None,
                            None,
                        ),
                    ),
                ],
            ),
            uc_stalled(
                "samehost",
                V_B,
                "stall on same ver",
                [
                    ("host-a", hc_stalled(V_B, V_B, "stall on same ver")),
                    ("host-b", hc_rolled(V_A)),
                ],
            ),
        ] {
            put_unit_doc(&deploy, &doc).await;
        }

        let client = hub.connect("operator");
        let full = status(&client, &[]).await;
        let text = render(&full);

        // 1. Same-version build mismatch and awaiting-proof texts stay equal.
        let b_a = find_line(&text, "host-a  builder");
        assert!(b_a.contains(&format!("wanted build {B_BLD_2}")), "{b_a}");
        assert!(b_a.contains("waiting for host-a"), "{b_a}");
        assert!(find_line(&text, "host-b  builder").ends_with("idle     -"));
        assert!(find_line(&text, "host-a  proofunit").contains("awaiting proof for"));
        assert!(find_line(&text, "host-a  tester").contains(&format!("wanted build {B_BLD_2}")));

        // 2. Epsilon V_3 stall does NOT label healthy V_4 override `ov-eps`, and `--stalled` drops `ov-eps`.
        assert!(find_line(&text, "waiting   ask-eps").contains("missing verdict"));
        let ov_line = find_line(&text, "override  ov-eps");
        assert!(!ov_line.contains("missing verdict"), "{ov_line}");
        let eps_s = status(&client, &["--unit", "epsilon", "--stalled"]).await;
        assert_eq!(keys(&eps_s["set"]["asks"]), vec!["ask-eps"]);

        // 3. Multi-host ambiguous signed stall prints `ambiguous (host-a, host-b): signed wait`
        //    and is not attributed to either signed flight or host row.
        assert!(
            text.contains("ambiguous (host-a, host-b): signed wait"),
            "{text}"
        );
        assert!(!find_line(&text, "signed    s1").contains("signed wait"));
        assert!(!find_line(&text, "signed    s2").contains("signed wait"));
        assert!(!find_line(&text, "host-a  signedunit").contains("signed wait"));
        assert!(!find_line(&text, "host-b  signedunit").contains("signed wait"));

        // 4. Same-host two signed asks (`ask-b1`/`ask-b2`): neither flight claims the stall,
        //    and `--host host-a --waiting` drops settled `ask-b1` while keeping `ask-b2` unlabelled.
        assert!(find_line(&text, "signed    ask-b1").contains("awaiting first-build"));
        assert!(find_line(&text, "signed    ask-b2").contains("awaiting second-build"));
        assert!(find_line(&text, "host-a  samehost").contains("stall on same ver"));
        assert!(!find_line(&text, "host-b  samehost").contains("stall on same ver"));
        let f_aw =
            StatusFilter::parse(&["--host", "host-a", "--unit", "samehost", "--waiting"]).unwrap();
        let done_aw = query_done(&client, &f_aw).await.unwrap();
        assert_eq!(keys(&done_aw.value["set"]["asks"]), vec!["ask-b2"]);
        let r2_aw = find_line(&done_aw.text, "signed  ask-b2");
        assert!(r2_aw.contains("awaiting second-build"), "{r2_aw}");
        assert!(!r2_aw.contains("stall on same ver"), "{r2_aw}");

        // 5. `--host host-b` (macos-arm64) drops Linux platform cancellation and host-a's signed retry.
        let b_only = status(&client, &["--host", "host-b"]).await;
        assert!(keys(&b_only["set"]["cancelled"]).is_empty());
        assert!(keys(&b_only["set"]["waiting"]).is_empty());
        assert!(!render(&b_only).contains(cancel_msg));

        // 6. `--host host-c` (Waiting with its own reason) drops the host-a/host-b ambiguous signed stall.
        let c_done = query_done(
            &client,
            &StatusFilter::parse(&["--host", "host-c"]).unwrap(),
        )
        .await
        .unwrap();
        assert!(c_done.value["set"]["stalled"]["signedunit"].is_null());
        assert!(c_done.value["set"]["stalled_orders"]["signedunit"].is_null());
        assert!(
            !c_done
                .text
                .contains("ambiguous (host-a, host-b): signed wait"),
            "{}",
            c_done.text
        );
        assert!(
            c_done.text.contains("waiting for its turn"),
            "{}",
            c_done.text
        );
    }

    #[tokio::test(start_paused = true)]
    async fn signed_release_host_scoping_and_stale_conclusion_before_new_broken_flight() {
        let (hub, _) = MemoryHub::scripted();
        let deploy = hub.connect("deploy");

        // Part 1: signed release entry + held signed retry for host-a does not leak into `--host host-b`.
        let set = json!({
            "units": {
                "builder": {"version": V_A, "builds": {"linux-x86_64": B_BLD_2}, "runs": {}}
            },
            "wanted": {"builder": V_A},
            "stalled_orders": {"builder": V_A},
            "waiting": {B_BLD_2: B_NEW},
            "asks": {
                "s1": signed_ask_json("ord-s1", "host-a", "builder", V_A, V_A, B_BLD_2, None)
            },
            "flight": null,
            "ended": {},
            "ends": {}
        });
        put_doc(&deploy, SET, set).await;
        for name in ["host-a", "host-b"] {
            let host = host_doc_json(
                "linux-x86_64",
                json!({"builder": unit_rec_build(V_A, V_0, B_BLD_1, "idle", None)}),
            );
            put_doc(&deploy, &host_key(name), host).await;
        }
        put_unit_doc(
            &deploy,
            &uc_stalled(
                "builder",
                V_A,
                "signed build held",
                [
                    ("host-a", hc_stalled(V_A, V_A, "signed build held")),
                    ("host-b", hc_rolled(V_A)),
                ],
            ),
        )
        .await;

        let client = hub.connect("operator");
        let b = status(&client, &["--host", "host-b"]).await;
        assert!(keys(&b["set"]["units"]).is_empty());
        assert!(keys(&b["set"]["asks"]).is_empty());
        assert!(keys(&b["set"]["waiting"]).is_empty());
        assert!(find_line(&render(&b), "host-b  builder").ends_with("idle   -"));
        let b_w = status(&client, &["--host", "host-b", "--waiting"]).await;
        assert!(keys(&b_w["hosts"]).is_empty());
        assert_eq!(render(&b_w), NONE_TEXT);

        // Part 2: stale Rolled conclusion (order: None) from prior round must not mask a newly
        // saved broken flight `f-new` and its `blocked` alert under `--stalled`.
        edit_doc(&deploy, SET, |v| {
            v["flight"] = flight_json("f-new", "host-b", "builder", V_2, V_A, B_DEPLOY);
            v["blocked"] = json!("builder broken on host-b: helper died");
        })
        .await;
        edit_doc(&deploy, "doc.deploy.host.host-b", |v| {
            let mut brk = unit_rec_build(V_A, V_0, B_BLD_1, "broken", Some(V_2));
            brk["reason"] = json!("helper died");
            v["units"]["builder"] = brk;
        })
        .await;

        let b_s = status(&client, &["--host", "host-b", "--stalled"]).await;
        assert_eq!(b_s["set"]["flight"]["signed"]["order"]["id"], "f-new");
        assert_eq!(
            b_s["set"]["blocked"],
            "builder broken on host-b: helper died"
        );
        assert_eq!(b_s["units"]["builder"]["state"], "blocked");
        assert_eq!(b_s["units"]["builder"]["order"], "f-new");
        assert_eq!(
            keys(&b_s["hosts"]["doc.deploy.host.host-b"]["units"]),
            vec!["builder"]
        );

        // Part 3: prior Stalled conclusion (order: None) before a new healthy installing flight
        // `f-ok` must NOT keep the flight, host, or unit in `--stalled`.
        edit_doc(&deploy, SET, |v| {
            v["flight"] = flight_json("f-ok", "host-b", "builder", V_2, V_A, B_DEPLOY);
            v["blocked"] = Value::Null;
        })
        .await;
        edit_doc(&deploy, "doc.deploy.host.host-b", |v| {
            v["units"]["builder"] = unit_rec_build(V_A, V_0, B_BLD_1, "installing", Some(V_2));
        })
        .await;
        let stalled_doc = uc_stalled(
            "builder",
            V_A,
            "old stall",
            [("host-b", hc_stalled(V_A, V_A, "old stall"))],
        );
        edit_doc(&deploy, "doc.deploy.unit.builder", |v| {
            *v = serde_json::to_value(&stalled_doc).unwrap();
        })
        .await;
        let ok_s = status(&client, &["--host", "host-b", "--stalled"]).await;
        assert!(ok_s["set"]["flight"].is_null());
        assert!(keys(&ok_s["hosts"]).is_empty());
        assert!(keys(&ok_s["units"]).is_empty());
        assert_eq!(render(&ok_s), NONE_TEXT);

        // Part 4: stale conclusion + unreadable host doc on active flight stays stalled.
        edit_doc(&deploy, SET, |v| {
            v["blocked"] = json!("unreadable host reports for host-b");
        })
        .await;
        edit_doc(&deploy, "doc.deploy.host.host-b", |v| {
            *v = json!({"corrupt": true});
        })
        .await;
        let unrd_s = status(&client, &["--host", "host-b", "--stalled"]).await;
        assert_eq!(unrd_s["set"]["flight"]["signed"]["order"]["id"], "f-ok");
        assert_eq!(unrd_s["units"]["builder"]["state"], "blocked");
    }

    #[tokio::test(start_paused = true)]
    async fn shared_build_signed_run_cancel_and_host_scoped_rolled_without_wanted() {
        let (hub, _) = MemoryHub::scripted();
        let deploy = hub.connect("deploy");
        let set = json!({
            "units": {
                "shared": {"version": V_1, "builds": {"linux-x86_64": B_NEW}, "runs": {}},
                "builder": {"version": V_A, "builds": {"linux-x86_64": B_BLD_1}, "runs": {}}
            },
            "wanted": {"shared": V_1, "builder": V_A},
            "builds": {
                B_BLD_2: build_art_json("builder", V_B, "linux-x86_64", "doc.builder.build.sb", 1)
            },
            "runs": {B_BLD_2: "r-signed"},
            "waiting": {B_NEW: B_DEPLOY, "r-signed": "r-retry"},
            "cancelled": {
                "builder": {"build": B_BLD_2, "order": 1, "reason": "other host signed cancel"}
            },
            "asks": {
                "s-shared": signed_ask_json("o-sh", "host-gone", "shared", V_1, V_0, B_NEW, None),
                "s-other": signed_ask_json("o-ot", "host-gone", "builder", V_B, V_A, B_BLD_2, None)
            },
            "flight": null,
            "ended": {},
            "ends": {}
        });
        put_doc(&deploy, SET, set).await;
        put_doc(
            &deploy,
            "doc.deploy.host.host-a",
            host_doc_json(
                "linux-x86_64",
                json!({
                    "shared": unit_rec_build(V_0, V_0, B_OLD, "idle", None),
                    "builder": unit_rec_build(V_0, V_0, B_OLD, "idle", None)
                }),
            ),
        )
        .await;
        for (name, ver) in [("shared", V_1), ("builder", V_A)] {
            put_unit_doc(
                &deploy,
                &uc(
                    name,
                    Some(ver),
                    RollState::Waiting,
                    None,
                    None,
                    None,
                    [("host-a", hc_waiting(V_0, ver))],
                ),
            )
            .await;
        }

        let client = hub.connect("operator");
        let a = status(&client, &["--host", "host-a"]).await;
        // Own ordinary release build B_NEW stays in waiting despite host-gone's signed ask;
        // host-gone's signed release-test run and same-platform signed cancellation are dropped.
        assert_eq!(keys(&a["set"]["waiting"]), vec![B_NEW]);
        assert!(keys(&a["set"]["cancelled"]).is_empty());

        // Host-scoped summary of a Rolled host without `wanted` stays schema-valid (Waiting).
        let no_wanted = uc(
            "orphan",
            None,
            RollState::Waiting,
            None,
            None,
            None,
            [(
                "host-a",
                hc(Some(V_A), None, RollState::Rolled, None, None, None),
            )],
        );
        let summarized = summarize_unit_doc(&no_wanted, no_wanted.hosts.clone(), true, false);
        assert_eq!(summarized.state, RollState::Waiting);
        let encoded = serde_json::to_value(&summarized).unwrap();
        assert!(hgl_ai_kit::contract::read::<UnitConclusion>(&encoded).is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_keeps_health_faults_and_unreadable_host_unit_or_set_docs() {
        let (hub, _) = MemoryHub::scripted();
        let deploy = hub.connect("deploy");
        let rules = hub.connect("rules");
        let set = json!({
            "units": {
                "builder": {"version": V_A, "builds": {"linux-x86_64": B_BLD_1}, "runs": {}},
                "tester": {"version": V_2, "builds": {"linux-x86_64": B_NEW}, "runs": {}}
            },
            "wanted": {"builder": V_A, "tester": V_2},
            "flight": null,
            "ended": {},
            "ends": {},
            "health": {
                "behind": {},
                "active": {
                    "host-ok": [],
                    "host-miss": [format!("missing-round-{V_A}")],
                    "host-gone": [format!("missing-round-{V_A}")],
                    "host-behind": [format!("behind-{V_A}")]
                },
                "missing": ["host-miss", "host-gone"]
            }
        });
        put_doc(&deploy, SET, set).await;

        let host_ok = json!({
            "running_version": "0.1.0",
            "updated_at": AT,
            "active": {},
            "blocked": null,
            "platform": "linux-x86_64",
            "units": {"builder": unit_rec_build(V_A, V_0, B_BLD_1, "idle", None)},
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-ok", host_ok).await;

        let host_miss = json!({
            "running_version": "0.1.0",
            "updated_at": AT,
            "active": {},
            "blocked": null,
            "platform": "linux-x86_64",
            "units": {"builder": unit_rec_build(V_A, V_0, B_BLD_1, "idle", None)},
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-miss", host_miss).await;

        let host_behind = json!({
            "running_version": "0.1.0",
            "updated_at": AT,
            "active": {},
            "blocked": null,
            "platform": "linux-x86_64",
            "units": {
                "builder": unit_rec_build(V_A, V_0, B_BLD_1, "idle", None),
                "tester": unit_rec_build(V_1, V_0, B_OLD, "idle", None)
            },
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-behind", host_behind).await;

        let host_blocked = json!({
            "running_version": "0.1.0",
            "updated_at": AT,
            "active": {},
            "blocked": "agent lock held",
            "platform": "linux-x86_64",
            "units": {"builder": unit_rec_build(V_A, V_0, B_BLD_1, "idle", None)},
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-blocked", host_blocked).await;

        let host_refused = json!({
            "running_version": "0.1.0",
            "updated_at": AT,
            "active": {},
            "blocked": null,
            "platform": "linux-x86_64",
            "units": {"builder": unit_rec_build(V_A, V_0, B_BLD_1, "idle", None)},
            "restarts": {"5": "Refused"}
        });
        put_doc(&deploy, "doc.deploy.host.host-refused", host_refused).await;
        put_doc(
            &rules,
            RULES,
            json!({
                "dispatch_hold": {
                    "next": 6,
                    "holds": [{
                        "id": 5,
                        "host": "host-refused",
                        "restart": true,
                        "reason": "kernel",
                        "by": "deploy",
                        "at": AT
                    }]
                }
            }),
        )
        .await;

        put_doc(
            &deploy,
            "doc.deploy.host.host-bad",
            json!({"corrupt": true}),
        )
        .await;

        let rolled_host = hc_rolled(V_A);
        put_unit_doc(
            &deploy,
            &uc(
                "builder",
                Some(V_A),
                RollState::Rolled,
                None,
                None,
                None,
                [
                    ("host-ok", rolled_host.clone()),
                    ("host-miss", rolled_host.clone()),
                    ("host-behind", rolled_host.clone()),
                    ("host-blocked", rolled_host.clone()),
                    ("host-refused", rolled_host),
                ],
            ),
        )
        .await;
        put_unit_doc(
            &deploy,
            &uc_stalled(
                "tester",
                V_2,
                "roll behind",
                [("host-behind", hc_stalled(V_1, V_2, "roll behind"))],
            ),
        )
        .await;
        put_doc(
            &deploy,
            "doc.deploy.unit.corrupt-u",
            json!({"unit": "corrupt-u", "state": "bogus"}),
        )
        .await;

        let client = hub.connect("operator");
        let done_s = query_done(&client, &StatusFilter::parse(&["--stalled"]).unwrap())
            .await
            .unwrap();
        let s = &done_s.value;
        assert_eq!(
            keys(&s["hosts"]),
            vec![
                "doc.deploy.host.host-bad",
                "doc.deploy.host.host-behind",
                "doc.deploy.host.host-blocked",
                "doc.deploy.host.host-miss",
                "doc.deploy.host.host-refused",
            ]
        );
        assert_eq!(
            s["hosts"]["doc.deploy.host.host-bad"],
            json!({"corrupt": true})
        );
        assert_eq!(
            keys(&s["hosts"]["doc.deploy.host.host-behind"]["units"]),
            vec!["tester"]
        );
        assert_eq!(keys(&s["restarts"]), vec!["host-refused"]);
        assert_eq!(
            s["set"]["health"]["missing"],
            json!(["host-miss", "host-gone"])
        );

        let text = &done_s.text;
        assert!(!text.contains("host-ok"), "{text}");
        assert!(text.contains("Host host-bad: unreadable"), "{text}");
        assert!(text.contains("Unit corrupt-u: unreadable"), "{text}");
        assert!(
            text.contains("Host host-blocked blocked: agent lock held"),
            "{text}"
        );
        assert!(text.contains("Host host-miss: missing-round"), "{text}");
        assert!(text.contains("Host host-gone: missing-round"), "{text}");
        assert!(text.contains("host-behind  tester"), "{text}");
        assert!(text.contains("hgl-ai hold clear 5 --reason TEXT"), "{text}");

        // Without `--stalled`, plain output does NOT add unreadable alerts.
        let done_plain = query_done(&client, &StatusFilter::default()).await.unwrap();
        assert!(
            !done_plain.text.contains("unreadable"),
            "{}",
            done_plain.text
        );

        // `--unit builder --stalled` retains member hosts with host-level faults and drops
        // both host-ok AND host-behind (whose `behind-*` fault belongs only to `tester`).
        let u_s = status(&client, &["--unit", "builder", "--stalled"]).await;
        assert_eq!(
            keys(&u_s["hosts"]),
            vec![
                "doc.deploy.host.host-blocked",
                "doc.deploy.host.host-miss",
                "doc.deploy.host.host-refused",
            ]
        );

        // `--unit tester --stalled` retains host-behind with lagging tester.
        let t_s = status(&client, &["--unit", "tester", "--stalled"]).await;
        assert_eq!(keys(&t_s["hosts"]), vec!["doc.deploy.host.host-behind"]);
        assert_eq!(
            keys(&t_s["hosts"]["doc.deploy.host.host-behind"]["units"]),
            vec!["tester"]
        );

        // `--host host-miss --unit tester --stalled` drops host-miss (which never ran tester).
        let miss_other = status(
            &client,
            &["--host", "host-miss", "--unit", "tester", "--stalled"],
        )
        .await;
        assert!(keys(&miss_other["hosts"]).is_empty());
        assert!(
            miss_other["set"]["health"]["missing"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert_eq!(render(&miss_other), NONE_TEXT);

        // `--host host-ok --stalled` drops everything.
        let ok_s = status(&client, &["--host", "host-ok", "--stalled"]).await;
        assert!(keys(&ok_s["hosts"]).is_empty());
        assert_eq!(render(&ok_s), NONE_TEXT);

        // `--host host-bad --stalled` retains the unreadable host doc and surfaces the alert.
        let bad_done = query_done(
            &client,
            &StatusFilter::parse(&["--host", "host-bad", "--stalled"]).unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(
            bad_done.value["hosts"]["doc.deploy.host.host-bad"],
            json!({"corrupt": true})
        );
        assert!(
            bad_done.text.contains("Host host-bad: unreadable"),
            "{}",
            bad_done.text
        );

        // Unreadable set doc surfaces `Set: unreadable` under `--stalled` only.
        for corrupt_set in [
            json!({"corrupt": true}),
            json!("corrupt"),
            json!({"units": {"bridge": {"builds": {}}}}),
        ] {
            let doc = get_doc(&deploy, SET).await;
            update_doc(&deploy, SET, corrupt_set.clone(), doc.revision).await;
            let s_bad = query_done(&client, &StatusFilter::parse(&["--stalled"]).unwrap())
                .await
                .unwrap();
            assert_eq!(s_bad.value["set"], corrupt_set);
            assert!(s_bad.text.contains("Set: unreadable"), "{}", s_bad.text);
            assert_eq!(
                s_bad.value["hosts"]["doc.deploy.host.host-bad"],
                json!({"corrupt": true})
            );
            assert!(
                !keys(&s_bad.value["hosts"]).contains(&"doc.deploy.host.host-ok"),
                "healthy host should still be dropped when set is unreadable"
            );
            let plain_bad = query_done(&client, &StatusFilter::default()).await.unwrap();
            assert!(
                !plain_bad.text.contains("Set: unreadable"),
                "{}",
                plain_bad.text
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_scopes_malformed_set_and_host_docs_without_leaking_healthy_items() {
        let (hub, _) = MemoryHub::scripted();
        let deploy = hub.connect("deploy");

        let set = json!({
            "units": {
                "deploy": {"version": V_2, "builds": {"linux-x86_64": B_DEPLOY}, "runs": {}},
                "tester": {"version": V_3, "builds": {"linux-x86_64": B_NEW}, "runs": {}}
            },
            "wanted": {"deploy": V_2, "tester": V_3},
            "flight": flight_json("f-b", "host-b", "deploy", V_2, V_1, B_DEPLOY),
            "closed": [{"id": "c1", "unit": "deploy", "version": V_1, "reason": "old", "at": "20261224T000000Z"}],
            "health": 42
        });
        put_doc(&deploy, SET, set).await;

        let host_a = json!({
            "running_version": "0.1.0",
            "updated_at": AT,
            "active": {},
            "blocked": null,
            "platform": "linux-x86_64",
            "units": {
                "builder": unit_rec_build(V_A, V_0, B_BLD_1, "idle", None),
                "tester": {"state": "bogus"}
            },
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-a", host_a).await;

        let host_b = json!({
            "running_version": "0.1.0",
            "updated_at": AT,
            "active": {"f-b": "installing"},
            "blocked": null,
            "platform": "linux-x86_64",
            "units": {
                "deploy": unit_rec_build(V_1, V_0, B_OLD, "installing", Some(V_2))
            },
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-b", host_b).await;

        let host_ts = json!({
            "running_version": "0.1.0",
            "updated_at": "bad",
            "active": {},
            "blocked": null,
            "platform": "linux-x86_64",
            "units": {
                "builder": unit_rec_build(V_A, V_0, B_BLD_1, "idle", None)
            },
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-ts", host_ts).await;

        let client = hub.connect("operator");

        let scoped = query_done(
            &client,
            &StatusFilter::parse(&["--host", "host-a", "--unit", "tester", "--stalled"]).unwrap(),
        )
        .await
        .unwrap();
        assert!(scoped.value["set"]["flight"].is_null());
        assert_eq!(scoped.value["set"]["health"], json!(42));
        assert!(scoped.value["set"]["closed"].as_array().unwrap().is_empty());
        assert_eq!(keys(&scoped.value["hosts"]), vec!["doc.deploy.host.host-a"]);
        assert!(scoped.text.contains("Set: unreadable"), "{}", scoped.text);
        assert!(
            scoped.text.contains("Host host-a: unreadable"),
            "{}",
            scoped.text
        );

        let scoped_plain = status(&client, &["--host", "host-a", "--unit", "tester"]).await;
        assert!(scoped_plain["set"]["flight"].is_null());
        assert!(scoped_plain["set"]["closed"].as_array().unwrap().is_empty());

        let all_s = query_done(&client, &StatusFilter::parse(&["--stalled"]).unwrap())
            .await
            .unwrap();
        assert_eq!(
            keys(&all_s.value["hosts"]),
            vec!["doc.deploy.host.host-a", "doc.deploy.host.host-ts"]
        );
        assert_eq!(
            keys(&all_s.value["hosts"]["doc.deploy.host.host-a"]["units"]),
            vec!["tester"]
        );
        assert!(
            all_s.text.contains("Host host-ts: unreadable"),
            "{}",
            all_s.text
        );

        let sib = query_done(
            &client,
            &StatusFilter::parse(&["--host", "host-a", "--unit", "builder", "--stalled"]).unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(keys(&sib.value["hosts"]), vec!["doc.deploy.host.host-a"]);
        assert!(keys(&sib.value["hosts"]["doc.deploy.host.host-a"]["units"]).is_empty());
        assert!(sib.text.contains("Host host-a: unreadable"), "{}", sib.text);
    }
}
