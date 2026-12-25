//! Filtering and human-readable display for `hgl-ai deploy status`.
use super::*;
use hgl_ai_kit::command::{Done, Usage};
use hgl_ai_kit::hub::{is_head, is_host};

pub const USAGE: &str = "usage: hgl-ai deploy status [--host HOST] [--unit UNIT] [--waiting]";

const FLIGHT_HEADERS: &[&str] = &["KIND", "ID", "HOST", "UNIT", "VERSION", "DETAIL"];
const UNIT_HEADERS: &[&str] = &["HOST", "UNIT", "INSTALLED", "PRIOR", "STATE", "REASON"];
const WAY_HEADERS: &[&str] = &["UNIT", "COMMAND"];
const RESTART_HEADERS: &[&str] = &["HOST", "HOLD", "STATE", "COMMAND"];

/// A unit's name, as `file.unit.v1` has it: `^[a-z][a-z0-9-]{0,31}$`.
fn is_unit(s: &str) -> bool {
    is_host(s) && s.starts_with(|c: char| c.is_ascii_lowercase())
}

fn host_name(doc_key: &str) -> &str {
    doc_key.strip_prefix("doc.deploy.host.").unwrap_or(doc_key)
}

fn short_ver(v: Option<&str>) -> String {
    match v {
        None | Some("") => "-".into(),
        Some(s) if is_head(s) => s[..12].into(),
        Some(s) => s.into(),
    }
}

fn flight_target(flight: &Value) -> Option<(String, String)> {
    let order = &flight["signed"]["order"];
    let host = order["host"].as_str()?;
    let unit = order["unit"].as_str()?;
    Some((host.to_owned(), unit.to_owned()))
}

fn restart_unfinished(v: &Value) -> bool {
    !matches!(v.as_str(), Some("Done" | "Refused"))
}

fn has_unfinished_host_restart(host: &Value) -> bool {
    let Some(restarts) = host["restarts"].as_object() else {
        return false;
    };
    restarts.values().any(restart_unfinished)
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

fn host_has_unit(known: &Map<String, Set<String>>, host: &str, unit: &str) -> bool {
    known.get(host).is_some_and(|units| units.contains(unit))
}

fn object_keys(v: &Value) -> Set<String> {
    let Some(map) = v.as_object() else {
        return Set::new();
    };
    map.keys().cloned().collect()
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
}

impl StatusFilter {
    pub fn is_empty(&self) -> bool {
        self.host.is_none() && self.unit.is_none() && !self.waiting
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

pub async fn query(h: &dyn Hub, filter: &StatusFilter) -> Result<Value> {
    let mut hosts = Map::new();
    match &filter.host {
        Some(host) => {
            let key = host_key(host);
            if let Some(doc) = h.doc_get(&key).await? {
                hosts.insert(key, doc.value);
            }
        }
        None => {
            for name in h.doc_keys("doc.deploy.host.").await? {
                let doc = h.doc_get(&name).await?.context("host missing")?;
                hosts.insert(name, doc.value);
            }
        }
    }
    // Not every reader of the status can read the rules.
    let rules_doc = h.doc_get(RULES).await.ok().flatten();
    let rules = rules_doc.map(|d| d.value).unwrap_or_default();
    let restarts = ways::restarts(&rules, &hosts);
    let set = h.doc_get(SET).await?.map(|d| d.value);
    let mut value = json!({"set": set, "hosts": hosts, "restarts": restarts});
    apply_filter(&mut value, filter);
    Ok(value)
}

struct SetIndex {
    wanted: Map<String, String>,
    id_unit: Map<String, String>,
    stalled: Set<String>,
    cancelled: Set<String>,
    waiting_units: Set<String>,
    flight: Option<(String, String)>,
    ended: Map<String, String>,
    pending_ends: Vec<(String, String)>,
    asks: Vec<(String, Option<String>)>,
    missing: Set<String>,
}

impl SetIndex {
    fn from_set(set: &Value) -> Self {
        let mut wanted = Map::new();
        let mut id_unit = Map::new();
        if let Some(units) = set["units"].as_object() {
            for (unit, entry) in units {
                if let Some(version) = entry["version"].as_str() {
                    wanted.insert(unit.clone(), version.to_owned());
                }
                for map_key in ["builds", "runs"] {
                    if let Some(ids) = entry[map_key].as_object() {
                        for id in ids.values().filter_map(Value::as_str) {
                            id_unit.insert(id.to_owned(), unit.clone());
                        }
                    }
                }
            }
        }
        if let Some(map) = set["wanted"].as_object() {
            for (unit, version) in map {
                if let Some(version) = version.as_str() {
                    wanted.insert(unit.clone(), version.to_owned());
                }
            }
        }
        for key in ["builds", "unbuilt"] {
            if let Some(builds) = set[key].as_object() {
                for (id, artifact) in builds {
                    if let Some(unit) = artifact["unit"].as_str() {
                        id_unit.insert(id.clone(), unit.to_owned());
                    }
                }
            }
        }
        if let Some(runs) = set["runs"].as_object() {
            for (build_id, run_id) in runs {
                let Some(run_id) = run_id.as_str() else {
                    continue;
                };
                let Some(unit) = id_unit.get(build_id).cloned() else {
                    continue;
                };
                id_unit.insert(run_id.to_owned(), unit);
            }
        }
        let mut stalled = Set::new();
        if let Some(map) = set["stalled"].as_object() {
            for (unit, reason) in map {
                if reason.as_str().is_some_and(|s| !s.is_empty()) {
                    stalled.insert(unit.clone());
                }
            }
        }
        let cancelled = object_keys(&set["cancelled"]);
        let mut waiting_units = Set::new();
        if let Some(map) = set["waiting"].as_object() {
            for id in map.keys() {
                if let Some(unit) = id_unit.get(id) {
                    waiting_units.insert(unit.clone());
                }
            }
        }
        let flight = flight_target(&set["flight"]);
        let mut ended = Map::new();
        if let Some(map) = set["ended"].as_object() {
            for (host, f) in map {
                if let Some((_, unit)) = flight_target(f) {
                    ended.insert(host.clone(), unit);
                }
            }
        }
        let mut pending_ends = Vec::new();
        if let Some(map) = set["ends"].as_object() {
            for end in map.values() {
                if end["state"] != "pending" {
                    continue;
                }
                let Some(host) = end["host"].as_str() else {
                    continue;
                };
                let Some(unit) = end["unit"].as_str() else {
                    continue;
                };
                pending_ends.push((host.to_owned(), unit.to_owned()));
            }
        }
        let mut asks = Vec::new();
        if let Some(map) = set["asks"].as_object() {
            for roll in map.values() {
                let Some(unit) = roll["unit"].as_str() else {
                    continue;
                };
                let order = &roll["signed"]["order"];
                let host = order["host"].as_str().map(str::to_owned);
                asks.push((unit.to_owned(), host));
            }
        }
        let mut missing = Set::new();
        if let Some(arr) = set["health"]["missing"].as_array() {
            for host in arr.iter().filter_map(Value::as_str) {
                missing.insert(host.to_owned());
            }
        }
        Self {
            wanted,
            id_unit,
            stalled,
            cancelled,
            waiting_units,
            flight,
            ended,
            pending_ends,
            asks,
            missing,
        }
    }

    fn has_flight(&self, host: &str, unit: &str) -> bool {
        let Some((h, u)) = &self.flight else {
            return false;
        };
        h == host && u == unit
    }

    fn has_pending_end(&self, host: &str, unit: &str) -> bool {
        let ends = &self.pending_ends;
        ends.iter().any(|(h, u)| h == host && u == unit)
    }

    fn host_active(&self, host: &str) -> bool {
        let in_flight = self.flight.as_ref().is_some_and(|(h, _)| h == host);
        let in_ends = self.pending_ends.iter().any(|(h, _)| h == host);
        in_flight || self.ended.contains_key(host) || in_ends || self.missing.contains(host)
    }

    fn unit_waiting(&self, host: &str, unit: &str, rec: &Value) -> bool {
        let active = rec["state"].as_str() != Some("idle") || !rec["work"].is_null();
        if active || !rec["pending"].is_null() {
            return true;
        }
        if let Some(want) = self.wanted.get(unit)
            && rec["installed"].as_str() != Some(want.as_str())
        {
            return true;
        }
        let held = self.stalled.contains(unit) || self.cancelled.contains(unit);
        if held || self.waiting_units.contains(unit) {
            return true;
        }
        if self.has_flight(host, unit) || self.has_pending_end(host, unit) {
            return true;
        }
        if self.ended.get(host).is_some_and(|u| u == unit) {
            return true;
        }
        for (u, ah) in &self.asks {
            if u == unit && ah.as_deref().is_none_or(|h| h == host) {
                return true;
            }
        }
        false
    }
}

pub fn apply_filter(value: &mut Value, filter: &StatusFilter) {
    if filter.is_empty() {
        return;
    }
    let index = SetIndex::from_set(&value["set"]);
    let mut known_host_units = Map::new();
    if let Some(hosts) = value["hosts"].as_object() {
        for (doc_key, host) in hosts {
            let name = host_name(doc_key).to_owned();
            known_host_units.insert(name, object_keys(&host["units"]));
        }
    }
    let restart_hosts = object_keys(&value["restarts"]);

    let mut kept_hosts = Set::new();
    let mut matched_units = Set::new();
    if let Some(hosts) = value["hosts"].as_object_mut() {
        hosts.retain(|doc_key, host_val| {
            let host = host_name(doc_key);
            if filter.host.as_deref().is_some_and(|w| w != host) {
                return false;
            }
            if let Some(units) = host_val["units"].as_object_mut() {
                units.retain(|unit, rec| {
                    if filter.unit.as_deref().is_some_and(|w| w != unit) {
                        return false;
                    }
                    !filter.waiting || index.unit_waiting(host, unit, rec)
                });
            }
            let units_map = host_val["units"].as_object();
            let has_units = units_map.is_some_and(|u| !u.is_empty());
            let keep = if let Some(want) = filter.unit.as_deref() {
                has_units
                    || index.has_flight(host, want)
                    || index.ended.get(host).is_some_and(|u| u == want)
                    || index.has_pending_end(host, want)
            } else if filter.waiting {
                has_units
                    || !host_val["blocked"].is_null()
                    || has_unfinished_host_restart(host_val)
                    || restart_hosts.contains(host)
                    || index.host_active(host)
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
        restarts.retain(|host, _| match (&filter.host, &filter.unit) {
            (Some(want_host), Some(_)) => host == want_host && kept_hosts.contains(host),
            (Some(want_host), None) => host == want_host,
            (None, Some(_)) => kept_hosts.contains(host),
            (None, None) => true,
        });
    }
    let kept_restart_hosts = object_keys(&value["restarts"]);

    let Some(set) = value["set"].as_object_mut() else {
        return;
    };
    let host_ok = |h: &str| filter.host.as_deref().is_none_or(|w| w == h);
    let unit_ok = |u: &str| filter.unit.as_deref().is_none_or(|w| w == u);

    if let Some(flight) = set.get_mut("flight")
        && let Some((h, u)) = flight_target(flight)
    {
        if host_ok(&h) && unit_ok(&u) {
            matched_units.insert(u);
        } else {
            *flight = Value::Null;
        }
    }
    if let Some(ended) = set.get_mut("ended").and_then(Value::as_object_mut) {
        ended.retain(|host, flight| {
            let Some((_, unit)) = flight_target(flight) else {
                return false;
            };
            let keep = host_ok(host) && unit_ok(&unit);
            if keep {
                matched_units.insert(unit);
            }
            keep
        });
    }
    if let Some(ends) = set.get_mut("ends").and_then(Value::as_object_mut) {
        ends.retain(|_, end| {
            let Some(host) = end["host"].as_str() else {
                return false;
            };
            let Some(unit) = end["unit"].as_str() else {
                return false;
            };
            let pending = !filter.waiting || end["state"] == "pending";
            let keep = host_ok(host) && unit_ok(unit) && pending;
            if keep {
                matched_units.insert(unit.to_owned());
            }
            keep
        });
    }
    if let Some(asks) = set.get_mut("asks").and_then(Value::as_object_mut) {
        asks.retain(|_, roll| {
            let Some(unit) = roll["unit"].as_str() else {
                return false;
            };
            if !unit_ok(unit) {
                return false;
            }
            let keep = match roll["signed"]["order"]["host"].as_str() {
                Some(host) => host_ok(host),
                None => match filter.host.as_deref() {
                    Some(want_host) => host_has_unit(&known_host_units, want_host, unit),
                    None => true,
                },
            };
            if keep {
                matched_units.insert(unit.to_owned());
            }
            keep
        });
    }

    if filter.host.is_none() {
        for units in [&index.stalled, &index.cancelled, &index.waiting_units] {
            for unit in units {
                if unit_ok(unit) {
                    matched_units.insert(unit.clone());
                }
            }
        }
        if let Some(unit) = &filter.unit
            && !filter.waiting
        {
            matched_units.insert(unit.clone());
        }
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
    ] {
        if let Some(map) = set.get_mut(key).and_then(Value::as_object_mut) {
            map.retain(|unit, _| matched_units.contains(unit));
        }
    }
    if let Some(waiting) = set.get_mut("waiting").and_then(Value::as_object_mut) {
        let keep_unmapped = filter.host.is_none() && filter.unit.is_none();
        waiting.retain(|id, _| match index.id_unit.get(id) {
            Some(unit) => matched_units.contains(unit),
            None => keep_unmapped,
        });
    }
    for key in ["builds", "unbuilt"] {
        if let Some(map) = set.get_mut(key).and_then(Value::as_object_mut) {
            map.retain(|_, art| {
                let unit = art["unit"].as_str();
                unit.is_some_and(|u| matched_units.contains(u))
            });
        }
    }
    for key in ["runs", "verdicts"] {
        if let Some(map) = set.get_mut(key).and_then(Value::as_object_mut) {
            map.retain(|id, _| {
                let unit = index.id_unit.get(id);
                unit.is_some_and(|u| matched_units.contains(u))
            });
        }
    }
    if let Some(closed) = set.get_mut("closed").and_then(Value::as_array_mut) {
        if filter.waiting {
            closed.clear();
        } else {
            closed.retain(|item| {
                let unit = item["unit"].as_str();
                unit.is_some_and(|u| matched_units.contains(u))
            });
        }
    }

    let host_in_scope = |h: &str| match filter.host.as_deref() {
        Some(want) => h == want,
        None => kept_hosts.contains(h) || kept_restart_hosts.contains(h),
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
    let mut widths: Vec<usize> = headers.iter().map(|h| h.chars().count()).collect();
    for row in rows {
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
    for row in rows {
        let cells: Vec<&str> = row.iter().map(String::as_str).collect();
        write_row(&mut out, &cells);
    }
    out
}

fn ask_detail(set: &Value, unit: &str, roll: &Value) -> String {
    if let Some(why) = set["stalled"][unit].as_str().filter(|s| !s.is_empty()) {
        return why.to_owned();
    }
    if let Some(awaits) = roll["awaits"].as_str().filter(|s| !s.is_empty()) {
        return format!("awaiting {awaits}");
    }
    if let Some(since) = roll["since"].as_str().filter(|s| !s.is_empty()) {
        return format!("since {since}");
    }
    "-".into()
}

fn flight_rows(set: &Value, index: &SetIndex) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    if let Some((host, unit)) = flight_target(&set["flight"]) {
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
        rows.push(row6("active", id, &host, &unit, &ver, &detail));
    }
    if let Some(ended) = set["ended"].as_object() {
        for (host, flight) in ended {
            let Some((_, unit)) = flight_target(flight) else {
                continue;
            };
            let order = &flight["signed"]["order"];
            let id = order["id"].as_str().unwrap_or("-");
            let ver = short_ver(order["version"].as_str());
            rows.push(row6("ended", id, host, &unit, &ver, "awaiting host"));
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
            let detail = ask_detail(set, unit, roll);
            rows.push(row6(kind, id, host, unit, &ver, &detail));
        }
    }
    if let Some(waiting) = set["waiting"].as_object() {
        for (id, cause) in waiting {
            let unit = index.id_unit.get(id).map_or("-", String::as_str);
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

fn unit_rows(value: &Value, index: &SetIndex) -> Vec<Vec<String>> {
    let set = &value["set"];
    let mut rows = Vec::new();
    let mut shown = Set::new();
    if let Some(hosts) = value["hosts"].as_object() {
        for (doc_key, host_val) in hosts {
            let host = host_name(doc_key);
            let Some(units) = host_val["units"].as_object() else {
                continue;
            };
            for (unit, rec) in units {
                shown.insert(unit.clone());
                let installed = short_ver(rec["installed"].as_str());
                let prior = short_ver(rec["prior"].as_str());
                let state = rec["state"].as_str().unwrap_or("-");
                let mut reasons = Vec::new();
                if let Some(reason) = rec["reason"].as_str().filter(|s| !s.is_empty()) {
                    reasons.push(reason.to_owned());
                }
                if let Some(work) = rec["work"].as_str().filter(|s| !s.is_empty()) {
                    reasons.push(format!("work {}", short_ver(Some(work))));
                }
                if let Some(want) = index.wanted.get(unit)
                    && rec["installed"].as_str() != Some(want.as_str())
                {
                    reasons.push(format!("wanted {}", short_ver(Some(want))));
                }
                let stalled = set["stalled"][unit].as_str();
                if let Some(why) = stalled.filter(|s| !s.is_empty()) {
                    reasons.push(why.to_owned());
                }
                let cancelled = set["cancelled"][unit]["reason"].as_str();
                if let Some(why) = cancelled.filter(|s| !s.is_empty()) {
                    reasons.push(format!("cancelled: {why}"));
                }
                if let Some(waiting) = set["waiting"].as_object() {
                    for (id, cause) in waiting {
                        if index.id_unit.get(id).map(String::as_str) != Some(unit.as_str()) {
                            continue;
                        }
                        if cause.as_str() == Some(id.as_str()) {
                            reasons.push(format!("held {id} (still in force)"));
                        } else if let Some(cause) = cause.as_str() {
                            reasons.push(format!("waiting on {cause}"));
                        }
                    }
                }
                let reason = if reasons.is_empty() {
                    "-".into()
                } else {
                    reasons.join("; ")
                };
                rows.push(row6(host, unit, &installed, &prior, state, &reason));
            }
        }
    }
    if let Some(stalled) = set["stalled"].as_object() {
        for (unit, why) in stalled {
            if shown.contains(unit) {
                continue;
            }
            let Some(why) = why.as_str().filter(|s| !s.is_empty()) else {
                continue;
            };
            let mut reasons = Vec::new();
            if let Some(want) = index.wanted.get(unit) {
                reasons.push(format!("wanted {}", short_ver(Some(want))));
            }
            reasons.push(why.to_owned());
            let detail = reasons.join("; ");
            rows.push(row6("-", unit, "-", "-", "stalled", &detail));
        }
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
                let hold = cmd
                    .strip_prefix("hgl-ai hold clear ")
                    .and_then(|rest| rest.split_whitespace().next());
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

pub fn render(value: &Value) -> String {
    let set = &value["set"];
    let index = SetIndex::from_set(set);
    let mut sections = Vec::new();

    let mut alerts = Vec::new();
    if let Some(why) = set["blocked"].as_str().filter(|s| !s.is_empty()) {
        alerts.push(format!("Blocked: {why}"));
    }
    if let Some(hosts) = value["hosts"].as_object() {
        for (doc_key, host_val) in hosts {
            if let Some(why) = host_val["blocked"].as_str().filter(|s| !s.is_empty()) {
                alerts.push(format!("Host {} blocked: {why}", host_name(doc_key)));
            }
        }
    }
    for host in &index.missing {
        alerts.push(format!("Host {host}: missing-round"));
    }
    if !alerts.is_empty() {
        sections.push(alerts.join("\n"));
    }

    let flights = flight_rows(set, &index);
    if flights.is_empty() {
        sections.push("Flights: none".into());
    } else {
        let table = format_table(FLIGHT_HEADERS, &flights);
        sections.push(format!("Flights:\n{}", table.trim_end()));
    }

    let units = unit_rows(value, &index);
    if units.is_empty() {
        sections.push("Units: none".into());
    } else {
        let table = format_table(UNIT_HEADERS, &units);
        sections.push(format!("Units:\n{}", table.trim_end()));
    }

    if let Some(ways) = set["ways"].as_object() {
        let mut way_rows = Vec::new();
        for (unit, cmd) in ways {
            if let Some(cmd) = cmd.as_str().filter(|s| !s.is_empty()) {
                way_rows.push(vec![unit.clone(), cmd.to_owned()]);
            }
        }
        if !way_rows.is_empty() {
            let table = format_table(WAY_HEADERS, &way_rows);
            sections.push(format!("Ways:\n{}", table.trim_end()));
        }
    }

    let restarts = restart_rows(value);
    if restarts.is_empty() {
        sections.push("Restarts: none".into());
    } else {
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
    const NONE_TEXT: &str = "Flights: none\nUnits: none\nRestarts: none\n";

    fn unit_rec(installed: &str, prior: &str, state: &str, work: Option<&str>) -> Value {
        json!({
            "installed": installed,
            "last_round": "20261225T000000Z",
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

    fn words(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| (*s).to_owned()).collect()
    }

    fn keys(v: &Value) -> Vec<&str> {
        v.as_object().unwrap().keys().map(String::as_str).collect()
    }

    async fn put_doc(client: &MemoryClient, key: &str, val: Value) {
        client.doc_create(key, val).await.unwrap();
    }

    async fn status(client: &MemoryClient, flags: &[&str]) -> Value {
        let mut args = vec!["deploy", "status"];
        args.extend_from_slice(flags);
        command(client, &words(&args)).await.unwrap()
    }

    async fn seed_sample(hub: &MemoryHub) {
        let deploy = hub.connect("deploy");
        let rules = hub.connect("rules");
        let set = json!({
            "units": {
                "builder": {"version": V_A, "builds": {}, "runs": {}},
                "deploy": {"version": V_2, "builds": {}, "runs": {}},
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
            "runs": {},
            "verdicts": {},
            "waiting": {B_OLD: B_NEW},
            "flight": {
                "signed": {
                    "order": {
                        "id": "f1",
                        "unit": "deploy",
                        "host": "host-a",
                        "version": V_2,
                        "prior": V_1,
                        "build": B_DEPLOY
                    },
                    "signer": "U1",
                    "signature": "00"
                },
                "prior_build": "20261224-000000-000001",
                "platform": "linux-x86_64",
                "without": [],
                "force": null,
                "request": null
            },
            "asks": {
                "ask-1": {
                    "unit": "tester",
                    "version": V_4,
                    "prior": null,
                    "signed": null,
                    "force": null,
                    "builds": {},
                    "since": "20261225T000000Z"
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
            "ways": {"tester": format!("hgl-ai deploy recover {B_OLD} --reason TEXT")},
            "ended": {},
            "ends": {},
            "up": {
                "host-a": {"builder": {}, "deploy": {}, "tester": {}},
                "host-b": {"bridge": {}, "builder": {}}
            },
            "drains": {"host-b": {}},
            "health": {"active": {"host-a": [], "host-b": []}, "missing": []}
        });
        put_doc(&deploy, SET, set).await;

        let host_a = json!({
            "running_version": "0.1.0",
            "updated_at": "20261225T000000Z",
            "active": {},
            "blocked": null,
            "platform": "linux-x86_64",
            "units": {
                "builder": unit_rec(V_A, V_0, "idle", None),
                "deploy": unit_rec(V_1, V_0, "installing", Some(V_2)),
                "tester": unit_rec(V_3, V_2, "idle", None)
            },
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-a", host_a).await;

        let host_b = json!({
            "running_version": "0.1.0",
            "updated_at": "20261225T000000Z",
            "active": {},
            "blocked": null,
            "platform": "macos-arm64",
            "units": {
                "bridge": unit_rec(V_B, V_A, "idle", None),
                "builder": unit_rec(V_A, V_0, "idle", None)
            },
            "restarts": {"7": {"Waiting": "20261225T000000Z"}}
        });
        put_doc(&deploy, "doc.deploy.host.host-b", host_b).await;

        let hold_b = json!({
            "id": 7,
            "host": "host-b",
            "restart": true,
            "reason": "kernel",
            "by": "deploy",
            "at": "20261225T000000Z"
        });
        let hold_c = json!({
            "id": 8,
            "host": "host-c",
            "restart": true,
            "reason": "offline",
            "by": "deploy",
            "at": "20261225T000000Z"
        });
        let doc = json!({"dispatch_hold": {"next": 9, "holds": [hold_b, hold_c]}});
        put_doc(&rules, RULES, doc).await;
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
            }
        );
        let b = StatusFilter::parse(&["--host=host-a", "--unit=seat-claude", "--waiting"]);
        assert_eq!(
            b.unwrap(),
            StatusFilter {
                host: Some("host-a".into()),
                unit: Some("seat-claude".into()),
                waiting: true,
            }
        );
        let c = StatusFilter::parse(&["--waiting", "--unit", "deploy", "--host", "host-1"]);
        assert_eq!(
            c.unwrap(),
            StatusFilter {
                host: Some("host-1".into()),
                unit: Some("deploy".into()),
                waiting: true,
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
            vec!["--unknown"],
            vec!["-h"],
            vec!["extra"],
            vec!["--host"],
            vec!["--unit"],
            vec!["--host", "--waiting"],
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
    async fn unfiltered_status_preserves_json_and_renders_concise_table() {
        let (hub, _) = MemoryHub::scripted();
        seed_sample(&hub).await;
        let client = hub.connect("operator");

        let value = status(&client, &[]).await;
        assert!(value["set"].is_object());
        assert_eq!(keys(&value["hosts"]).len(), 2);
        assert_eq!(keys(&value["restarts"]).len(), 2);
        assert_eq!(value["set"]["flight"]["signed"]["order"]["id"], "f1");
        assert_eq!(value["set"]["waiting"][B_OLD], B_NEW);

        let text = render(&value);
        assert!(text.contains("Flights:\n"), "{text}");
        assert!(text.contains("active"), "{text}");
        assert!(text.contains("f1"), "{text}");
        assert!(text.contains("ask-1"), "{text}");
        assert!(text.contains(B_OLD), "{text}");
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
        assert_eq!(keys(&a["set"]["waiting"]), vec![B_OLD]);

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
    async fn filter_by_unit_narrows_hosts_units_and_set() {
        let (hub, _) = MemoryHub::scripted();
        seed_sample(&hub).await;
        let client = hub.connect("operator");

        let tester = status(&client, &["--unit", "tester"]).await;
        assert_eq!(keys(&tester["hosts"]), vec!["doc.deploy.host.host-a"]);
        let a_units = keys(&tester["hosts"]["doc.deploy.host.host-a"]["units"]);
        assert_eq!(a_units, vec!["tester"]);
        assert!(tester["set"]["flight"].is_null());
        assert_eq!(keys(&tester["set"]["asks"]), vec!["ask-1"]);
        assert_eq!(keys(&tester["set"]["stalled"]), vec!["tester"]);
        assert_eq!(keys(&tester["set"]["waiting"]), vec![B_OLD]);
        assert!(keys(&tester["restarts"]).is_empty());

        let deploy_only = status(&client, &["--unit", "deploy"]).await;
        assert_eq!(deploy_only["set"]["flight"]["signed"]["order"]["id"], "f1");
        assert!(keys(&deploy_only["set"]["asks"]).is_empty());
        assert!(keys(&deploy_only["set"]["waiting"]).is_empty());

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
        let a_units = keys(&waiting["hosts"]["doc.deploy.host.host-a"]["units"]);
        assert_eq!(a_units, vec!["deploy", "tester"]);
        // host-b has only settled units, kept in hosts because it has a pending restart.
        assert!(keys(&waiting["hosts"]["doc.deploy.host.host-b"]["units"]).is_empty());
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
    async fn combined_filters_compose_correctly() {
        let (hub, _) = MemoryHub::scripted();
        seed_sample(&hub).await;
        let client = hub.connect("operator");

        let flags = ["--host", "host-a", "--unit", "tester", "--waiting"];
        let hit = status(&client, &flags).await;
        assert_eq!(keys(&hit["hosts"]), vec!["doc.deploy.host.host-a"]);
        assert_eq!(
            keys(&hit["hosts"]["doc.deploy.host.host-a"]["units"]),
            vec!["tester"]
        );
        assert!(hit["set"]["flight"].is_null());
        assert_eq!(keys(&hit["set"]["asks"]), vec!["ask-1"]);
        assert_eq!(keys(&hit["set"]["waiting"]), vec![B_OLD]);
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
    }

    #[tokio::test(start_paused = true)]
    async fn status_handles_missing_set_document() {
        let (hub, _) = MemoryHub::scripted();
        let deploy = hub.connect("deploy");
        let host = json!({
            "running_version": "0.1.0",
            "updated_at": "20261225T000000Z",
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
                parse_args(&ctx.args[2..])?;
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

        let combos: &[&[&str]] = &[
            &[],
            &["--host", "host-a"],
            &["--unit", "tester"],
            &["--waiting"],
            &["--host", "host-a", "--unit", "tester", "--waiting"],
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
        ];
        for bad in bad_cases {
            let (code, out, err) = invoke(&cli, bad);
            assert_eq!(code, EXIT_USAGE, "{bad:?}");
            assert!(out.is_empty(), "{bad:?}: {out}");
            assert!(err.contains(USAGE), "{bad:?}: {err}");
        }
    }
}
