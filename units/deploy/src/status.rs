//! Filtering and human-readable display for `hgl-ai deploy status`.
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

#[derive(Clone)]
struct FlightInfo {
    id: String,
    host: String,
    unit: String,
    version: String,
    build: String,
    platform: String,
    forced: bool,
    request: Option<String>,
}

fn flight_info(flight: &Value) -> Option<FlightInfo> {
    let order = &flight["signed"]["order"];
    let host = order["host"].as_str()?;
    let unit = order["unit"].as_str()?;
    Some(FlightInfo {
        id: order["id"].as_str().unwrap_or_default().to_owned(),
        host: host.to_owned(),
        unit: unit.to_owned(),
        version: order["version"].as_str().unwrap_or_default().to_owned(),
        build: order["build"].as_str().unwrap_or_default().to_owned(),
        platform: flight["platform"].as_str().unwrap_or_default().to_owned(),
        forced: !flight["force"].is_null(),
        request: flight["request"].as_str().map(str::to_owned),
    })
}

struct AskInfo {
    id: String,
    unit: String,
    version: String,
    forced: bool,
    put_back: u64,
    builds: Map<String, String>,
    signed_host: Option<String>,
    signed_build: Option<String>,
}

fn ask_info(id: &str, roll: &Value) -> Option<AskInfo> {
    let unit = roll["unit"].as_str()?.to_owned();
    let version = roll["version"].as_str().unwrap_or_default().to_owned();
    let forced = !roll["force"].is_null();
    let put_back = roll["put_back"].as_u64().unwrap_or(0);
    let mut builds = Map::new();
    if let Some(map) = roll["builds"].as_object() {
        for (plat, bid) in map {
            if let Some(bid) = bid.as_str() {
                builds.insert(plat.clone(), bid.to_owned());
            }
        }
    }
    let order = &roll["signed"]["order"];
    let signed_host = order["host"].as_str().map(str::to_owned);
    let signed_build = order["build"].as_str().map(str::to_owned);
    Some(AskInfo {
        id: id.to_owned(),
        unit,
        version,
        forced,
        put_back,
        builds,
        signed_host,
        signed_build,
    })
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

fn object_keys(v: &Value) -> Set<String> {
    let Some(map) = v.as_object() else {
        return Set::new();
    };
    map.keys().cloned().collect()
}

#[derive(Default)]
struct IdMeta {
    unit: Map<String, String>,
    platform: Map<String, String>,
    build: Map<String, String>,
    version: Map<String, String>,
}

fn copy_meta(meta: &mut IdMeta, src: &str, dst: &str) -> bool {
    let mut changed = false;
    for map in [
        &mut meta.unit,
        &mut meta.platform,
        &mut meta.build,
        &mut meta.version,
    ] {
        if !map.contains_key(dst)
            && let Some(val) = map.get(src).cloned()
        {
            map.insert(dst.to_owned(), val);
            changed = true;
        }
    }
    changed
}

fn insert_if_absent(map: &mut Map<String, String>, k: &str, v: &str) {
    if !map.contains_key(k) {
        map.insert(k.to_owned(), v.to_owned());
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SignedStall {
    Single {
        ask_id: String,
        host: String,
        version: String,
    },
    Ambiguous(Set<String>),
}

impl SignedStall {
    fn sole_host(&self) -> Option<&str> {
        match self {
            Self::Single { host, .. } => Some(host.as_str()),
            Self::Ambiguous(hosts) if hosts.len() == 1 => hosts.iter().next().map(String::as_str),
            Self::Ambiguous(_) => None,
        }
    }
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

fn unit_rec_left(rec: &Value) -> bool {
    rec["state"].as_str() == Some("idle")
        && rec["pending"].is_null()
        && rec["installed"].is_null()
        && rec["build"].as_str().unwrap_or_default().is_empty()
        && !unit_rec_unreadable(rec)
}

fn unit_state_stalled(rec: &Value) -> bool {
    unit_rec_unreadable(rec)
        || !matches!(
            rec["state"].as_str(),
            Some("idle" | "building" | "checking" | "installing" | "verifying")
        )
}

fn unit_pending_fault(rec: &Value) -> bool {
    if rec["pending"].is_null() {
        return false;
    }
    rec["refused_pins"].as_u64().unwrap_or(0) > 0
        || !rec["rollback"].is_null()
        || rec["reason"].as_str().is_some_and(|s| !s.is_empty())
}

fn restart_hold_id(cmd: &str) -> Option<&str> {
    cmd.strip_prefix("hgl-ai hold clear ")
        .and_then(|rest| rest.split_whitespace().next())
}

fn host_stalled_restart_ids(
    host: &str,
    host_val: &Value,
    raw_restarts: &Value,
    index: &SetIndex,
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
    if index.host_is_missing(host) {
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

fn target_has_failure(
    rec: &Value,
    selected_build: Option<&str>,
    target_version: Option<&str>,
) -> bool {
    if let Some(want_build) = selected_build {
        if rec["failed_builds"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(want_build)))
        {
            return true;
        }
        let rb = &rec["rollback"];
        return !rb.is_null() && rb["build"].as_str() == Some(want_build);
    }
    if let Some(want_ver) = target_version {
        if rec["failed"]
            .as_object()
            .is_some_and(|m| m.contains_key(want_ver))
        {
            return true;
        }
        let rb = &rec["rollback"];
        if !rb.is_null() && rb["version"].as_str() == Some(want_ver) {
            return true;
        }
    }
    false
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

struct HostMeta {
    platform: String,
    unreadable: bool,
    blocked: bool,
    stalled_restarts: Set<String>,
    units: Map<String, Value>,
}

type KnownHosts = Map<String, HostMeta>;

fn collect_known_hosts(hosts_val: &Value, raw_restarts: &Value, index: &SetIndex) -> KnownHosts {
    let mut known = Map::new();
    if let Some(hosts) = hosts_val.as_object() {
        for (doc_key, host_val) in hosts {
            let name = host_name(doc_key).to_owned();
            let platform = host_val["platform"].as_str().unwrap_or_default().to_owned();
            let unreadable = host_doc_unreadable(host_val);
            let blocked = host_val["blocked"].as_str().is_some_and(|s| !s.is_empty());
            let stalled_restarts = host_stalled_restart_ids(&name, host_val, raw_restarts, index);
            let mut units = Map::new();
            if let Some(map) = host_val["units"].as_object() {
                for (u, rec) in map {
                    units.insert(u.clone(), rec.clone());
                }
            }
            known.insert(
                name,
                HostMeta {
                    platform,
                    unreadable,
                    blocked,
                    stalled_restarts,
                    units,
                },
            );
        }
    }
    known
}

fn resolve_signed_stall(asks: &[AskInfo], unit: &str, ver: &str) -> Option<SignedStall> {
    let mut matched = Vec::new();
    for ask in asks {
        if let Some(host) = &ask.signed_host
            && ask.unit == unit
            && ask.version == ver
        {
            matched.push((ask.id.as_str(), host.as_str()));
        }
    }
    match matched.as_slice() {
        [] => None,
        [(ask_id, host)] => Some(SignedStall::Single {
            ask_id: (*ask_id).to_owned(),
            host: (*host).to_owned(),
            version: ver.to_owned(),
        }),
        _ => {
            let hosts = matched.into_iter().map(|(_, h)| h.to_owned()).collect();
            Some(SignedStall::Ambiguous(hosts))
        }
    }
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
    // Not every reader of the status can read the rules.
    let rules = h.doc_get(RULES).await;
    let set = h.doc_get(SET).await?.map(|d| d.value);
    match rules {
        Ok(doc) => {
            let rules = doc.map(|d| d.value).unwrap_or_default();
            let restarts = ways::restarts(&rules, &hosts);
            Ok(json!({"set": set, "hosts": hosts, "restarts": restarts}))
        }
        Err(error) => Ok(json!({"set": set, "hosts": hosts, "restarts": null,
            "restarts_error": format!("cannot read {RULES}: {error}")})),
    }
}

pub async fn query(h: &dyn Hub, filter: &StatusFilter) -> Result<Value> {
    let mut value = fetch_raw(h, filter).await?;
    apply_filter(&mut value, filter);
    value["kits"] = kits::installed(h, &value["hosts"]).await;
    Ok(value)
}

struct RawContext {
    index: SetIndex,
    set_unreadable: bool,
    unreadable_hosts: Set<String>,
    show_stalled_faults: bool,
}

pub async fn query_done(h: &dyn Hub, filter: &StatusFilter) -> Result<Done> {
    let mut value = fetch_raw(h, filter).await?;
    let raw = RawContext {
        index: SetIndex::from_set(&value["set"]),
        set_unreadable: set_doc_unreadable(&value["set"]),
        unreadable_hosts: collect_unreadable_hosts(&value["hosts"]),
        show_stalled_faults: filter.stalled,
    };
    apply_filter(&mut value, filter);
    value["kits"] = kits::installed(h, &value["hosts"]).await;
    let text = render_with_context(&value, Some(&raw));
    Ok(Done::new(value, text))
}

struct SetIndex {
    wanted: Map<String, String>,
    release_builds: Map<String, (String, Map<String, String>)>,
    id_meta: IdMeta,
    ordinary_latest: Map<(String, String, String), String>,
    runs: Map<String, String>,
    retried: Set<String>,
    stalled: Map<String, String>,
    stalled_orders: Map<String, String>,
    stalled_signed: Map<String, SignedStall>,
    signed_release_hosts: Map<String, Set<String>>,
    cancelled: Map<String, (String, String)>,
    waiting_ids: Vec<(String, String)>,
    waiting_keys: Set<String>,
    flight: Option<FlightInfo>,
    blocked: Option<String>,
    ways: Map<String, String>,
    pin_orders: Map<String, FlightInfo>,
    ended: Map<String, FlightInfo>,
    pending_ends: Vec<(String, String)>,
    asks: Vec<AskInfo>,
    missing: Set<String>,
    health_active: Map<String, Set<String>>,
}

impl SetIndex {
    fn from_set(set: &Value) -> Self {
        let mut wanted = Map::new();
        let mut release_builds = Map::new();
        let mut id_meta = IdMeta::default();

        if let Some(units) = set["units"].as_object() {
            for (unit, entry) in units {
                let entry_ver = entry["version"].as_str().filter(|s| !s.is_empty());
                let mut builds = Map::new();
                if let Some(map) = entry["builds"].as_object() {
                    for (plat, bid) in map {
                        if let Some(bid) = bid.as_str() {
                            builds.insert(plat.clone(), bid.to_owned());
                            id_meta.unit.insert(bid.to_owned(), unit.clone());
                            id_meta.platform.insert(bid.to_owned(), plat.clone());
                            id_meta.build.insert(bid.to_owned(), bid.to_owned());
                            if let Some(v) = entry_ver {
                                id_meta.version.insert(bid.to_owned(), v.to_owned());
                            }
                        }
                    }
                }
                if let Some(map) = entry["runs"].as_object() {
                    for (plat, rid) in map {
                        if let Some(rid) = rid.as_str() {
                            id_meta.unit.insert(rid.to_owned(), unit.clone());
                            id_meta.platform.insert(rid.to_owned(), plat.clone());
                            if let Some(bid) = builds.get(plat) {
                                id_meta.build.insert(rid.to_owned(), bid.clone());
                            }
                            if let Some(v) = entry_ver {
                                id_meta.version.insert(rid.to_owned(), v.to_owned());
                            }
                        }
                    }
                }
                if let Some(version) = entry["version"].as_str() {
                    wanted.insert(unit.clone(), version.to_owned());
                    release_builds.insert(unit.clone(), (version.to_owned(), builds));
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
        // Mirror `Plan::latest_attempt` (`proof.rs:1110-1127`) for ordinary targets:
        // only `set["builds"]`, only complete builds (`without` empty), newest by `(seq, id)`.
        let mut ordinary_latest_rank: Map<(String, String, String), (u64, String)> = Map::new();
        for key in ["builds", "unbuilt"] {
            if let Some(builds) = set[key].as_object() {
                for (id, artifact) in builds {
                    if let Some(unit) = artifact["unit"].as_str() {
                        id_meta.unit.insert(id.clone(), unit.to_owned());
                    }
                    if let Some(plat) = artifact["platform"].as_str().filter(|s| !s.is_empty()) {
                        id_meta.platform.insert(id.clone(), plat.to_owned());
                    }
                    id_meta.build.insert(id.clone(), id.clone());
                    if let Some(ver) = artifact["version"].as_str().filter(|s| !s.is_empty()) {
                        id_meta.version.insert(id.clone(), ver.to_owned());
                    }
                    if key == "builds"
                        && artifact["without"].as_array().is_none_or(Vec::is_empty)
                        && let Some(unit) = artifact["unit"].as_str().filter(|s| !s.is_empty())
                        && let Some(ver) = artifact["version"].as_str().filter(|s| !s.is_empty())
                        && let Some(plat) = artifact["platform"].as_str().filter(|s| !s.is_empty())
                    {
                        let seq = artifact["seq"].as_u64().unwrap_or(0);
                        let map_key = (unit.to_owned(), ver.to_owned(), plat.to_owned());
                        let cand = (seq, id.clone());
                        match ordinary_latest_rank.get(&map_key) {
                            Some(prev) if *prev >= cand => {}
                            _ => {
                                ordinary_latest_rank.insert(map_key, cand);
                            }
                        }
                    }
                }
            }
        }
        let ordinary_latest: Map<(String, String, String), String> = ordinary_latest_rank
            .into_iter()
            .map(|(k, (_, id))| (k, id))
            .collect();

        let flight = flight_info(&set["flight"]);
        if let Some(f) = &flight
            && !f.build.is_empty()
        {
            insert_if_absent(&mut id_meta.unit, &f.build, &f.unit);
            if !f.platform.is_empty() {
                insert_if_absent(&mut id_meta.platform, &f.build, &f.platform);
            }
            insert_if_absent(&mut id_meta.build, &f.build, &f.build);
            if !f.version.is_empty() {
                insert_if_absent(&mut id_meta.version, &f.build, &f.version);
            }
        }

        let mut asks = Vec::new();
        if let Some(map) = set["asks"].as_object() {
            for (id, roll) in map {
                let Some(info) = ask_info(id, roll) else {
                    continue;
                };
                for (plat, bid) in &info.builds {
                    insert_if_absent(&mut id_meta.unit, bid, &info.unit);
                    insert_if_absent(&mut id_meta.platform, bid, plat);
                    insert_if_absent(&mut id_meta.build, bid, bid);
                    if !info.version.is_empty() {
                        insert_if_absent(&mut id_meta.version, bid, &info.version);
                    }
                }
                if let Some(bid) = &info.signed_build {
                    insert_if_absent(&mut id_meta.unit, bid, &info.unit);
                    insert_if_absent(&mut id_meta.build, bid, bid);
                    if !info.version.is_empty() {
                        insert_if_absent(&mut id_meta.version, bid, &info.version);
                    }
                }
                asks.push(info);
            }
        }

        // Propagate unit, platform, build, and version ownership across same-unit links only
        // (`runs`, `fences.displaced`, and `retried`), never across `waiting`
        // dependency edges which may span different units.
        loop {
            let mut changed = false;
            if let Some(runs) = set["runs"].as_object() {
                for (build_id, run_id) in runs {
                    let Some(run_id) = run_id.as_str() else {
                        continue;
                    };
                    changed |= copy_meta(&mut id_meta, build_id, run_id);
                }
            }
            if let Some(displaced) = set["fences"]["displaced"].as_object() {
                for (build_id, runs) in displaced {
                    let Some(list) = runs.as_array() else {
                        continue;
                    };
                    for run_id in list.iter().filter_map(Value::as_str) {
                        changed |= copy_meta(&mut id_meta, build_id, run_id);
                    }
                }
            }
            if let Some(retried) = set["retried"].as_object() {
                for (old_id, new_id) in retried {
                    let Some(new_id) = new_id.as_str() else {
                        continue;
                    };
                    changed |= copy_meta(&mut id_meta, old_id, new_id);
                    changed |= copy_meta(&mut id_meta, new_id, old_id);
                }
            }
            if !changed {
                break;
            }
        }

        let mut stalled = Map::new();
        if let Some(map) = set["stalled"].as_object() {
            for (unit, reason) in map {
                if let Some(why) = reason.as_str().filter(|s| !s.is_empty()) {
                    stalled.insert(unit.clone(), why.to_owned());
                }
            }
        }
        let mut stalled_orders = Map::new();
        let mut stalled_signed = Map::new();
        if let Some(orders) = set["stalled_orders"].as_object() {
            for (unit, ver) in orders {
                let ver = ver.as_str().unwrap_or_default();
                stalled_orders.insert(unit.clone(), ver.to_owned());
                if let Some(target) = resolve_signed_stall(&asks, unit, ver) {
                    stalled_signed.insert(unit.clone(), target);
                }
            }
        }

        // A release entry was populated for a signed order (`service.rs:602-603, 687-720`)
        // only when `set.units` holds that single unit and single platform build, and either
        // that signed order is the active flight (`service.rs:870-877`, even if its host report
        // later disappeared) or the round did not bail early before line 720 (`blocked` set
        // without `flight` or `stalled`).
        let mut signed_release_hosts = Map::new();
        let blocked = set["blocked"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if release_builds.len() == 1
            && let Some((unit, (ver, builds))) = release_builds.iter().next()
            && stalled_orders.get(unit) == Some(ver)
            && builds.len() == 1
            && let Some(build) = builds.values().next()
        {
            let active_signed = flight
                .as_ref()
                .filter(|f| f.unit == *unit && f.build == *build);
            let early_bail = blocked.is_some() && flight.is_none() && !stalled.contains_key(unit);
            if let Some(f) = active_signed {
                signed_release_hosts.insert(unit.clone(), Set::from([f.host.clone()]));
            } else if !early_bail {
                let mut target_hosts = Set::new();
                for ask in &asks {
                    if ask.unit == *unit
                        && ask.version == *ver
                        && ask.signed_build.as_deref() == Some(build.as_str())
                        && let Some(sh) = &ask.signed_host
                    {
                        target_hosts.insert(sh.clone());
                    }
                }
                if !target_hosts.is_empty() {
                    signed_release_hosts.insert(unit.clone(), target_hosts);
                }
            }
        }

        let mut cancelled = Map::new();
        if let Some(map) = set["cancelled"].as_object() {
            for (unit, entry) in map {
                let build = entry["build"].as_str().unwrap_or_default().to_owned();
                let reason = entry["reason"].as_str().unwrap_or_default().to_owned();
                cancelled.insert(unit.clone(), (build, reason));
            }
        }

        let mut runs = Map::new();
        if let Some(map) = set["runs"].as_object() {
            for (build_id, run_id) in map {
                if let Some(run_id) = run_id.as_str() {
                    runs.insert(build_id.clone(), run_id.to_owned());
                }
            }
        }

        let mut retried = Set::new();
        if let Some(map) = set["retried"].as_object() {
            for old_id in map.keys() {
                retried.insert(old_id.clone());
            }
        }

        let mut waiting_ids = Vec::new();
        let mut waiting_keys = Set::new();
        if let Some(map) = set["waiting"].as_object() {
            for (id, cause) in map {
                let cause = cause.as_str().unwrap_or_default().to_owned();
                waiting_keys.insert(id.clone());
                waiting_ids.push((id.clone(), cause));
            }
        }

        let mut ended = Map::new();
        if let Some(map) = set["ended"].as_object() {
            for (host, f) in map {
                if let Some(info) = flight_info(f) {
                    ended.insert(host.clone(), info);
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

        let mut ways = Map::new();
        if let Some(map) = set["ways"].as_object() {
            for (unit, cmd) in map {
                if let Some(cmd) = cmd.as_str().filter(|s| !s.is_empty()) {
                    ways.insert(unit.clone(), cmd.to_owned());
                }
            }
        }
        let pin_orders = flight
            .iter()
            .chain(ended.values())
            .filter(|f| set["pin_orders"][&f.unit] == f.id)
            .map(|f| (f.unit.clone(), f.clone()))
            .collect();

        let mut missing = Set::new();
        if let Some(arr) = set["health"]["missing"].as_array() {
            for host in arr.iter().filter_map(Value::as_str) {
                missing.insert(host.to_owned());
            }
        }

        let mut health_active = Map::new();
        if let Some(map) = set["health"]["active"].as_object() {
            for (host, conds) in map {
                let Some(arr) = conds.as_array() else {
                    continue;
                };
                let active_set: Set<String> = arr
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect();
                if !active_set.is_empty() {
                    health_active.insert(host.clone(), active_set);
                }
            }
        }

        Self {
            wanted,
            release_builds,
            id_meta,
            ordinary_latest,
            runs,
            retried,
            stalled,
            stalled_orders,
            stalled_signed,
            signed_release_hosts,
            cancelled,
            waiting_ids,
            waiting_keys,
            flight,
            blocked,
            ways,
            pin_orders,
            ended,
            pending_ends,
            asks,
            missing,
            health_active,
        }
    }

    /// True if `set.units[unit]` was populated for a signed-order round targeting
    /// another host than `host`.
    fn is_other_host_signed_release(&self, host: &str, unit: &str) -> bool {
        let Some(targets) = self.signed_release_hosts.get(unit) else {
            return false;
        };
        !targets.contains(host)
    }

    fn is_other_host_signed_id(&self, host: &str, id: &str) -> bool {
        let mut any_signed = false;
        let mut for_host = false;
        for ask in &self.asks {
            if let Some(sh) = &ask.signed_host
                && ask.signed_build.as_deref() == Some(id)
            {
                any_signed = true;
                if sh == host {
                    for_host = true;
                }
            }
        }
        any_signed && !for_host
    }

    fn expected_build_for(&self, host: &str, unit: &str, platform: &str) -> Option<&str> {
        let want = self.wanted.get(unit)?;
        let (ver, builds) = self.release_builds.get(unit)?;
        if ver != want || self.is_other_host_signed_release(host, unit) {
            return None;
        }
        let b = builds.get(platform)?;
        (!b.is_empty()).then_some(b.as_str())
    }

    fn ask_selected_build<'a>(
        &'a self,
        host: &str,
        platform: &str,
        ask: &'a AskInfo,
    ) -> Option<&'a str> {
        if let Some(sh) = &ask.signed_host {
            if sh != host {
                return None;
            }
            return ask.signed_build.as_deref().filter(|s| !s.is_empty());
        }
        let builds = if ask.forced {
            Some(&ask.builds)
        } else {
            if self.is_other_host_signed_release(host, &ask.unit) {
                return None;
            }
            let entry = self.release_builds.get(&ask.unit);
            entry.filter(|(v, _)| v == &ask.version).map(|(_, b)| b)
        };
        let b = builds.and_then(|m| m.get(platform))?;
        (!b.is_empty()).then_some(b.as_str())
    }

    fn candidate_builds_for<'a>(&'a self, host: &str, platform: &str, unit: &str) -> Vec<&'a str> {
        let mut out = Vec::new();
        for ask in &self.asks {
            if ask.unit != unit {
                continue;
            }
            if let Some(b) = self.ask_selected_build(host, platform, ask) {
                out.push(b);
            }
        }
        if let Some(b) = self.expected_build_for(host, unit, platform) {
            out.push(b);
        }
        out
    }

    fn host_needs_ordinary(&self, host: &str, platform: &str, unit: &str, rec: &Value) -> bool {
        let Some(want) = self.wanted.get(unit) else {
            return false;
        };
        if rec["installed"].as_str() != Some(want.as_str()) {
            return true;
        }
        if let Some(want_build) = self.expected_build_for(host, unit, platform) {
            return rec["build"].as_str() != Some(want_build);
        }
        false
    }

    fn host_needs_ask(&self, host: &str, platform: &str, rec: &Value, ask: &AskInfo) -> bool {
        if let Some(signed_host) = &ask.signed_host
            && signed_host != host
        {
            return false;
        }
        if rec["installed"].as_str() != Some(ask.version.as_str()) {
            return true;
        }
        match self.ask_selected_build(host, platform, ask) {
            Some(b) => rec["build"].as_str() != Some(b),
            None => true,
        }
    }

    fn host_needs_any_ask(&self, host: &str, platform: &str, unit: &str, rec: &Value) -> bool {
        for ask in &self.asks {
            if ask.unit == unit && self.host_needs_ask(host, platform, rec, ask) {
                return true;
            }
        }
        false
    }

    /// True only when matching release evidence proves this host completed the current rollout.
    fn host_proven_complete(&self, host: &str, platform: &str, unit: &str, rec: &Value) -> bool {
        let Some(want) = self.wanted.get(unit) else {
            return false;
        };
        if rec["installed"].as_str() != Some(want.as_str()) {
            return false;
        }
        let Some(want_build) = self.expected_build_for(host, unit, platform) else {
            return false;
        };
        if rec["build"].as_str() != Some(want_build) {
            return false;
        }
        !self.host_needs_any_ask(host, platform, unit, rec)
    }

    fn host_needs_rollout(&self, host: &str, platform: &str, unit: &str, rec: &Value) -> bool {
        self.host_needs_ordinary(host, platform, unit, rec)
            || self.host_needs_any_ask(host, platform, unit, rec)
    }

    fn waiting_for(&self, build: &str, tests: bool) -> bool {
        self.waiting_keys.contains(build)
            || (tests
                && self
                    .runs
                    .get(build)
                    .is_some_and(|run| self.waiting_keys.contains(run)))
    }

    fn host_ordinary_complete(&self, host: &str, platform: &str, unit: &str, rec: &Value) -> bool {
        let Some(want) = self.wanted.get(unit) else {
            return false;
        };
        if rec["installed"].as_str() != Some(want.as_str()) {
            return false;
        }
        let Some(want_build) = self.expected_build_for(host, unit, platform) else {
            return false;
        };
        if rec["build"].as_str() != Some(want_build) {
            return false;
        }
        !self.asks.iter().any(|ask| {
            !ask.forced
                && ask.signed_host.is_none()
                && ask.unit == unit
                && self.host_needs_ask(host, platform, rec, ask)
        })
    }

    fn host_has_stall(&self, host: &str, platform: &str, unit: &str, rec: &Value) -> bool {
        let Some(why) = self.stalled.get(unit) else {
            return false;
        };
        // The ended order can keep its host waiting while a peer rolls the same unit.
        if let Some(order) = self.pin_orders.get(unit)
            && *why == end::awaiting_agent(&order.host, unit, &order.id)
        {
            return order.host == host;
        }
        if let Some(signed) = self.stalled_signed.get(unit) {
            return signed.sole_host() == Some(host);
        }
        if let Some((_, cancel_why)) = self.cancelled.get(unit)
            && cancel_why == why
        {
            return self.host_has_cancelled(host, platform, unit, rec);
        }
        !self.host_proven_complete(host, platform, unit, rec)
    }

    fn host_has_unresolved_signed_stall(
        &self,
        host: &str,
        host_entry: Option<&HostMeta>,
        unit: &str,
    ) -> bool {
        if !self.stalled.contains_key(unit) {
            return false;
        }
        let Some(signed) = self.stalled_signed.get(unit) else {
            return false;
        };
        let host_targeted = match signed {
            SignedStall::Single { host: sh, .. } => sh == host,
            SignedStall::Ambiguous(hosts) => hosts.contains(host),
        };
        if !host_targeted {
            return false;
        }
        let stalled_ver = self.stalled_orders.get(unit);
        self.asks.iter().any(|ask| {
            ask.unit == unit
                && ask.signed_host.as_deref() == Some(host)
                && stalled_ver == Some(&ask.version)
                && match host_entry.and_then(|m| m.units.get(unit)) {
                    Some(rec) => {
                        let plat = host_entry.map_or("", |m| m.platform.as_str());
                        unit_rec_left(rec) || self.host_needs_ask(host, plat, rec, ask)
                    }
                    None => true,
                }
        })
    }

    fn host_has_cancelled(&self, host: &str, platform: &str, unit: &str, rec: &Value) -> bool {
        let Some((build, _)) = self.cancelled.get(unit) else {
            return false;
        };
        if !build.is_empty() && rec["build"].as_str() == Some(build.as_str()) {
            return false;
        }
        if self.host_proven_complete(host, platform, unit, rec) {
            return false;
        }
        if !build.is_empty() {
            if let Some(cp) = self.id_meta.platform.get(build)
                && !platform.is_empty()
                && cp != platform
            {
                return false;
            }
            let candidates = self.candidate_builds_for(host, platform, unit);
            if !candidates.is_empty() && !candidates.contains(&build.as_str()) {
                return false;
            }
        }
        true
    }

    fn host_has_waiting_id(
        &self,
        host: &str,
        platform: &str,
        unit: &str,
        rec: &Value,
        id: &str,
    ) -> bool {
        if self.id_meta.unit.get(id).map(String::as_str) != Some(unit) {
            return false;
        }
        if self.is_other_host_signed_id(host, id) {
            return false;
        }
        if let Some(ep) = self.id_meta.platform.get(id)
            && !platform.is_empty()
            && ep != platform
        {
            return false;
        }
        !self.host_proven_complete(host, platform, unit, rec)
    }

    fn waiting_id_matches_target(
        &self,
        id: &str,
        selected_build: Option<&str>,
        target_version: Option<&str>,
    ) -> bool {
        let id_build = self.id_meta.build.get(id).map(String::as_str);
        if let Some(want_build) = selected_build {
            return id == want_build || id_build == Some(want_build);
        }
        if let Some(want_ver) = target_version
            && let Some(id_ver) = self.id_meta.version.get(id).map(String::as_str)
        {
            return id_ver == want_ver;
        }
        true
    }

    fn latest_ordinary_build(&self, unit: &str, ver: &str, platform: &str) -> Option<&str> {
        if platform.is_empty() {
            return None;
        }
        self.ordinary_latest
            .get(&(unit.to_owned(), ver.to_owned(), platform.to_owned()))
            .map(String::as_str)
    }

    fn host_has_stalled_waiting_id(
        &self,
        host: &str,
        meta: &HostMeta,
        unit: &str,
        rec: &Value,
        id: &str,
        flight_stalled: bool,
    ) -> bool {
        let platform = meta.platform.as_str();
        if self.id_meta.unit.get(id).map(String::as_str) != Some(unit) {
            return false;
        }
        if let Some(ep) = self.id_meta.platform.get(id)
            && !platform.is_empty()
            && ep != platform
        {
            return false;
        }
        if self.host_proven_complete(host, platform, unit, rec) {
            return false;
        }
        if !flight_stalled
            && let Some(f) = &self.flight
            && f.host == host
            && f.unit == unit
        {
            if f.forced {
                return id == f.build;
            }
            return self.waiting_id_matches_target(id, Some(&f.build), Some(&f.version));
        }
        let want_ver = self.wanted.get(unit).map(String::as_str);
        let want_build = self.expected_build_for(host, unit, platform);
        let latest_ord = want_ver.and_then(|v| self.latest_ordinary_build(unit, v, platform));
        let eff_want_build = want_build.or(latest_ord);
        let superseded = self.host_has_healthy_forced_override(
            host,
            meta,
            unit,
            rec,
            flight_stalled,
            want_ver,
            want_build,
        );
        if !superseded && self.host_needs_ordinary(host, platform, unit, rec) {
            let matches_ordinary = match eff_want_build {
                Some(b) => self.waiting_id_matches_target(id, Some(b), want_ver),
                None => {
                    !self.is_other_host_signed_id(host, id)
                        && self.waiting_id_matches_target(id, None, want_ver)
                }
            };
            if matches_ordinary {
                return true;
            }
        }
        for ask in &self.asks {
            if ask.unit != unit || !self.host_needs_ask(host, platform, rec, ask) {
                continue;
            }
            let sel = self.ask_selected_build(host, platform, ask);
            if ask.forced {
                if sel.is_some_and(|b| id == b) {
                    return true;
                }
            } else if ask.signed_host.is_some() {
                if sel.is_some_and(|b| id == b || self.runs.get(b).map(String::as_str) == Some(id))
                {
                    return true;
                }
            } else if !self.host_has_healthy_forced_override(
                host,
                meta,
                unit,
                rec,
                flight_stalled,
                Some(&ask.version),
                sel,
            ) && self.waiting_id_matches_target(id, sel, Some(&ask.version))
            {
                return true;
            }
        }
        let ord_settled = want_ver.is_some_and(|v| rec["installed"].as_str() == Some(v))
            && eff_want_build.is_some_and(|b| rec["build"].as_str() == Some(b));
        !superseded
            && want_build.is_none()
            && !ord_settled
            && !self.host_ordinary_complete(host, platform, unit, rec)
            && match eff_want_build {
                Some(b) => self.waiting_id_matches_target(id, Some(b), want_ver),
                None => {
                    !self.is_other_host_signed_id(host, id)
                        && self.waiting_id_matches_target(id, None, want_ver)
                        && self.id_meta.build.get(id).map(String::as_str) != rec["build"].as_str()
                }
            }
    }

    fn has_flight(&self, host: &str, unit: &str) -> bool {
        let Some(f) = &self.flight else {
            return false;
        };
        f.host == host && f.unit == unit
    }

    fn flight_matches_ask(&self, host: &str, platform: &str, ask: &AskInfo) -> bool {
        let Some(f) = &self.flight else {
            return false;
        };
        if f.host != host || f.unit != ask.unit {
            return false;
        }
        if let Some(req) = f.request.as_deref() {
            return req == ask.id;
        }
        if f.version != ask.version {
            return false;
        }
        self.ask_selected_build(host, platform, ask)
            .is_none_or(|b| b == f.build)
    }

    fn has_ended(&self, host: &str, unit: &str) -> bool {
        self.ended.get(host).is_some_and(|f| f.unit == unit)
    }

    fn has_pending_end(&self, host: &str, unit: &str) -> bool {
        let ends = &self.pending_ends;
        ends.iter().any(|(h, u)| h == host && u == unit)
    }

    fn host_is_missing(&self, host: &str) -> bool {
        self.missing.contains(host)
            || self
                .health_active
                .get(host)
                .is_some_and(|conds| conds.iter().any(|c| c.starts_with("missing-round")))
    }

    fn host_is_health_behind(&self, host: &str) -> bool {
        self.health_active
            .get(host)
            .is_some_and(|conds| conds.iter().any(|c| c.starts_with("behind-")))
    }

    fn is_flight_way(&self, unit: &str, cmd: &str) -> bool {
        let Some(f) = &self.flight else {
            return false;
        };
        if let Some(order) = self.pin_orders.get(unit) {
            return f.unit == unit && f.id == order.id && f.host == order.host;
        }
        // Keep the original interpretation for sets without order metadata.
        f.unit == unit
            && ((!f.id.is_empty() && cmd.contains(&f.id))
                || cmd.starts_with("hgl-ai rules set pins."))
    }

    fn blocked_targets_flight(&self, f: &FlightInfo) -> bool {
        let Some(why) = self.blocked.as_deref() else {
            return false;
        };
        if why.starts_with("unreadable host reports for ") {
            return false;
        }
        why.contains(&f.host) || (!f.id.is_empty() && why.contains(&f.id))
    }

    fn flight_is_for_ask(&self, ask: &AskInfo) -> bool {
        self.flight
            .as_ref()
            .is_some_and(|f| f.request.as_deref() == Some(ask.id.as_str()))
    }

    fn override_any_build_held(&self, ask: &AskInfo) -> bool {
        ask.builds
            .values()
            .any(|b| self.retried.contains(b) || self.waiting_for(b, false))
    }

    fn override_is_stalled_on_host(
        &self,
        host: &str,
        meta: &HostMeta,
        rec: &Value,
        ask: &AskInfo,
        flight_stalled: bool,
    ) -> bool {
        if meta.blocked || self.host_is_missing(host) || unit_rec_unreadable(rec) {
            return true;
        }
        if flight_stalled && self.flight_matches_ask(host, &meta.platform, ask) {
            return true;
        }
        if !flight_stalled && self.flight_is_for_ask(ask) && self.has_flight(host, &ask.unit) {
            return false;
        }
        if self.override_any_build_held(ask) {
            return true;
        }
        if self.ask_has_cancelled(host, &meta.platform, rec, ask) {
            return true;
        }
        if ask.put_back > 0 && (flight_stalled || !self.flight_is_for_ask(ask)) {
            return true;
        }
        self.ask_selected_build(host, &meta.platform, ask)
            .is_some_and(|b| self.retried.contains(b) || self.waiting_for(b, false))
    }

    #[allow(clippy::too_many_arguments)]
    fn host_has_healthy_forced_override(
        &self,
        host: &str,
        meta: &HostMeta,
        unit: &str,
        rec: &Value,
        flight_stalled: bool,
        target_ver: Option<&str>,
        target_build: Option<&str>,
    ) -> bool {
        self.asks.iter().any(|ask| {
            ask.forced
                && ask.unit == unit
                && self.host_needs_ask(host, &meta.platform, rec, ask)
                && target_ver.is_none_or(|v| ask.version == v)
                && target_build
                    .is_none_or(|b| self.ask_selected_build(host, &meta.platform, ask) == Some(b))
                && !self.override_is_stalled_on_host(host, meta, rec, ask, flight_stalled)
        })
    }

    fn host_has_unresolved_failure(
        &self,
        host: &str,
        meta: &HostMeta,
        unit: &str,
        rec: &Value,
        flight_stalled: bool,
    ) -> bool {
        let platform = meta.platform.as_str();
        if rec["state"].as_str() != Some("idle") {
            return false;
        }
        if !flight_stalled && self.has_flight(host, unit) {
            return false;
        }
        if self.host_needs_ordinary(host, platform, unit, rec) {
            let want_ver = self.wanted.get(unit).map(String::as_str);
            let want_build = self.expected_build_for(host, unit, platform);
            if !self.host_has_healthy_forced_override(
                host,
                meta,
                unit,
                rec,
                flight_stalled,
                want_ver,
                want_build,
            ) {
                if target_has_failure(rec, want_build, want_ver) {
                    return true;
                }
                let old_rollback_reason = !rec["rollback"].is_null()
                    && want_build.is_some_and(|b| {
                        rec["rollback"]["build"]
                            .as_str()
                            .is_some_and(|rb| !rb.is_empty() && rb != b)
                    });
                if !old_rollback_reason && rec["reason"].as_str().is_some_and(|s| !s.is_empty()) {
                    return true;
                }
            }
        }
        for ask in &self.asks {
            if !ask.forced && ask.unit == unit && self.host_needs_ask(host, platform, rec, ask) {
                let sel = self.ask_selected_build(host, platform, ask);
                if !self.host_has_healthy_forced_override(
                    host,
                    meta,
                    unit,
                    rec,
                    flight_stalled,
                    Some(&ask.version),
                    sel,
                ) && target_has_failure(rec, sel, Some(&ask.version))
                {
                    return true;
                }
            }
        }
        false
    }

    fn flight_is_stalled(&self, hosts: &KnownHosts, filter_host: Option<&str>) -> bool {
        let Some(f) = &self.flight else {
            return false;
        };
        if self.host_is_missing(&f.host)
            || self.ended.contains_key(&f.host)
            || self.blocked_targets_flight(f)
        {
            return true;
        }
        if let Some(cmd) = self.ways.get(&f.unit)
            && self.is_flight_way(&f.unit, cmd)
        {
            return true;
        }
        let Some(meta) = hosts.get(&f.host) else {
            return filter_host.is_none_or(|w| w == f.host);
        };
        if meta.blocked {
            return true;
        }
        let Some(rec) = meta.units.get(&f.unit) else {
            return true;
        };
        unit_state_stalled(rec) || unit_pending_fault(rec)
    }

    fn host_active(&self, host: &str) -> bool {
        let in_flight = self.flight.as_ref().is_some_and(|f| f.host == host);
        let in_ends = self.pending_ends.iter().any(|(h, _)| h == host);
        in_flight || self.ended.contains_key(host) || in_ends || self.missing.contains(host)
    }

    fn unit_waiting(&self, host: &str, platform: &str, unit: &str, rec: &Value) -> bool {
        let active = rec["state"].as_str() != Some("idle") || !rec["work"].is_null();
        if active || !rec["pending"].is_null() {
            return true;
        }
        if self.has_flight(host, unit)
            || self.has_ended(host, unit)
            || self.has_pending_end(host, unit)
        {
            return true;
        }
        if self.host_needs_rollout(host, platform, unit, rec)
            || self.host_has_stall(host, platform, unit, rec)
            || self.host_has_cancelled(host, platform, unit, rec)
        {
            return true;
        }
        for (id, _) in &self.waiting_ids {
            if self.host_has_waiting_id(host, platform, unit, rec, id) {
                return true;
            }
        }
        false
    }

    fn unit_stalled(
        &self,
        host: &str,
        meta: &HostMeta,
        unit: &str,
        rec: &Value,
        flight_stalled: bool,
    ) -> bool {
        if unit_rec_left(rec) {
            return false;
        }
        if unit_state_stalled(rec) || unit_pending_fault(rec) {
            return true;
        }
        if (flight_stalled && self.has_flight(host, unit)) || self.has_ended(host, unit) {
            return true;
        }
        if self.host_has_unresolved_signed_stall(host, Some(meta), unit) {
            return true;
        }
        if self.asks.iter().any(|ask| {
            ask.forced
                && ask.unit == unit
                && self.host_needs_ask(host, &meta.platform, rec, ask)
                && self.override_is_stalled_on_host(host, meta, rec, ask, flight_stalled)
        }) {
            return true;
        }
        let want_ver = self.wanted.get(unit).map(String::as_str);
        let want_build = self.expected_build_for(host, unit, &meta.platform);
        let superseded = self.host_has_healthy_forced_override(
            host,
            meta,
            unit,
            rec,
            flight_stalled,
            want_ver,
            want_build,
        );
        if !superseded {
            let ordinary_stall = !self.stalled_signed.contains_key(unit)
                && !self.host_ordinary_complete(host, &meta.platform, unit, rec)
                && self.host_has_stall(host, &meta.platform, unit, rec);
            if ordinary_stall
                || self.host_has_cancelled(host, &meta.platform, unit, rec)
                || self.host_has_unresolved_failure(host, meta, unit, rec, flight_stalled)
            {
                return true;
            }
        }
        if self.host_is_health_behind(host)
            && meta.units.values().all(|r| r["work"].is_null())
            && want_ver.is_some_and(|want| rec["installed"].as_str() != Some(want))
        {
            return true;
        }
        for (id, _) in &self.waiting_ids {
            if self.host_has_stalled_waiting_id(host, meta, unit, rec, id, flight_stalled) {
                return true;
            }
        }
        false
    }

    fn ask_matches_non_signed_stall(
        &self,
        host: &str,
        platform: &str,
        rec: &Value,
        ask: &AskInfo,
    ) -> bool {
        if self.stalled_signed.contains_key(&ask.unit)
            || !self.host_has_stall(host, platform, &ask.unit, rec)
        {
            return false;
        }
        if let Some((c_build, c_why)) = self.cancelled.get(&ask.unit)
            && self.stalled.get(&ask.unit) == Some(c_why)
            && !c_build.is_empty()
        {
            return self
                .ask_selected_build(host, platform, ask)
                .is_none_or(|b| b == c_build);
        }
        self.wanted
            .get(&ask.unit)
            .is_none_or(|want| *want == ask.version)
    }

    fn ask_has_cancelled(&self, host: &str, platform: &str, rec: &Value, ask: &AskInfo) -> bool {
        if !self.host_has_cancelled(host, platform, &ask.unit, rec) {
            return false;
        }
        let Some((c_build, _)) = self.cancelled.get(&ask.unit) else {
            return false;
        };
        if c_build.is_empty() {
            return true;
        }
        self.ask_selected_build(host, platform, ask) == Some(c_build.as_str())
    }

    fn ask_stalled(
        &self,
        ask: &AskInfo,
        hosts: &KnownHosts,
        filter: &StatusFilter,
        flight_stalled: bool,
    ) -> bool {
        match &ask.signed_host {
            Some(host) => {
                if filter.host.as_deref().is_some_and(|w| w != host) {
                    return false;
                }
                if let Some(meta) = hosts.get(host)
                    && let Some(rec) = meta.units.get(&ask.unit)
                    && !unit_rec_left(rec)
                    && !self.host_needs_ask(host, &meta.platform, rec, ask)
                {
                    return false;
                }
                if self.stalled.contains_key(&ask.unit)
                    && let Some(signed) = self.stalled_signed.get(&ask.unit)
                {
                    let matches_signed = match signed {
                        SignedStall::Single {
                            ask_id,
                            host: sh,
                            version,
                        } => ask_id == &ask.id && sh == host && version == &ask.version,
                        SignedStall::Ambiguous(sh_set) => {
                            self.stalled_orders.get(&ask.unit) == Some(&ask.version)
                                && sh_set.contains(host)
                        }
                    };
                    if matches_signed {
                        return true;
                    }
                }
                if let Some(bid) = &ask.signed_build
                    && (self.retried.contains(bid) || self.waiting_for(bid, true))
                {
                    return true;
                }
                if self.host_is_missing(host) {
                    return true;
                }
                match hosts.get(host) {
                    None => true,
                    Some(meta) => {
                        if meta.blocked {
                            return true;
                        }
                        let Some(rec) = meta.units.get(&ask.unit) else {
                            return true;
                        };
                        if unit_rec_left(rec) || unit_rec_unreadable(rec) {
                            return true;
                        }
                        if flight_stalled && self.flight_matches_ask(host, &meta.platform, ask) {
                            return true;
                        }
                        if self.ask_has_cancelled(host, &meta.platform, rec, ask) {
                            return true;
                        }
                        let sel = self.ask_selected_build(host, &meta.platform, ask);
                        rec["state"].as_str() == Some("idle")
                            && target_has_failure(rec, sel, Some(&ask.version))
                    }
                }
            }
            None => {
                let host_ask_stalled = |host: &str, meta: &HostMeta, rec: &Value| {
                    if unit_rec_left(rec) || !self.host_needs_ask(host, &meta.platform, rec, ask) {
                        return false;
                    }
                    if ask.forced {
                        return self.override_is_stalled_on_host(
                            host,
                            meta,
                            rec,
                            ask,
                            flight_stalled,
                        );
                    }
                    if meta.blocked || self.host_is_missing(host) || unit_rec_unreadable(rec) {
                        return true;
                    }
                    if flight_stalled && self.flight_matches_ask(host, &meta.platform, ask) {
                        return true;
                    }
                    let sel = self.ask_selected_build(host, &meta.platform, ask);
                    if self.host_has_healthy_forced_override(
                        host,
                        meta,
                        &ask.unit,
                        rec,
                        flight_stalled,
                        Some(&ask.version),
                        sel,
                    ) {
                        return false;
                    }
                    if self.ask_matches_non_signed_stall(host, &meta.platform, rec, ask)
                        || self.ask_has_cancelled(host, &meta.platform, rec, ask)
                    {
                        return true;
                    }
                    if rec["state"].as_str() == Some("idle")
                        && (flight_stalled || !self.has_flight(host, &ask.unit))
                        && target_has_failure(rec, sel, Some(&ask.version))
                    {
                        return true;
                    }
                    for (id, _) in &self.waiting_ids {
                        if self.host_has_stalled_waiting_id(
                            host,
                            meta,
                            &ask.unit,
                            rec,
                            id,
                            flight_stalled,
                        ) && self.waiting_id_matches_target(id, sel, Some(&ask.version))
                        {
                            return true;
                        }
                    }
                    false
                };
                match filter.host.as_deref() {
                    Some(want_host) => match hosts.get(want_host) {
                        Some(meta) => meta
                            .units
                            .get(&ask.unit)
                            .is_some_and(|rec| host_ask_stalled(want_host, meta, rec)),
                        None => false,
                    },
                    None => {
                        let mut any_known_record = false;
                        for (host, meta) in hosts {
                            if let Some(rec) = meta.units.get(&ask.unit) {
                                any_known_record = true;
                                if !unit_rec_left(rec) && host_ask_stalled(host, meta, rec) {
                                    return true;
                                }
                            }
                        }
                        if any_known_record {
                            return false;
                        }
                        if ask.forced {
                            let cancelled_matches =
                                self.cancelled.get(&ask.unit).is_some_and(|(c_build, _)| {
                                    c_build.is_empty() || ask.builds.values().any(|b| b == c_build)
                                });
                            return (ask.put_back > 0
                                && (flight_stalled || !self.flight_is_for_ask(ask)))
                                || cancelled_matches
                                || self.override_any_build_held(ask);
                        }
                        let non_signed_stall = self.stalled.contains_key(&ask.unit)
                            && !self.stalled_signed.contains_key(&ask.unit)
                            && self.wanted.get(&ask.unit).is_none_or(|w| *w == ask.version);
                        let cancelled =
                            self.cancelled.get(&ask.unit).is_some_and(|(c_build, _)| {
                                c_build.is_empty()
                                    || self
                                        .id_meta
                                        .version
                                        .get(c_build)
                                        .is_none_or(|v| v == &ask.version)
                            });
                        let waiting = self.waiting_ids.iter().any(|(id, _)| {
                            self.id_meta.unit.get(id).map(String::as_str) == Some(ask.unit.as_str())
                                && self.waiting_id_matches_target(id, None, Some(&ask.version))
                        });
                        non_signed_stall || cancelled || waiting
                    }
                }
            }
        }
    }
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
    index: &SetIndex,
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
        && let Some(f) = &index.flight
        && f.host == host
        && unit_ok(&f.unit)
    {
        kept_orders.insert(f.id.clone());
    }
    if let Some(f) = index.ended.get(host)
        && unit_ok(&f.unit)
    {
        kept_orders.insert(f.id.clone());
    }
    if let Some(active) = host_val.get_mut("active").and_then(Value::as_object_mut) {
        active.retain(|id, _| kept_orders.contains(id));
    }
}

pub fn apply_filter(value: &mut Value, filter: &StatusFilter) {
    if filter.is_empty() {
        return;
    }
    let restart_hosts = object_keys(&value["restarts"]);
    let index = SetIndex::from_set(&value["set"]);
    let known_hosts = collect_known_hosts(&value["hosts"], &value["restarts"], &index);
    let flight_stalled = index.flight_is_stalled(&known_hosts, filter.host.as_deref());

    // Original host membership for `--unit`, before `--waiting`/`--stalled` drop settled units.
    let mut unit_member_hosts = Set::new();
    if let Some(want_unit) = filter.unit.as_deref() {
        for (host, meta) in &known_hosts {
            let has_unit = meta
                .units
                .get(want_unit)
                .is_some_and(|rec| !filter.stalled || !unit_rec_left(rec));
            let flight_member =
                (!filter.stalled || flight_stalled) && index.has_flight(host, want_unit);
            let end_member = !filter.stalled && index.has_pending_end(host, want_unit);
            if has_unit || flight_member || index.has_ended(host, want_unit) || end_member {
                unit_member_hosts.insert(host.clone());
            }
        }
    }

    let mut kept_hosts = Set::new();
    let mut matched_units = Set::new();
    if let Some(hosts) = value["hosts"].as_object_mut() {
        hosts.retain(|doc_key, host_val| {
            let host = host_name(doc_key);
            if filter.host.as_deref().is_some_and(|w| w != host) {
                return false;
            }
            let Some(meta) = known_hosts.get(host) else {
                return false;
            };
            if let Some(units) = host_val.get_mut("units").and_then(Value::as_object_mut) {
                units.retain(|unit, rec| {
                    if filter.unit.as_deref().is_some_and(|w| w != unit) {
                        return false;
                    }
                    if filter.stalled {
                        index.unit_stalled(host, meta, unit, rec, flight_stalled)
                    } else if filter.waiting {
                        index.unit_waiting(host, &meta.platform, unit, rec)
                    } else {
                        true
                    }
                });
            }
            filter_host_fields(host, host_val, &index, filter, flight_stalled);
            if filter.stalled
                && let Some(restarts) = host_val.get_mut("restarts").and_then(Value::as_object_mut)
            {
                restarts.retain(|id, _| meta.stalled_restarts.contains(id));
            }
            let units_map = host_val["units"].as_object();
            let has_units = units_map.is_some_and(|u| !u.is_empty());
            let has_restart = has_unfinished_host_restart(host_val) || restart_hosts.contains(host);
            let keep = if filter.stalled {
                let host_fault = meta.unreadable
                    || meta.blocked
                    || !meta.stalled_restarts.is_empty()
                    || index.host_is_missing(host);
                if let Some(want) = filter.unit.as_deref() {
                    let member = unit_member_hosts.contains(host);
                    let flight_keep = flight_stalled && index.has_flight(host, want);
                    has_units
                        || (member && host_fault)
                        || flight_keep
                        || index.has_ended(host, want)
                } else {
                    has_units
                        || host_fault
                        || (flight_stalled && index.flight.as_ref().is_some_and(|f| f.host == host))
                        || index.ended.contains_key(host)
                }
            } else if let Some(want) = filter.unit.as_deref() {
                let member = unit_member_hosts.contains(host);
                let restart_keep = filter.waiting && member && has_restart;
                has_units
                    || restart_keep
                    || index.has_flight(host, want)
                    || index.has_ended(host, want)
                    || index.has_pending_end(host, want)
            } else if filter.waiting {
                has_units
                    || !host_val["blocked"].is_null()
                    || has_restart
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
            if let Some(meta) = known_hosts.get(host) {
                if !kept_hosts.contains(host) || meta.stalled_restarts.is_empty() {
                    return false;
                }
                if let Some(list) = cmds.as_array_mut() {
                    list.retain(|v| {
                        v.as_str()
                            .and_then(restart_hold_id)
                            .is_some_and(|id| meta.stalled_restarts.contains(id))
                    });
                    return !list.is_empty();
                }
                return true;
            }
            index.host_is_missing(host)
        });
    }
    let kept_restart_hosts = object_keys(&value["restarts"]);

    let Some(set) = value["set"].as_object_mut() else {
        return;
    };
    let host_ok = |h: &str| filter.host.as_deref().is_none_or(|w| w == h);
    let unit_ok = |u: &str| filter.unit.as_deref().is_none_or(|w| w == u);

    let mut flight_excluded = false;
    let mut kept_flight_id = None;
    if let Some(flight) = set.get_mut("flight")
        && let Some(info) = flight_info(flight)
    {
        let keep_flight =
            host_ok(&info.host) && unit_ok(&info.unit) && (!filter.stalled || flight_stalled);
        if keep_flight {
            kept_flight_id = Some((info.id, info.host, info.unit.clone()));
            matched_units.insert(info.unit);
        } else {
            *flight = Value::Null;
            flight_excluded = true;
        }
    }
    if let Some(blocked) = set.get_mut("blocked") {
        if filter.stalled
            && let Some(why) = index.blocked.as_deref()
            && why.starts_with("unreadable host reports for ")
        {
            let kept_scope = filter.unit.is_some().then_some(&kept_hosts);
            match scope_unreadable_blocked(why, filter.host.as_deref(), kept_scope) {
                Some(scoped) => *blocked = json!(scoped),
                None => *blocked = Value::Null,
            }
        } else if flight_excluded {
            *blocked = Value::Null;
        }
    }

    if let Some(ended) = set.get_mut("ended").and_then(Value::as_object_mut) {
        ended.retain(|host, flight| {
            let Some(info) = flight_info(flight) else {
                return false;
            };
            let keep = host_ok(host) && unit_ok(&info.unit);
            if keep {
                matched_units.insert(info.unit);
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
            let pending = !(filter.waiting || filter.stalled) || end["state"] == "pending";
            let keep = if filter.stalled {
                let end_flight = end["flight"].as_str().unwrap_or_default();
                let matches_kept_flight = kept_flight_id.as_ref().is_some_and(|(fid, fh, fu)| {
                    !end_flight.is_empty() && fid == end_flight && fh == host && fu == unit
                });
                let matches_ended = index.ended.get(host).is_some_and(|f| {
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
        asks.retain(|id, roll| {
            let Some(ask) = ask_info(id, roll) else {
                if !filter.stalled {
                    return false;
                }
                let unit = roll["unit"].as_str();
                let u_ok = unit.map_or(filter.unit.is_none(), unit_ok);
                let h_ok = filter.host.as_deref().is_none_or(|h| {
                    unit.is_some_and(|u| {
                        known_hosts.get(h).is_some_and(|m| m.units.contains_key(u))
                    })
                });
                return u_ok && h_ok;
            };
            if !unit_ok(&ask.unit) {
                return false;
            }
            if filter.stalled && serde_json::from_value::<proof::Roll>(roll.clone()).is_err() {
                let h_ok = match &ask.signed_host {
                    Some(h) => host_ok(h),
                    None => filter.host.as_deref().is_none_or(|h| {
                        known_hosts
                            .get(h)
                            .is_some_and(|m| m.units.contains_key(&ask.unit))
                    }),
                };
                if h_ok {
                    matched_units.insert(ask.unit);
                }
                return h_ok;
            }
            let keep = if filter.stalled {
                index.ask_stalled(&ask, &known_hosts, filter, flight_stalled)
            } else {
                match &ask.signed_host {
                    Some(host) => {
                        if !host_ok(host) {
                            false
                        } else if !filter.waiting {
                            true
                        } else {
                            match known_hosts.get(host) {
                                Some(meta) => meta.units.get(&ask.unit).is_none_or(|r| {
                                    index.host_needs_ask(host, &meta.platform, r, &ask)
                                }),
                                None => true,
                            }
                        }
                    }
                    None => match filter.host.as_deref() {
                        Some(want_host) => match known_hosts.get(want_host) {
                            Some(meta) => match meta.units.get(&ask.unit) {
                                Some(rec) => {
                                    !filter.waiting
                                        || index.host_needs_ask(
                                            want_host,
                                            &meta.platform,
                                            rec,
                                            &ask,
                                        )
                                }
                                None => false,
                            },
                            None => false,
                        },
                        None => {
                            if !filter.waiting || known_hosts.is_empty() {
                                true
                            } else {
                                let mut any_running = false;
                                let mut any_needed = false;
                                for (host, meta) in &known_hosts {
                                    if let Some(rec) = meta.units.get(&ask.unit) {
                                        any_running = true;
                                        if index.host_needs_ask(host, &meta.platform, rec, &ask) {
                                            any_needed = true;
                                        }
                                    }
                                }
                                !any_running || any_needed
                            }
                        }
                    },
                }
            };
            if keep {
                matched_units.insert(ask.unit);
            }
            keep
        });
    }

    if filter.host.is_none() {
        let unit_unhosted = |u: &str| known_hosts.values().all(|m| !m.units.contains_key(u));
        for unit in index.stalled.keys() {
            if unit_ok(unit) && unit_unhosted(unit) {
                matched_units.insert(unit.clone());
            }
        }
        for unit in index.cancelled.keys() {
            if unit_ok(unit) && unit_unhosted(unit) {
                matched_units.insert(unit.clone());
            }
        }
        for (id, _) in &index.waiting_ids {
            if let Some(unit) = index.id_meta.unit.get(id)
                && unit_ok(unit)
                && unit_unhosted(unit)
            {
                matched_units.insert(unit.clone());
            }
        }
        if let Some(unit) = &filter.unit
            && !filter.waiting
            && !filter.stalled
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
                        known_hosts
                            .get(h)
                            .is_some_and(|m| m.units.contains_key(unit))
                    });
                }
                false
            });
        }
    }

    // Scope host-specific release entries, stalls, cancellations, and ways when `--host` is set.
    if let Some(want_host) = filter.host.as_deref() {
        if let Some(units) = set.get_mut("units").and_then(Value::as_object_mut) {
            units.retain(|unit, _| !index.is_other_host_signed_release(want_host, unit));
        }
        if let Some(would) = set.get_mut("would").and_then(Value::as_object_mut) {
            would.retain(|_, w| w["host"] == want_host);
        }
        let host_entry = known_hosts.get(want_host);
        let stall_applies = |unit: &str| {
            if let Some(signed) = index.stalled_signed.get(unit) {
                if filter.stalled {
                    return index.host_has_unresolved_signed_stall(want_host, host_entry, unit);
                }
                return signed.sole_host() == Some(want_host);
            }
            match host_entry {
                Some(meta) => match meta.units.get(unit) {
                    Some(rec) => {
                        (!filter.stalled || !unit_rec_left(rec))
                            && index.host_has_stall(want_host, &meta.platform, unit, rec)
                    }
                    None => false,
                },
                None => false,
            }
        };
        if let Some(stalled) = set.get_mut("stalled").and_then(Value::as_object_mut) {
            stalled.retain(|unit, _| stall_applies(unit));
        }
        if let Some(orders) = set.get_mut("stalled_orders").and_then(Value::as_object_mut) {
            orders.retain(|unit, _| {
                if let Some(signed) = index.stalled_signed.get(unit) {
                    if filter.stalled {
                        return index.host_has_unresolved_signed_stall(want_host, host_entry, unit);
                    }
                    return signed.sole_host() == Some(want_host);
                }
                !index.stalled.contains_key(unit) || stall_applies(unit)
            });
        }
        if let Some(cancelled) = set.get_mut("cancelled").and_then(Value::as_object_mut) {
            cancelled.retain(|unit, _| match host_entry {
                Some(meta) => meta.units.get(unit).is_some_and(|r| {
                    (!filter.stalled || !unit_rec_left(r))
                        && index.host_has_cancelled(want_host, &meta.platform, unit, r)
                }),
                None => false,
            });
        }
        if let Some(ways) = set.get_mut("ways").and_then(Value::as_object_mut) {
            ways.retain(|unit, cmd| {
                if let Some(order) = index.pin_orders.get(unit) {
                    return order.host == want_host;
                }
                let cmd_str = cmd.as_str().unwrap_or_default();
                if flight_excluded && index.is_flight_way(unit, cmd_str) {
                    return false;
                }
                if index.stalled.contains_key(unit) {
                    return stall_applies(unit);
                }
                true
            });
        }
    }

    if let Some(mut orders) = set.remove("pin_orders") {
        if let Some(map) = orders.as_object_mut() {
            map.retain(|unit, _| set.get("ways").and_then(|ways| ways.get(unit)).is_some());
        }
        set.insert("pin_orders".into(), orders);
    }

    if let Some(waiting) = set.get_mut("waiting").and_then(Value::as_object_mut) {
        let keep_unmapped = filter.host.is_none() && filter.unit.is_none();
        let matches_unreported_signed = |target_host: Option<&str>, id: &str| {
            index.asks.iter().any(|ask| {
                let Some(sh) = ask.signed_host.as_deref() else {
                    return false;
                };
                if target_host.is_some_and(|w| w != sh) || !matched_units.contains(&ask.unit) {
                    return false;
                }
                let unreported = known_hosts
                    .get(sh)
                    .and_then(|m| m.units.get(&ask.unit))
                    .is_none_or(unit_rec_left);
                unreported
                    && ask.signed_build.as_deref().is_some_and(|b| {
                        id == b || index.runs.get(b).map(String::as_str) == Some(id)
                    })
            })
        };
        let matches_held_override = |target_host: Option<&str>, id: &str| {
            index.asks.iter().any(|ask| {
                if !ask.forced
                    || !matched_units.contains(&ask.unit)
                    || (!flight_stalled && index.flight_is_for_ask(ask))
                    || !ask.builds.values().any(|b| b == id)
                {
                    return false;
                }
                match target_host {
                    Some(h) => known_hosts.get(h).is_some_and(|meta| {
                        meta.units.get(&ask.unit).is_some_and(|rec| {
                            !unit_rec_left(rec) && index.host_needs_ask(h, &meta.platform, rec, ask)
                        })
                    }),
                    None => known_hosts.iter().any(|(h, meta)| {
                        meta.units.get(&ask.unit).is_some_and(|rec| {
                            !unit_rec_left(rec) && index.host_needs_ask(h, &meta.platform, rec, ask)
                        })
                    }),
                }
            })
        };
        waiting.retain(|id, _| {
            let Some(unit) = index.id_meta.unit.get(id) else {
                return keep_unmapped;
            };
            if !matched_units.contains(unit) {
                return false;
            }
            if filter.stalled {
                if let Some(want_host) = filter.host.as_deref() {
                    let on_host = known_hosts.get(want_host).is_some_and(|meta| {
                        meta.units.get(unit).is_some_and(|r| {
                            !unit_rec_left(r)
                                && index.host_has_stalled_waiting_id(
                                    want_host,
                                    meta,
                                    unit,
                                    r,
                                    id,
                                    flight_stalled,
                                )
                        })
                    });
                    return on_host
                        || matches_unreported_signed(Some(want_host), id)
                        || matches_held_override(Some(want_host), id);
                }
                let unit_hosted = known_hosts.values().any(|m| m.units.contains_key(unit));
                if !unit_hosted {
                    return true;
                }
                let on_any_host = known_hosts.iter().any(|(h, meta)| {
                    meta.units.get(unit).is_some_and(|r| {
                        !unit_rec_left(r)
                            && index.host_has_stalled_waiting_id(
                                h,
                                meta,
                                unit,
                                r,
                                id,
                                flight_stalled,
                            )
                    })
                });
                return on_any_host
                    || matches_unreported_signed(None, id)
                    || matches_held_override(None, id);
            }
            if let Some(want_host) = filter.host.as_deref()
                && let Some(meta) = known_hosts.get(want_host)
            {
                return meta.units.get(unit).is_some_and(|r| {
                    index.host_has_waiting_id(want_host, &meta.platform, unit, r, id)
                });
            }
            true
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
                let unit = index.id_meta.unit.get(id);
                unit.is_some_and(|u| matched_units.contains(u))
            });
        }
    }
    if let Some(sup) = set.get_mut("superseded_runs").and_then(Value::as_array_mut) {
        sup.retain(|id| {
            let unit = id.as_str().and_then(|s| index.id_meta.unit.get(s));
            unit.is_some_and(|u| matched_units.contains(u))
        });
    }
    if let Some(closed) = set.get_mut("closed").and_then(Value::as_array_mut) {
        if filter.waiting || filter.stalled {
            closed.clear();
        } else {
            closed.retain(|item| {
                let unit = item["unit"].as_str();
                unit.is_some_and(|u| matched_units.contains(u))
            });
        }
    }

    let host_in_scope = |h: &str| {
        if filter.stalled {
            if filter.host.as_deref().is_some_and(|w| w != h) {
                return false;
            }
            match filter.unit.as_deref() {
                Some(want) => {
                    kept_hosts.contains(h)
                        || kept_restart_hosts.contains(h)
                        || (flight_stalled && index.has_flight(h, want))
                        || index.has_ended(h, want)
                }
                None => {
                    kept_hosts.contains(h)
                        || kept_restart_hosts.contains(h)
                        || (!known_hosts.contains_key(h) && index.host_is_missing(h))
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

fn ask_detail(set: &Value, index: &SetIndex, id: &str, unit: &str, roll: &Value) -> String {
    let signed_host = roll["signed"]["order"]["host"].as_str();
    let show_stall = match index.stalled_signed.get(unit) {
        Some(SignedStall::Single {
            ask_id,
            host,
            version,
        }) => {
            id == ask_id
                && signed_host == Some(host.as_str())
                && roll["version"].as_str() == Some(version.as_str())
        }
        Some(SignedStall::Ambiguous(_)) => false,
        None => signed_host.is_none(),
    };
    if let Some(why) = set["stalled"][unit].as_str().filter(|s| !s.is_empty())
        && show_stall
    {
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
            let detail = ask_detail(set, index, id, unit, roll);
            rows.push(row6(kind, id, host, unit, &ver, &detail));
        }
    }
    if let Some(waiting) = set["waiting"].as_object() {
        for (id, cause) in waiting {
            let unit = index.id_meta.unit.get(id).map_or("-", String::as_str);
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

/// A stalled unit with no record of a host to show.
fn stalled_row(host: &str, unit: &str, why: &str) -> Vec<String> {
    let row = [host, unit, "-", "-", "-", "-", "stalled", why];
    row.map(str::to_owned).to_vec()
}

fn unit_rows(value: &Value, index: &SetIndex) -> Vec<Vec<String>> {
    let set = &value["set"];
    let mut rows = Vec::new();
    let mut shown = Set::new();
    let mut stall_shown = Set::new();
    if let Some(hosts) = value["hosts"].as_object() {
        for (doc_key, host_val) in hosts {
            let host = host_name(doc_key);
            let platform = host_val["platform"].as_str().unwrap_or_default();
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
                if let Some(want) = index.wanted.get(unit) {
                    if rec["installed"].as_str() != Some(want.as_str()) {
                        push_unique(&mut reasons, format!("wanted {}", short_ver(Some(want))));
                    } else if let Some(b) = index.expected_build_for(host, unit, platform)
                        && rec["build"].as_str() != Some(b)
                    {
                        push_unique(&mut reasons, format!("wanted build {b}"));
                    }
                }
                for ask in &index.asks {
                    if ask.unit != *unit || !index.host_needs_ask(host, platform, rec, ask) {
                        continue;
                    }
                    if rec["installed"].as_str() != Some(ask.version.as_str()) {
                        let v = short_ver(Some(&ask.version));
                        push_unique(&mut reasons, format!("wanted {v}"));
                    } else if let Some(b) = index.ask_selected_build(host, platform, ask) {
                        push_unique(&mut reasons, format!("wanted build {b}"));
                    } else {
                        let v = short_ver(Some(&ask.version));
                        push_unique(&mut reasons, format!("awaiting proof for {v}"));
                    }
                }
                if index.host_has_stall(host, platform, unit, rec)
                    && let Some(why) = index.stalled.get(unit)
                {
                    stall_shown.insert(unit.clone());
                    push_unique(&mut reasons, why.clone());
                }
                if index.host_has_cancelled(host, platform, unit, rec)
                    && let Some((_, why)) = index.cancelled.get(unit)
                    && !why.is_empty()
                {
                    push_unique(&mut reasons, format!("cancelled: {why}"));
                }
                for (id, cause) in &index.waiting_ids {
                    if !index.host_has_waiting_id(host, platform, unit, rec, id) {
                        continue;
                    }
                    let note = if cause == id {
                        format!("held {id} (still in force)")
                    } else {
                        format!("waiting on {cause}")
                    };
                    push_unique(&mut reasons, note);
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
    if let Some(stalled) = set["stalled"].as_object() {
        for (unit, why) in stalled {
            let Some(why) = why.as_str().filter(|s| !s.is_empty()) else {
                continue;
            };
            if let Some(SignedStall::Ambiguous(hosts)) = index.stalled_signed.get(unit) {
                if hosts.len() > 1 {
                    let list: Vec<&str> = hosts.iter().map(String::as_str).collect();
                    let detail = format!("ambiguous ({}): {why}", list.join(", "));
                    rows.push(stalled_row("-", unit, &detail));
                    continue;
                }
                if !stall_shown.contains(unit) {
                    let host = hosts.iter().next().map_or("-", String::as_str);
                    rows.push(stalled_row(host, unit, why));
                    continue;
                }
            }
            if shown.contains(unit) {
                continue;
            }
            let mut reasons = Vec::new();
            if let Some(want) = index.wanted.get(unit) {
                reasons.push(format!("wanted {}", short_ver(Some(want))));
            }
            reasons.push(why.to_owned());
            let detail = reasons.join("; ");
            rows.push(stalled_row("-", unit, &detail));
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
    let mut index = SetIndex::from_set(set);
    let show_stalled_faults = raw.is_some_and(|r| r.show_stalled_faults);
    if let Some(raw) = raw {
        for (unit, signed) in &raw.index.stalled_signed {
            if index.stalled.contains_key(unit) {
                index.stalled_signed.insert(unit.clone(), signed.clone());
            }
        }
        for (unit, hosts) in &raw.index.signed_release_hosts {
            if index.release_builds.contains_key(unit) {
                index
                    .signed_release_hosts
                    .insert(unit.clone(), hosts.clone());
            }
        }
    }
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
    let mut missing_shown = Set::new();
    for host in &index.missing {
        missing_shown.insert(host.clone());
        alerts.push(format!("Host {}: missing-round", escape_cell(host)));
    }
    if show_stalled_faults {
        for (host, conds) in &index.health_active {
            if !missing_shown.contains(host) && conds.iter().any(|c| c.starts_with("missing-round"))
            {
                alerts.push(format!("Host {}: missing-round", escape_cell(host)));
            }
        }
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

    async fn del_doc(client: &MemoryClient, key: &str, rev: Revision) {
        client.doc_delete(key, rev).await.unwrap();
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

    async fn seed_sample(hub: &MemoryHub) {
        let deploy = hub.connect("deploy");
        let rules = hub.connect("rules");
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
            "updated_at": "20261225T000000Z",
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
            "updated_at": "20261225T000000Z",
            "active": {},
            "blocked": null,
            "platform": "macos-arm64",
            "services": ["bridge", "builder"],
            "units": {
                "bridge": unit_rec(V_B, V_A, "idle", None),
                "builder": unit_rec_build(V_A, V_0, B_MAC_1, "idle", None)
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
    async fn waiting_detects_platform_build_mismatch_and_per_host_rollout_completion() {
        let (hub, _) = MemoryHub::scripted();
        let deploy = hub.connect("deploy");
        let set = json!({
            "units": {
                "builder": {
                    "version": V_A,
                    "builds": {"linux-x86_64": B_BLD_2, "macos-arm64": B_MAC_1},
                    "runs": {}
                }
            },
            "wanted": {"builder": V_A},
            "builds": {
                B_BLD_2: {
                    "unit": "builder",
                    "version": V_A,
                    "platform": "linux-x86_64",
                    "without": [],
                    "passed": true,
                    "evidence": "doc.builder.build.b2",
                    "seq": 1
                }
            },
            "asks": {
                "ov-1": {
                    "unit": "builder",
                    "version": V_A,
                    "prior": null,
                    "signed": null,
                    "force": "ov-1",
                    "builds": {"linux-x86_64": B_BLD_2, "macos-arm64": B_MAC_1},
                    "since": "20261225T000000Z"
                }
            },
            "stalled": {"builder": "waiting for host-a"},
            "cancelled": {"builder": {"build": B_BLD_2, "order": 1, "reason": "interrupted"}},
            "waiting": {B_BLD_2: B_NEW},
            "ways": {"builder": format!("hgl-ai deploy recover {B_BLD_2} --reason TEXT")},
            "flight": null,
            "ended": {},
            "ends": {}
        });
        put_doc(&deploy, SET, set).await;

        // host-a is on V_A with old build B_BLD_1; host-b is already on V_A + B_MAC_1.
        let host_a = json!({
            "running_version": "0.1.0",
            "updated_at": "20261225T000000Z",
            "active": {},
            "blocked": null,
            "platform": "linux-x86_64",
            "units": {"builder": unit_rec_build(V_A, V_0, B_BLD_1, "idle", None)},
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-a", host_a).await;

        let host_b = json!({
            "running_version": "0.1.0",
            "updated_at": "20261225T000000Z",
            "active": {},
            "blocked": null,
            "platform": "macos-arm64",
            "units": {"builder": unit_rec_build(V_A, V_0, B_MAC_1, "idle", None)},
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-b", host_b).await;

        let client = hub.connect("operator");

        // Unfiltered table: host-a shows wanted build + stall; host-b is settled (`-`).
        let full = status(&client, &[]).await;
        let text = render(&full);
        let line_a = find_line(&text, "host-a  builder");
        assert!(
            line_a.contains(&format!("wanted build {B_BLD_2}")),
            "{line_a}"
        );
        assert!(line_a.contains("waiting for host-a"), "{line_a}");
        let line_b = find_line(&text, "host-b  builder");
        assert!(line_b.ends_with("idle   -"), "{line_b}");

        // `--waiting` keeps host-a and drops already-current host-b.
        let w = status(&client, &["--waiting"]).await;
        assert_eq!(keys(&w["hosts"]), vec!["doc.deploy.host.host-a"]);

        // `--host host-b --unit builder --waiting` drops host-b, ask, stall, and waiting.
        let flags = ["--host", "host-b", "--unit", "builder", "--waiting"];
        let b_w = status(&client, &flags).await;
        assert!(keys(&b_w["hosts"]).is_empty());
        assert!(keys(&b_w["set"]["asks"]).is_empty());
        assert!(keys(&b_w["set"]["stalled"]).is_empty());
        assert!(keys(&b_w["set"]["cancelled"]).is_empty());
        assert!(keys(&b_w["set"]["waiting"]).is_empty());
        assert_eq!(render(&b_w), NONE_TEXT);
    }

    #[tokio::test(start_paused = true)]
    async fn signed_order_stall_and_blocked_flight_are_scoped_to_target_host() {
        let (hub, _) = MemoryHub::scripted();
        let deploy = hub.connect("deploy");
        let end_cmd = "hgl-ai deploy override end f1 --reason TEXT";
        let set = json!({
            "units": {
                "builder": {"version": V_A, "builds": {}, "runs": {}},
                "deploy": {"version": V_2, "builds": {}, "runs": {}}
            },
            "wanted": {"builder": V_A, "deploy": V_2},
            "asks": {
                "s1": {
                    "unit": "builder",
                    "version": V_B,
                    "prior": V_A,
                    "signed": {
                        "order": {
                            "id": "ord-s1",
                            "unit": "builder",
                            "host": "host-a",
                            "version": V_B,
                            "prior": V_A,
                            "build": B_BLD_2
                        },
                        "signer": "U1",
                        "signature": "00"
                    },
                    "force": null,
                    "builds": {},
                    "since": "20261225T000000Z"
                }
            },
            "stalled": {"builder": "signed build missing"},
            "stalled_orders": {"builder": V_B},
            "ways": {
                "builder": format!("hgl-ai build again {B_BLD_2}"),
                "deploy": end_cmd
            },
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
                "prior_build": B_BLD_1,
                "platform": "linux-x86_64",
                "without": [],
                "force": null,
                "request": null
            },
            "blocked": format!("host-a does not report, `{end_cmd}` ends its order for deploy"),
            "ended": {},
            "ends": {}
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
                "deploy": unit_rec(V_1, V_0, "installing", Some(V_2))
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
                "builder": unit_rec(V_A, V_0, "idle", None),
                "deploy": unit_rec(V_2, V_1, "idle", None)
            },
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-b", host_b).await;

        let client = hub.connect("operator");

        // Under `--host host-b`, signed stall, its way, and the excluded flight's blocked/way go.
        let b = status(&client, &["--host", "host-b"]).await;
        assert!(b["set"]["flight"].is_null());
        assert!(b["set"]["blocked"].is_null());
        assert!(keys(&b["set"]["asks"]).is_empty());
        assert!(keys(&b["set"]["stalled"]).is_empty());
        assert!(keys(&b["set"]["stalled_orders"]).is_empty());
        assert!(keys(&b["set"]["ways"]).is_empty());
        let b_text = render(&b);
        assert!(!b_text.contains("Blocked:"), "{b_text}");
        assert!(!b_text.contains("override end f1"), "{b_text}");
        assert!(!b_text.contains("signed build missing"), "{b_text}");

        // Under `--host host-b --waiting`, idle host-b has nothing waiting.
        let b_w = status(&client, &["--host", "host-b", "--waiting"]).await;
        assert!(keys(&b_w["hosts"]).is_empty());
        assert_eq!(render(&b_w), NONE_TEXT);

        // Under `--unit builder`, excluded deploy flight's `blocked` is cleared.
        let u = status(&client, &["--unit", "builder"]).await;
        assert!(u["set"]["blocked"].is_null());
        let u_text = render(&u);
        assert!(!u_text.contains("Blocked:"), "{u_text}");
        let line_a = find_line(&u_text, "host-a  builder");
        assert!(line_a.contains("signed build missing"), "{line_a}");
        let line_b = find_line(&u_text, "host-b  builder");
        assert!(line_b.ends_with("idle   -"), "{line_b}");

        // Under `--host host-a`, both flight alert and signed stall stay.
        let a = status(&client, &["--host", "host-a"]).await;
        assert!(a["set"]["blocked"].is_string());
        let a_text = render(&a);
        assert!(
            a_text.contains("Blocked: host-a does not report"),
            "{a_text}"
        );
        assert!(a_text.contains("signed build missing"), "{a_text}");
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
            "updated_at": "20261225T000000Z",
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
    async fn ordinary_ask_and_unresolved_stall_stay_visible_without_release_proof() {
        let (hub, _) = MemoryHub::scripted();
        let deploy = hub.connect("deploy");
        let way = format!("hgl-ai deploy recover {B_BLD_2} --reason TEXT");
        let set = json!({
            "units": {
                "tester": {
                    "version": V_A,
                    "builds": {"macos-arm64": B_MAC_1},
                    "runs": {}
                }
            },
            "wanted": {"builder": V_A, "tester": V_A, "deploy": V_A},
            "builds": {
                B_BLD_2: {
                    "unit": "deploy",
                    "version": V_A,
                    "platform": "linux-x86_64",
                    "without": [],
                    "passed": true,
                    "evidence": "doc.builder.build.b2",
                    "seq": 1
                }
            },
            "asks": {
                "ord-1": {
                    "unit": "builder",
                    "version": V_A,
                    "prior": null,
                    "signed": null,
                    "force": null,
                    "builds": {},
                    "since": "20261225T000000Z"
                },
                "ord-2": {
                    "unit": "tester",
                    "version": V_A,
                    "prior": null,
                    "signed": null,
                    "force": null,
                    "builds": {},
                    "since": "20261225T000000Z"
                }
            },
            "stalled": {
                "builder": "missing verdict",
                "deploy": "fresh proof needed"
            },
            "waiting": {B_BLD_2: B_NEW},
            "ways": {"builder": "hgl-ai test again r1", "deploy": way},
            "flight": null,
            "ended": {},
            "ends": {}
        });
        put_doc(&deploy, SET, set).await;

        let host_a = json!({
            "running_version": "0.1.0",
            "updated_at": "20261225T000000Z",
            "active": {},
            "blocked": null,
            "platform": "linux-x86_64",
            "units": {
                "builder": unit_rec_build(V_A, V_0, B_BLD_1, "idle", None),
                "tester": unit_rec_build(V_A, V_0, B_BLD_1, "idle", None),
                "deploy": unit_rec_build(V_A, V_0, B_BLD_1, "idle", None)
            },
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-a", host_a).await;

        let client = hub.connect("operator");

        // Ordinary asks lacking release proof or host-platform build stay waiting.
        let w = status(&client, &["--waiting"]).await;
        let units = keys(&w["hosts"]["doc.deploy.host.host-a"]["units"]);
        assert_eq!(units, vec!["builder", "deploy", "tester"]);
        assert_eq!(keys(&w["set"]["asks"]), vec!["ord-1", "ord-2"]);
        assert_eq!(keys(&w["set"]["stalled"]), vec!["builder", "deploy"]);
        assert_eq!(keys(&w["set"]["waiting"]), vec![B_BLD_2]);
        assert_eq!(keys(&w["set"]["ways"]), vec!["builder", "deploy"]);
        let text = render(&w);
        let b_line = find_line(&text, "host-a  builder");
        assert!(b_line.contains("awaiting proof for"), "{b_line}");
        assert!(b_line.contains("missing verdict"), "{b_line}");
        let d_line = find_line(&text, "host-a  deploy");
        assert!(d_line.contains("fresh proof needed"), "{d_line}");

        // `--host host-a` without `--waiting` also retains unresolved work.
        let a = status(&client, &["--host", "host-a"]).await;
        assert_eq!(keys(&a["set"]["stalled"]), vec!["builder", "deploy"]);
        assert_eq!(keys(&a["set"]["waiting"]), vec![B_BLD_2]);
        assert_eq!(keys(&a["set"]["ways"]), vec!["builder", "deploy"]);
    }

    #[tokio::test(start_paused = true)]
    async fn signed_release_entry_does_not_mark_other_host_behind() {
        let (hub, _) = MemoryHub::scripted();
        let deploy = hub.connect("deploy");
        let set = json!({
            "units": {
                "builder": {
                    "version": V_A,
                    "builds": {"linux-x86_64": B_BLD_2},
                    "runs": {}
                }
            },
            "wanted": {"builder": V_A},
            "stalled_orders": {"builder": V_A},
            "asks": {
                "s1": {
                    "unit": "builder",
                    "version": V_A,
                    "prior": V_A,
                    "signed": {
                        "order": {
                            "id": "ord-s1",
                            "unit": "builder",
                            "host": "host-a",
                            "version": V_A,
                            "prior": V_A,
                            "build": B_BLD_2
                        },
                        "signer": "U1",
                        "signature": "00"
                    },
                    "force": null,
                    "builds": {},
                    "since": "20261225T000000Z"
                }
            },
            "flight": null,
            "ended": {},
            "ends": {}
        });
        put_doc(&deploy, SET, set).await;

        for name in ["host-a", "host-b"] {
            let host = json!({
                "running_version": "0.1.0",
                "updated_at": "20261225T000000Z",
                "active": {},
                "blocked": null,
                "platform": "linux-x86_64",
                "units": {"builder": unit_rec_build(V_A, V_0, B_BLD_1, "idle", None)},
                "restarts": {}
            });
            put_doc(&deploy, &host_key(name), host).await;
        }

        let client = hub.connect("operator");
        let full = status(&client, &[]).await;
        let text = render(&full);
        let line_a = find_line(&text, "host-a  builder");
        let want_b2 = format!("wanted build {B_BLD_2}");
        assert!(line_a.contains(&want_b2), "{line_a}");
        let line_b = find_line(&text, "host-b  builder");
        assert!(line_b.ends_with("idle   -"), "{line_b}");

        // `--host host-b` alone drops A's signed release entry so render matches unfiltered.
        let b = status(&client, &["--host", "host-b"]).await;
        assert!(keys(&b["set"]["units"]).is_empty());
        let b_text = render(&b);
        let b_line = find_line(&b_text, "host-b  builder");
        assert!(b_line.ends_with("idle   -"), "{b_line}");

        let w = status(&client, &["--waiting"]).await;
        assert_eq!(keys(&w["hosts"]), vec!["doc.deploy.host.host-a"]);

        let b_w = status(&client, &["--host", "host-b", "--waiting"]).await;
        assert!(keys(&b_w["hosts"]).is_empty());
        assert_eq!(render(&b_w), NONE_TEXT);

        // Without `stalled_orders`, `set.units` is an ordinary release: a newly queued signed
        // ask for host-a on the same build must not hide host-b's genuine ordinary rollout.
        let doc = deploy.doc_get(SET).await.unwrap().unwrap();
        let mut ord_set = doc.value;
        ord_set["stalled_orders"] = json!({});
        update_doc(&deploy, SET, ord_set, doc.revision).await;
        let b_ord = status(&client, &["--host", "host-b", "--waiting"]).await;
        assert_eq!(keys(&b_ord["hosts"]), vec!["doc.deploy.host.host-b"]);
        let b_ord_text = render(&b_ord);
        assert!(b_ord_text.contains(&want_b2), "{b_ord_text}");

        // Early-return state (`service.rs:603, 634-638`): `stalled_orders` was written, then
        // the round exited with `blocked` because host-a had no report, leaving the prior
        // ordinary release in `set.units`. host-b's ordinary rollout stays visible.
        let a_doc = get_doc(&deploy, "doc.deploy.host.host-a").await;
        del_doc(&deploy, "doc.deploy.host.host-a", a_doc.revision).await;
        let doc = get_doc(&deploy, SET).await;
        let mut early_set = doc.value;
        early_set["stalled_orders"] = json!({"builder": V_A});
        early_set["blocked"] = json!("unknown signed host or unit");
        update_doc(&deploy, SET, early_set, doc.revision).await;
        let b_early = status(&client, &["--host", "host-b", "--waiting"]).await;
        assert_eq!(keys(&b_early["hosts"]), vec!["doc.deploy.host.host-b"]);
        assert_eq!(keys(&b_early["set"]["units"]), vec!["builder"]);
        let b_early_text = render(&b_early);
        assert!(b_early_text.contains(&want_b2), "{b_early_text}");
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_dependencies_stay_separate_and_displaced_runs_remain() {
        let (hub, _) = MemoryHub::scripted();
        let deploy = hub.connect("deploy");
        let r_old = "20261225-001000-aa0001";
        let r_new = "20261225-001100-aa0002";
        let set = json!({
            "units": {
                "deploy": {"version": V_2, "builds": {"linux-x86_64": B_DEPLOY}, "runs": {}},
                "release": {"version": V_1, "builds": {}, "runs": {}},
                "builder": {"version": V_A, "builds": {}, "runs": {}}
            },
            "wanted": {"deploy": V_2, "release": V_2, "builder": V_A},
            "builds": {
                B_OLD: {
                    "unit": "release",
                    "version": V_2,
                    "platform": "linux-x86_64",
                    "without": [],
                    "passed": true,
                    "evidence": "doc.builder.build.rel",
                    "seq": 1
                },
                B_BLD_1: {
                    "unit": "builder",
                    "version": V_A,
                    "platform": "linux-x86_64",
                    "without": [],
                    "passed": true,
                    "evidence": "doc.builder.build.b1",
                    "seq": 2
                },
                B_DEPLOY: {
                    "unit": "deploy",
                    "version": V_2,
                    "platform": "linux-x86_64",
                    "without": [],
                    "passed": true,
                    "evidence": "doc.builder.build.dep",
                    "seq": 3
                }
            },
            "runs": {B_DEPLOY: r_new},
            "fences": {"displaced": {B_DEPLOY: [r_old]}},
            "verdicts": {r_old: "pass", r_new: "pass"},
            "superseded_runs": [r_old],
            "retried": {B_BLD_1: B_RETRY},
            "retries": {B_RETRY: "builder", B_NEW: "builder"},
            "waiting": {B_OLD: B_RETRY, B_BLD_2: B_BLD_1},
            "flight": null,
            "ended": {},
            "ends": {}
        });
        put_doc(&deploy, SET, set).await;

        let host_a = json!({
            "running_version": "0.1.0",
            "updated_at": "20261225T000000Z",
            "active": {},
            "blocked": null,
            "platform": "linux-x86_64",
            "units": {
                "deploy": unit_rec_build(V_2, V_1, B_DEPLOY, "idle", None),
                "release": unit_rec(V_1, V_0, "idle", None),
                "builder": unit_rec_build(V_A, V_0, B_BLD_1, "idle", None)
            },
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-a", host_a).await;

        let client = hub.connect("operator");

        // Cross-unit `waiting` edge `B_OLD -> B_RETRY` never gives `B_RETRY` to `release`.
        let rel = status(&client, &["--unit", "release"]).await;
        assert_eq!(keys(&rel["set"]["waiting"]), vec![B_OLD]);
        assert!(keys(&rel["set"]["retries"]).is_empty());
        assert!(keys(&rel["set"]["retried"]).is_empty());

        // `builder` keeps its own retried input and never adopts unmapped `B_BLD_2`.
        let bld = status(&client, &["--unit", "builder"]).await;
        assert_eq!(keys(&bld["set"]["retries"]), vec![B_RETRY]);
        assert_eq!(keys(&bld["set"]["retried"]), vec![B_BLD_1]);
        assert!(keys(&bld["set"]["waiting"]).is_empty());
        assert!(keys(&bld["set"]["verdicts"]).is_empty());
        assert!(bld["set"]["superseded_runs"].as_array().unwrap().is_empty());

        // Displaced run verdict and superseded_runs survive `--unit deploy` and `--host`.
        let dep = status(&client, &["--unit", "deploy"]).await;
        assert_eq!(keys(&dep["set"]["verdicts"]), vec![r_old, r_new]);
        assert_eq!(dep["set"]["superseded_runs"], json!([r_old]));
        let a = status(&client, &["--host", "host-a"]).await;
        assert_eq!(keys(&a["set"]["verdicts"]), vec![r_old, r_new]);
        assert_eq!(a["set"]["superseded_runs"], json!([r_old]));
    }

    #[tokio::test(start_paused = true)]
    async fn ambiguous_signed_stalls_platform_cancels_and_ordinary_ask_build() {
        let (hub, _) = MemoryHub::scripted();
        let deploy = hub.connect("deploy");
        let cancel_msg = "cancelled on host-a: helper error";
        let set = json!({
            "units": {
                "deploy": {
                    "version": V_2,
                    "builds": {"linux-x86_64": B_DEPLOY, "macos-arm64": B_MAC_1},
                    "runs": {}
                },
                "tester": {
                    "version": V_A,
                    "builds": {"linux-x86_64": B_BLD_2},
                    "runs": {}
                }
            },
            "wanted": {"builder": V_A, "deploy": V_2, "tester": V_B},
            "builds": {
                B_DEPLOY: {
                    "unit": "deploy",
                    "version": V_2,
                    "platform": "linux-x86_64",
                    "without": [],
                    "passed": true,
                    "evidence": "doc.builder.build.dep",
                    "seq": 1
                }
            },
            "asks": {
                "s1": {
                    "unit": "builder",
                    "version": V_B,
                    "prior": V_A,
                    "signed": {
                        "order": {
                            "id": "ord-a",
                            "unit": "builder",
                            "host": "host-a",
                            "version": V_B,
                            "prior": V_A,
                            "build": B_BLD_2
                        },
                        "signer": "U1",
                        "signature": "00"
                    },
                    "force": null,
                    "builds": {},
                    "since": "20261225T000000Z"
                },
                "s2": {
                    "unit": "builder",
                    "version": V_B,
                    "prior": V_A,
                    "signed": {
                        "order": {
                            "id": "ord-b",
                            "unit": "builder",
                            "host": "host-b",
                            "version": V_B,
                            "prior": V_A,
                            "build": B_MAC_1
                        },
                        "signer": "U1",
                        "signature": "00"
                    },
                    "force": null,
                    "builds": {},
                    "since": "20261225T000000Z"
                },
                "ord-t": {
                    "unit": "tester",
                    "version": V_A,
                    "prior": null,
                    "signed": null,
                    "force": null,
                    "builds": {},
                    "since": "20261225T000000Z"
                }
            },
            "stalled": {"builder": "signed wait", "deploy": cancel_msg},
            "stalled_orders": {"builder": V_B},
            "cancelled": {"deploy": {"build": B_DEPLOY, "order": 1, "reason": cancel_msg}},
            "ways": {"builder": "hgl-ai build again b1"},
            "flight": null,
            "ended": {},
            "ends": {}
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
                "deploy": unit_rec_build(V_1, V_0, B_BLD_1, "idle", None),
                "tester": unit_rec_build(V_A, V_0, B_BLD_1, "idle", None)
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
                "builder": unit_rec(V_A, V_0, "idle", None),
                "deploy": unit_rec_build(V_1, V_0, B_BLD_1, "idle", None)
            },
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-b", host_b).await;

        let host_c = json!({
            "running_version": "0.1.0",
            "updated_at": "20261225T000000Z",
            "active": {},
            "blocked": null,
            "platform": "linux-x86_64",
            "units": {"builder": unit_rec(V_A, V_0, "idle", None)},
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-c", host_c).await;

        let client = hub.connect("operator");

        // Both signed asks match `(builder, V_B)` -> ambiguous in both Flights and Units
        // tables, and not attributed to a single host under `--host`.
        let full = status(&client, &[]).await;
        let full_text = render(&full);
        let amb = "ambiguous (host-a, host-b): signed wait";
        assert!(full_text.contains(amb), "{full_text}");
        let s1_flight = find_line(&full_text, "signed");
        assert!(!s1_flight.contains("signed wait"), "{s1_flight}");
        for line in full_text.lines().filter(|l| l.starts_with("signed")) {
            assert!(!line.contains("signed wait"), "{line}");
        }
        let a_full = find_line(&full_text, "host-a  builder");
        assert!(!a_full.contains("signed wait"), "{a_full}");
        let b_full = find_line(&full_text, "host-b  builder");
        assert!(!b_full.contains("signed wait"), "{b_full}");

        let a = status(&client, &["--host", "host-a"]).await;
        assert_eq!(keys(&a["set"]["stalled"]), vec!["deploy"]);
        assert_eq!(keys(&a["set"]["cancelled"]), vec!["deploy"]);
        assert!(keys(&a["set"]["ways"]).is_empty());

        // On macOS host-b, Linux deploy cancellation (and its parallel stall) is dropped.
        let b = status(&client, &["--host", "host-b"]).await;
        assert!(keys(&b["set"]["stalled"]).is_empty());
        assert!(keys(&b["set"]["cancelled"]).is_empty());
        assert!(keys(&b["set"]["ways"]).is_empty());
        let b_text = render(&b);
        assert!(!b_text.contains(cancel_msg), "{b_text}");

        let c = status(&client, &["--host", "host-c"]).await;
        assert!(keys(&c["set"]["stalled"]).is_empty());
        assert!(keys(&c["set"]["stalled_orders"]).is_empty());
        assert!(keys(&c["set"]["ways"]).is_empty());

        // Same-version ordinary ask on tester displays its selected build even while
        // fleet `wanted` names another version.
        let a_text = render(&a);
        let t_line = find_line(&a_text, "host-a  tester");
        let want_b2 = format!("wanted build {B_BLD_2}");
        assert!(t_line.contains(&want_b2), "{t_line}");

        // Holding host-a's build in `waiting` cannot distinguish a pre-existing hold from a
        // hold created during A's selected attempt (`service.rs:1056-1062`), so ambiguity stays.
        let doc = deploy.doc_get(SET).await.unwrap().unwrap();
        let mut held_set = doc.value;
        held_set["waiting"] = json!({B_BLD_2: B_NEW});
        update_doc(&deploy, SET, held_set, doc.revision).await;
        let b_held = status(&client, &["--host", "host-b"]).await;
        assert!(keys(&b_held["set"]["stalled"]).is_empty());
        assert!(keys(&b_held["set"]["ways"]).is_empty());
        let a_held = status(&client, &["--host", "host-a"]).await;
        assert_eq!(keys(&a_held["set"]["stalled"]), vec!["deploy"]);
        assert!(keys(&a_held["set"]["ways"]).is_empty());

        // Settling host-a removes `s1` under `--waiting`, yet `query_done` preserves ambiguity
        // in both Flights and Units tables rather than reassigning the stall to host-b.
        let a_doc = get_doc(&deploy, "doc.deploy.host.host-a").await;
        let mut a_val = a_doc.value;
        a_val["units"]["builder"] = unit_rec_build(V_B, V_A, B_BLD_2, "idle", None);
        update_doc(&deploy, "doc.deploy.host.host-a", a_val, a_doc.revision).await;
        let filter = StatusFilter::parse(&["--waiting"]).unwrap();
        let done = query_done(&client, &filter).await.unwrap();
        assert_eq!(keys(&done.value["set"]["asks"]), vec!["ord-t", "s2"]);
        assert!(done.text.contains(amb), "{}", done.text);
        for line in done.text.lines().filter(|l| l.starts_with("signed")) {
            assert!(!line.contains("signed wait"), "{line}");
        }
        let b_row = find_line(&done.text, "host-b  builder");
        assert!(!b_row.contains("signed wait"), "{b_row}");
    }

    #[tokio::test(start_paused = true)]
    async fn signed_target_without_host_report_and_override_cancellation() {
        let (hub, _) = MemoryHub::scripted();
        let deploy = hub.connect("deploy");
        let cancel_msg = "cancelled on host-b: interrupted";
        let set = json!({
            "units": {
                "deploy": {"version": V_2, "builds": {"linux-x86_64": B_BLD_1}, "runs": {}}
            },
            "wanted": {"builder": V_A, "deploy": V_2},
            "asks": {
                "a-ord": {
                    "unit": "deploy",
                    "version": V_2,
                    "prior": null,
                    "signed": null,
                    "force": null,
                    "builds": {},
                    "since": "20261225T000000Z"
                },
                "s1": {
                    "unit": "builder",
                    "version": V_B,
                    "prior": V_A,
                    "signed": {
                        "order": {
                            "id": "ord-s1",
                            "unit": "builder",
                            "host": "host-a",
                            "version": V_B,
                            "prior": V_A,
                            "build": B_BLD_2
                        },
                        "signer": "U1",
                        "signature": "00"
                    },
                    "force": null,
                    "builds": {},
                    "since": "20261225T000000Z"
                },
                "z-ov": {
                    "unit": "deploy",
                    "version": V_2,
                    "prior": null,
                    "signed": null,
                    "force": "z-ov",
                    "builds": {"linux-x86_64": B_BLD_2},
                    "since": "20261225T000000Z"
                }
            },
            "stalled": {"builder": "no host report", "deploy": cancel_msg},
            "stalled_orders": {"builder": V_B},
            "cancelled": {"deploy": {"build": B_BLD_2, "order": 1, "reason": cancel_msg}},
            "ways": {"builder": format!("hgl-ai build again {B_BLD_2}")},
            "flight": null,
            "ended": {},
            "ends": {}
        });
        put_doc(&deploy, SET, set).await;

        // host-a has NO host report; host-b runs deploy on linux-x86_64.
        let host_b = json!({
            "running_version": "0.1.0",
            "updated_at": "20261225T000000Z",
            "active": {},
            "blocked": null,
            "platform": "linux-x86_64",
            "units": {"deploy": unit_rec_build(V_1, V_0, B_OLD, "idle", None)},
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-b", host_b).await;

        let client = hub.connect("operator");

        // Signed target host-a keeps its stall and recovery command without a host report.
        let a = status(&client, &["--host", "host-a"]).await;
        assert_eq!(keys(&a["set"]["asks"]), vec!["s1"]);
        assert_eq!(keys(&a["set"]["stalled"]), vec!["builder"]);
        assert_eq!(keys(&a["set"]["stalled_orders"]), vec!["builder"]);
        assert_eq!(keys(&a["set"]["ways"]), vec!["builder"]);
        let a_text = render(&a);
        assert!(a_text.contains("no host report"), "{a_text}");

        // Earlier-ID ordinary ask `a-ord` for B_BLD_1 does not hide forced override
        // `z-ov`'s cancelled B_BLD_2 and parallel stall on host-b.
        let b = status(&client, &["--host", "host-b"]).await;
        assert_eq!(keys(&b["set"]["cancelled"]), vec!["deploy"]);
        assert_eq!(keys(&b["set"]["stalled"]), vec!["deploy"]);
        let b_text = render(&b);
        assert!(b_text.contains(cancel_msg), "{b_text}");
    }

    #[tokio::test(start_paused = true)]
    async fn targeted_host_query_does_not_list_unrelated_hosts() {
        let (hub, _) = MemoryHub::scripted();
        seed_sample(&hub).await;
        let allow = words(&["doc.deploy.set", "doc.deploy.host.host-a"]);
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
    }

    #[tokio::test(start_paused = true)]
    async fn active_signed_flight_with_missing_host_report_keeps_other_hosts_clean() {
        let (hub, _) = MemoryHub::scripted();
        let deploy = hub.connect("deploy");
        let set = json!({
            "units": {
                "builder": {
                    "version": V_A,
                    "builds": {"linux-x86_64": B_BLD_2},
                    "runs": {}
                }
            },
            "wanted": {"builder": V_A},
            "stalled_orders": {"builder": V_A},
            "blocked": "missing host: host-a has no report of builder",
            "flight": {
                "signed": {
                    "order": {
                        "id": "ord-s1",
                        "unit": "builder",
                        "host": "host-a",
                        "version": V_A,
                        "prior": V_A,
                        "build": B_BLD_2
                    },
                    "signer": "U1",
                    "signature": "00"
                },
                "prior_build": B_BLD_1,
                "platform": "linux-x86_64",
                "without": [],
                "force": null,
                "request": "s1"
            },
            "asks": {
                "s1": {
                    "unit": "builder",
                    "version": V_A,
                    "prior": V_A,
                    "signed": {
                        "order": {
                            "id": "ord-s1",
                            "unit": "builder",
                            "host": "host-a",
                            "version": V_A,
                            "prior": V_A,
                            "build": B_BLD_2
                        },
                        "signer": "U1",
                        "signature": "00"
                    },
                    "force": null,
                    "builds": {},
                    "since": "20261225T000000Z"
                }
            },
            "ended": {},
            "ends": {}
        });
        put_doc(&deploy, SET, set).await;

        // host-a's report disappeared; only host-b (settled on B_BLD_1) remains.
        let host_b = json!({
            "running_version": "0.1.0",
            "updated_at": "20261225T000000Z",
            "active": {},
            "blocked": null,
            "platform": "linux-x86_64",
            "units": {"builder": unit_rec_build(V_A, V_0, B_BLD_1, "idle", None)},
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-b", host_b).await;

        let client = hub.connect("operator");
        let b = status(&client, &["--host", "host-b"]).await;
        assert!(keys(&b["set"]["units"]).is_empty());
        let b_text = render(&b);
        let b_line = find_line(&b_text, "host-b  builder");
        assert!(b_line.ends_with("idle   -"), "{b_line}");

        let b_w = status(&client, &["--host", "host-b", "--waiting"]).await;
        assert!(keys(&b_w["hosts"]).is_empty());
        assert_eq!(render(&b_w), NONE_TEXT);
    }

    #[tokio::test(start_paused = true)]
    async fn same_host_signed_stalls_distinguish_versions_and_guard_same_version_builds() {
        let (hub, _) = MemoryHub::scripted();
        let deploy = hub.connect("deploy");

        // Part 1: two signed asks on host-a at different versions; only V_A matches stalled_orders.
        let set_diff_ver = json!({
            "units": {},
            "wanted": {},
            "asks": {
                "ask-va": {
                    "unit": "builder",
                    "version": V_A,
                    "prior": V_0,
                    "signed": {
                        "order": {
                            "id": "ord-va",
                            "unit": "builder",
                            "host": "host-a",
                            "version": V_A,
                            "prior": V_0,
                            "build": B_BLD_1
                        },
                        "signer": "U1",
                        "signature": "00"
                    },
                    "force": null,
                    "builds": {},
                    "since": "20261225T000000Z"
                },
                "ask-vb": {
                    "unit": "builder",
                    "version": V_B,
                    "prior": V_A,
                    "signed": {
                        "order": {
                            "id": "ord-vb",
                            "unit": "builder",
                            "host": "host-a",
                            "version": V_B,
                            "prior": V_A,
                            "build": B_BLD_2
                        },
                        "signer": "U1",
                        "signature": "00"
                    },
                    "force": null,
                    "builds": {},
                    "awaits": "artifact",
                    "since": "20261225T000100Z"
                }
            },
            "stalled": {"builder": "stall on v_a"},
            "stalled_orders": {"builder": V_A},
            "flight": null,
            "ended": {},
            "ends": {}
        });
        put_doc(&deploy, SET, set_diff_ver).await;
        let host_a = json!({
            "running_version": "0.1.0",
            "updated_at": "20261225T000000Z",
            "active": {},
            "blocked": null,
            "platform": "linux-x86_64",
            "units": {"builder": unit_rec_build(V_0, V_0, B_OLD, "idle", None)},
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-a", host_a).await;

        let client = hub.connect("operator");
        let full = status(&client, &[]).await;
        let text = render(&full);
        let row_va = find_line(&text, "signed  ask-va");
        assert!(row_va.contains("stall on v_a"), "{row_va}");
        let row_vb = find_line(&text, "signed  ask-vb");
        assert!(row_vb.contains("awaiting artifact"), "{row_vb}");
        assert!(!row_vb.contains("stall on v_a"), "{row_vb}");

        // Part 2: two signed asks on host-a at the SAME version V_B with different builds.
        let set_same_ver = json!({
            "units": {},
            "wanted": {},
            "asks": {
                "ask-b1": {
                    "unit": "builder",
                    "version": V_B,
                    "prior": V_A,
                    "signed": {
                        "order": {
                            "id": "ord-b1",
                            "unit": "builder",
                            "host": "host-a",
                            "version": V_B,
                            "prior": V_A,
                            "build": B_BLD_1
                        },
                        "signer": "U1",
                        "signature": "00"
                    },
                    "force": null,
                    "builds": {},
                    "awaits": "first-build",
                    "since": "20261225T000000Z"
                },
                "ask-b2": {
                    "unit": "builder",
                    "version": V_B,
                    "prior": V_A,
                    "signed": {
                        "order": {
                            "id": "ord-b2",
                            "unit": "builder",
                            "host": "host-a",
                            "version": V_B,
                            "prior": V_A,
                            "build": B_BLD_2
                        },
                        "signer": "U1",
                        "signature": "00"
                    },
                    "force": null,
                    "builds": {},
                    "awaits": "second-build",
                    "since": "20261225T000100Z"
                }
            },
            "stalled": {"builder": "stall on same ver"},
            "stalled_orders": {"builder": V_B},
            "ways": {"builder": format!("hgl-ai build again {B_BLD_2}")},
            "flight": null,
            "ended": {},
            "ends": {}
        });
        let doc = get_doc(&deploy, SET).await;
        update_doc(&deploy, SET, set_same_ver, doc.revision).await;

        // host-a already installed B_BLD_1, so --waiting drops ask-b1 while keeping ask-b2.
        let ha_doc = get_doc(&deploy, "doc.deploy.host.host-a").await;
        let ha_settled_b1 = json!({
            "running_version": "0.1.0",
            "updated_at": "20261225T000000Z",
            "active": {},
            "blocked": null,
            "platform": "linux-x86_64",
            "units": {"builder": unit_rec_build(V_B, V_A, B_BLD_1, "idle", None)},
            "restarts": {}
        });
        update_doc(
            &deploy,
            "doc.deploy.host.host-a",
            ha_settled_b1,
            ha_doc.revision,
        )
        .await;
        let host_b = json!({
            "running_version": "0.1.0",
            "updated_at": "20261225T000000Z",
            "active": {},
            "blocked": null,
            "platform": "linux-x86_64",
            "units": {"builder": unit_rec_build(V_A, V_0, B_OLD, "idle", None)},
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-b", host_b).await;

        // Neither flight row claims the stall; host-a's unit row owns it, host-b does not.
        let full = status(&client, &[]).await;
        let text = render(&full);
        let r1 = find_line(&text, "signed  ask-b1");
        assert!(r1.contains("awaiting first-build"), "{r1}");
        assert!(!r1.contains("stall on same ver"), "{r1}");
        let r2 = find_line(&text, "signed  ask-b2");
        assert!(r2.contains("awaiting second-build"), "{r2}");
        assert!(!r2.contains("stall on same ver"), "{r2}");
        let ha_row = find_line(&text, "host-a  builder");
        assert!(ha_row.contains("stall on same ver"), "{ha_row}");
        let hb_row = find_line(&text, "host-b  builder");
        assert!(!hb_row.contains("stall on same ver"), "{hb_row}");

        // `--host host-a` retains stall/ways; `--host host-b` drops them.
        let a_only = status(&client, &["--host", "host-a"]).await;
        assert_eq!(keys(&a_only["set"]["stalled"]), vec!["builder"]);
        assert_eq!(keys(&a_only["set"]["stalled_orders"]), vec!["builder"]);
        assert_eq!(keys(&a_only["set"]["ways"]), vec!["builder"]);
        let b_only = status(&client, &["--host", "host-b"]).await;
        assert!(keys(&b_only["set"]["stalled"]).is_empty());
        assert!(keys(&b_only["set"]["stalled_orders"]).is_empty());
        assert!(keys(&b_only["set"]["ways"]).is_empty());

        // `--host host-a --waiting` via `query_done` drops settled ask-b1, yet preserves
        // ambiguity so ask-b2 does not falsely claim the stall in Flights.
        let f_aw = StatusFilter::parse(&["--host", "host-a", "--waiting"]).unwrap();
        let done_aw = query_done(&client, &f_aw).await.unwrap();
        assert_eq!(keys(&done_aw.value["set"]["asks"]), vec!["ask-b2"]);
        let r2_aw = find_line(&done_aw.text, "signed  ask-b2");
        assert!(r2_aw.contains("awaiting second-build"), "{r2_aw}");
        assert!(!r2_aw.contains("stall on same ver"), "{r2_aw}");
        let ha_aw = find_line(&done_aw.text, "host-a  builder");
        assert!(ha_aw.contains("stall on same ver"), "{ha_aw}");

        // Without host-a's report, unfiltered Units still surfaces the stall for host-a.
        let ha_doc = get_doc(&deploy, "doc.deploy.host.host-a").await;
        del_doc(&deploy, "doc.deploy.host.host-a", ha_doc.revision).await;
        let unhosted = status(&client, &[]).await;
        let unhosted_text = render(&unhosted);
        let stall_row = find_line(&unhosted_text, "host-a  builder");
        assert!(stall_row.contains("stall on same ver"), "{stall_row}");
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
        // Also add a healthy queued rollout for `bridge` (behind V_3, no stall/fault)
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
            "since": "20261225T000000Z"
        });
        update_doc(&deploy, SET, set_val, set_doc.revision).await;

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
    async fn stalled_keeps_broken_rollback_blocked_override_and_signed_stalls() {
        let (hub, _) = MemoryHub::scripted();
        let deploy = hub.connect("deploy");
        let end_cmd = "hgl-ai deploy override end f-brk --reason TEXT";
        let set = json!({
            "units": {
                "deploy": {"version": V_2, "builds": {"linux-x86_64": B_DEPLOY}, "runs": {}},
                "builder": {"version": V_B, "builds": {"linux-x86_64": B_BLD_2}, "runs": {}},
                "tester": {"version": V_3, "builds": {"linux-x86_64": B_NEW}, "runs": {}},
                "bridge": {"version": V_2, "builds": {"linux-x86_64": B_BLD_1}, "runs": {}}
            },
            "wanted": {
                "deploy": V_2,
                "builder": V_B,
                "tester": V_3,
                "bridge": V_2
            },
            "flight": {
                "signed": {
                    "order": {
                        "id": "f-brk",
                        "unit": "deploy",
                        "host": "host-a",
                        "version": V_2,
                        "prior": V_1,
                        "build": B_DEPLOY
                    },
                    "signer": "U1",
                    "signature": "00"
                },
                "prior_build": B_OLD,
                "platform": "linux-x86_64",
                "without": [],
                "force": null,
                "request": null
            },
            "blocked": format!("deploy broken on host-a: helper died. Repair it there, then `{end_cmd}`"),
            "asks": {
                "ov-stalled": {
                    "unit": "tester",
                    "version": V_3,
                    "prior": null,
                    "signed": null,
                    "force": "ov-stalled",
                    "put_back": 1,
                    "builds": {"linux-x86_64": B_NEW},
                    "since": "20261225T000000Z"
                },
                "ov-ok": {
                    "unit": "bridge",
                    "version": V_2,
                    "prior": null,
                    "signed": null,
                    "force": "ov-ok",
                    "builds": {"linux-x86_64": B_BLD_1},
                    "since": "20261225T000000Z"
                },
                "s-stalled": {
                    "unit": "builder",
                    "version": V_A,
                    "prior": V_0,
                    "signed": {
                        "order": {
                            "id": "ord-sa",
                            "unit": "builder",
                            "host": "host-b",
                            "version": V_A,
                            "prior": V_0,
                            "build": B_BLD_1
                        },
                        "signer": "U1",
                        "signature": "00"
                    },
                    "force": null,
                    "builds": {},
                    "since": "20261225T000000Z"
                },
                "s-ok": {
                    "unit": "builder",
                    "version": V_B,
                    "prior": V_A,
                    "signed": {
                        "order": {
                            "id": "ord-sb",
                            "unit": "builder",
                            "host": "host-b",
                            "version": V_B,
                            "prior": V_A,
                            "build": B_BLD_2
                        },
                        "signer": "U1",
                        "signature": "00"
                    },
                    "force": null,
                    "builds": {},
                    "awaits": "artifact",
                    "since": "20261225T000100Z"
                }
            },
            "stalled": {
                "tester": "override build replaced",
                "builder": "signed build missing"
            },
            "stalled_orders": {"builder": V_A},
            "ways": {
                "deploy": end_cmd,
                "tester": format!("hgl-ai build again {B_NEW}"),
                "builder": format!("hgl-ai build again {B_BLD_1}")
            },
            "ended": {
                "host-c": {
                    "signed": {
                        "order": {
                            "id": "f-end",
                            "unit": "runner",
                            "host": "host-c",
                            "version": V_2,
                            "prior": V_1,
                            "build": B_BLD_1
                        },
                        "signer": "U1",
                        "signature": "00"
                    },
                    "prior_build": B_OLD,
                    "platform": "linux-x86_64",
                    "without": [],
                    "force": null,
                    "request": null
                }
            },
            "ends": {
                "end-pend": {
                    "host": "host-a",
                    "unit": "deploy",
                    "flight": "f-brk",
                    "since": "20261225T000000Z",
                    "report": 1,
                    "state": "pending"
                },
                "end-done": {
                    "host": "host-b",
                    "unit": "bridge",
                    "flight": "f-old",
                    "since": "20261225T000000Z",
                    "report": 1,
                    "state": "done"
                }
            }
        });
        put_doc(&deploy, SET, set).await;

        let mut broken_dep = unit_rec_build(V_1, V_0, B_OLD, "broken", Some(V_2));
        broken_dep["reason"] = json!("helper died");
        let mut rb_tester = unit_rec_build(V_2, V_1, B_OLD, "idle", None);
        rb_tester["rollback"] = json!({"version": V_3, "build": B_NEW, "reason": "health failed"});
        rb_tester["failed_builds"] = json!([B_NEW]);
        rb_tester["reason"] = json!("health failed");
        let host_a = json!({
            "running_version": "0.1.0",
            "updated_at": "20261225T000000Z",
            "active": {"f-brk": "broken"},
            "blocked": null,
            "platform": "linux-x86_64",
            "units": {
                "deploy": broken_dep,
                "tester": rb_tester,
                "bridge": unit_rec_build(V_1, V_0, B_OLD, "idle", None)
            },
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-a", host_a).await;

        // host-b has a rolling_back unit (deploy), signed stall (builder), and a healthy
        // pending notify (bridge) with no rollback/refused_pins/reason.
        let mut rb_active = unit_rec_build(V_1, V_0, B_OLD, "rolling_back", Some(V_2));
        rb_active["reason"] = json!("daemon verification failed");
        let mut healthy_pending = unit_rec_build(V_2, V_1, B_BLD_1, "idle", None);
        healthy_pending["pending"] = json!("ord-ok");
        let host_b = json!({
            "running_version": "0.1.0",
            "updated_at": "20261225T000000Z",
            "active": {},
            "blocked": null,
            "platform": "linux-x86_64",
            "units": {
                "deploy": rb_active,
                "builder": unit_rec_build(V_0, V_0, B_OLD, "idle", None),
                "bridge": healthy_pending
            },
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-b", host_b).await;

        let host_c = json!({
            "running_version": "0.1.0",
            "updated_at": "20261225T000000Z",
            "active": {},
            "blocked": null,
            "platform": "linux-x86_64",
            "units": {
                "runner": unit_rec_build(V_1, V_0, B_OLD, "idle", None)
            },
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-c", host_c).await;

        let client = hub.connect("operator");
        let s = status(&client, &["--stalled"]).await;

        // Broken flight on host-a, rolling_back on host-b, ended flight on host-c,
        // stalled override on tester, and stalled signed ask on host-b are all kept.
        // Healthy queued override `ov-ok`, healthy signed ask `s-ok`, healthy pending
        // `bridge` on host-b, healthy queued `bridge` on host-a, and `end-done` are dropped.
        assert_eq!(s["set"]["flight"]["signed"]["order"]["id"], "f-brk");
        assert!(s["set"]["blocked"].is_string());
        assert_eq!(keys(&s["set"]["asks"]), vec!["ov-stalled", "s-stalled"]);
        assert_eq!(keys(&s["set"]["ended"]), vec!["host-c"]);
        assert_eq!(keys(&s["set"]["ends"]), vec!["end-pend"]);
        assert_eq!(
            keys(&s["hosts"]["doc.deploy.host.host-a"]["units"]),
            vec!["deploy", "tester"]
        );
        assert_eq!(
            keys(&s["hosts"]["doc.deploy.host.host-b"]["units"]),
            vec!["builder", "deploy"]
        );
        assert_eq!(
            keys(&s["hosts"]["doc.deploy.host.host-c"]["units"]),
            vec!["runner"]
        );

        // `--host host-b --stalled` excludes host-a's blocked flight and keeps host-b's
        // rolling_back deploy and signed-stalled builder.
        let b_s = status(&client, &["--host", "host-b", "--stalled"]).await;
        assert!(b_s["set"]["flight"].is_null());
        assert!(b_s["set"]["blocked"].is_null());
        assert_eq!(keys(&b_s["set"]["asks"]), vec!["s-stalled"]);
        assert_eq!(
            keys(&b_s["hosts"]["doc.deploy.host.host-b"]["units"]),
            vec!["builder", "deploy"]
        );

        // A healthy new rollout (`installing` V_4) is NOT flagged stalled by a prior
        // rollback record from an older version V_3.
        let set_doc = get_doc(&deploy, SET).await;
        let mut next_set = set_doc.value;
        next_set["wanted"]["tester"] = json!(V_4);
        next_set["units"]["tester"] =
            json!({"version": V_4, "builds": {"linux-x86_64": B_BLD_2}, "runs": {}});
        next_set["stalled"]
            .as_object_mut()
            .unwrap()
            .remove("tester");
        next_set["asks"]
            .as_object_mut()
            .unwrap()
            .remove("ov-stalled");
        update_doc(&deploy, SET, next_set, set_doc.revision).await;

        let ha_doc = get_doc(&deploy, "doc.deploy.host.host-a").await;
        let mut ha_val = ha_doc.value;
        let mut rolling_new = unit_rec_build(V_2, V_1, B_OLD, "installing", Some(V_4));
        rolling_new["rollback"] =
            json!({"version": V_3, "build": B_NEW, "reason": "older failure"});
        ha_val["units"]["tester"] = rolling_new;
        update_doc(&deploy, "doc.deploy.host.host-a", ha_val, ha_doc.revision).await;

        let t_s = status(
            &client,
            &["--host", "host-a", "--unit", "tester", "--stalled"],
        )
        .await;
        assert!(keys(&t_s["hosts"]).is_empty());
        assert_eq!(render(&t_s), NONE_TEXT);

        // Refused rollback pin (`pending` + `refused_pins > 0`) IS kept by `--stalled`.
        let ha_doc = get_doc(&deploy, "doc.deploy.host.host-a").await;
        let mut ha_val = ha_doc.value;
        let mut pin_refused = unit_rec_build(V_2, V_1, B_OLD, "idle", None);
        pin_refused["pending"] = json!("f-pin");
        pin_refused["refused_pins"] = json!(2);
        ha_val["units"]["tester"] = pin_refused;
        update_doc(&deploy, "doc.deploy.host.host-a", ha_val, ha_doc.revision).await;

        let pin_s = status(
            &client,
            &["--host", "host-a", "--unit", "tester", "--stalled"],
        )
        .await;
        assert_eq!(
            keys(&pin_s["hosts"]["doc.deploy.host.host-a"]["units"]),
            vec!["tester"]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_keeps_health_faults_and_unreadable_host_or_set_docs() {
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

        // host-ok: completely settled and healthy.
        let host_ok = json!({
            "running_version": "0.1.0",
            "updated_at": "20261225T000000Z",
            "active": {},
            "blocked": null,
            "platform": "linux-x86_64",
            "units": {"builder": unit_rec_build(V_A, V_0, B_BLD_1, "idle", None)},
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-ok", host_ok).await;

        // host-miss: settled unit, but missing-round health fault.
        let host_miss = json!({
            "running_version": "0.1.0",
            "updated_at": "20261225T000000Z",
            "active": {},
            "blocked": null,
            "platform": "linux-x86_64",
            "units": {"builder": unit_rec_build(V_A, V_0, B_BLD_1, "idle", None)},
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-miss", host_miss).await;

        // host-behind: `behind-*` health fault with lagging `tester` and settled `builder`.
        let host_behind = json!({
            "running_version": "0.1.0",
            "updated_at": "20261225T000000Z",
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

        // host-blocked: settled unit, but host-level `blocked` set.
        let host_blocked = json!({
            "running_version": "0.1.0",
            "updated_at": "20261225T000000Z",
            "active": {},
            "blocked": "agent lock held",
            "platform": "linux-x86_64",
            "units": {"builder": unit_rec_build(V_A, V_0, B_BLD_1, "idle", None)},
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-blocked", host_blocked).await;

        // host-refused: settled unit, but refused restart hold requiring operator clear.
        let host_refused = json!({
            "running_version": "0.1.0",
            "updated_at": "20261225T000000Z",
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
                        "at": "20261225T000000Z"
                    }]
                }
            }),
        )
        .await;

        // host-bad: corrupt/unreadable host report doc.
        put_doc(
            &deploy,
            "doc.deploy.host.host-bad",
            json!({"corrupt": true}),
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

        // `--host host-miss --unit tester --stalled` drops host-miss (which never ran tester)
        // from both `hosts` and `health.missing`.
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

        // Unreadable set doc (corrupt object missing `units`, malformed Entry, non-object)
        // surfaces `Set: unreadable` under `--stalled` while keeping plain output unchanged.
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

        // Malformed field `"health": 42` beside a valid flight on host-b must still filter
        // readable sections (both with and without `--stalled`).
        let set = json!({
            "units": {
                "deploy": {"version": V_2, "builds": {"linux-x86_64": B_DEPLOY}, "runs": {}},
                "tester": {"version": V_3, "builds": {"linux-x86_64": B_NEW}, "runs": {}}
            },
            "wanted": {"deploy": V_2, "tester": V_3},
            "flight": {
                "signed": {
                    "order": {
                        "id": "f-b",
                        "unit": "deploy",
                        "host": "host-b",
                        "version": V_2,
                        "prior": V_1,
                        "build": B_DEPLOY
                    },
                    "signer": "U1",
                    "signature": "00"
                },
                "prior_build": B_OLD,
                "platform": "linux-x86_64",
                "without": [],
                "force": null,
                "request": null
            },
            "closed": [{"id": "c1", "unit": "deploy", "version": V_1, "reason": "old", "at": "20261224T000000Z"}],
            "health": 42
        });
        put_doc(&deploy, SET, set).await;

        // host-a has one invalid unit record (`bad-u`) and one healthy sibling (`builder`),
        // plus host-ts has invalid timestamp `updated_at: "bad"` rejected by doc.deploy.host.v1.
        let host_a = json!({
            "running_version": "0.1.0",
            "updated_at": "20261225T000000Z",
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
            "updated_at": "20261225T000000Z",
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

        // `--host host-a --unit tester --stalled` drops host-b's flight and deploy history,
        // preserves `"health": 42`, and surfaces `Set: unreadable`.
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

        // Even without `--stalled`, `"health": 42` must not bypass `--host`/`--unit` filtering.
        let scoped_plain = status(&client, &["--host", "host-a", "--unit", "tester"]).await;
        assert!(scoped_plain["set"]["flight"].is_null());
        assert!(scoped_plain["set"]["closed"].as_array().unwrap().is_empty());

        // Under `--stalled` alone, host-a drops healthy sibling `builder` while keeping bad
        // `tester`, host-b (healthy flight) is dropped, and host-ts (bad timestamp) is kept.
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

        // `--unit builder --stalled` on host-a prunes the bad `tester` record, yet
        // `query_done` preserves pre-filter unreadability and still alerts `Host host-a: unreadable`.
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

    #[tokio::test(start_paused = true)]
    async fn stalled_isolates_healthy_flights_builds_overrides_left_units_and_restarts() {
        let (hub, _) = MemoryHub::scripted();
        let deploy = hub.connect("deploy");
        let rules = hub.connect("rules");

        // 1. Broken unit A (`alpha`) on host-a with `health.active` `broken-*` AND global
        //    `blocked: "unreadable host reports for host-z"` AND a pending `end` request for
        //    healthy installing flight `f-beta` (`beta`): none of those promote `f-beta`!
        // 2. Build `B_OLD` of `V_3` failed on `gamma` (`failed[V_3]`, `failed_builds: [B_OLD]`,
        //    `rollback: {version: V_3, build: B_OLD}`), while replacement build `B_NEW` of SAME
        //    version `V_3` is selected (and old `B_OLD` is in `waiting`): `gamma` is healthy!
        // 3. Build `B_BLD_1` of `V_2` failed on `delta`, and a healthy forced override `ov-delta`
        //    retries `B_BLD_1`: forced override bypasses `failed_builds`, so `delta` is healthy!
        // 4. Unit `epsilon` has a stalled ordinary ask for `V_3` AND an unrelated healthy
        //    queued override `ov-eps` for `V_4`: only the stalled `V_3` ask is kept!
        // 5. Removed ("left") unit `zeta` (`installed: null, build: ""`, historical reason)
        //    with wanted/stalled elsewhere is ignored by `--stalled`!
        // 6. Historical `"5": "Refused"` restart + active healthy hold 6 (`Waiting`) is NOT
        //    stalled; and on a host with stalled `alpha`, healthy hold 7 is filtered out of
        //    both `value["restarts"]` and `host["restarts"]`!
        let set = json!({
            "units": {
                "beta": {"version": V_2, "builds": {"linux-x86_64": B_DEPLOY}, "runs": {}},
                "gamma": {"version": V_3, "builds": {"linux-x86_64": B_NEW}, "runs": {}},
                "delta": {"version": V_2, "builds": {"linux-x86_64": B_BLD_1}, "runs": {}},
                "epsilon": {"version": V_3, "builds": {}, "runs": {}},
                "zeta": {"version": V_4, "builds": {}, "runs": {}}
            },
            "wanted": {
                "beta": V_2,
                "gamma": V_3,
                "delta": V_2,
                "epsilon": V_3,
                "zeta": V_4
            },
            "builds": {
                B_OLD: {
                    "unit": "gamma",
                    "version": V_3,
                    "platform": "linux-x86_64",
                    "without": [],
                    "passed": true,
                    "evidence": "doc.builder.build.old",
                    "seq": 1
                },
                B_NEW: {
                    "unit": "gamma",
                    "version": V_3,
                    "platform": "linux-x86_64",
                    "without": [],
                    "passed": true,
                    "evidence": "doc.builder.build.new",
                    "seq": 2
                }
            },
            "waiting": {B_OLD: B_RETRY},
            "flight": {
                "signed": {
                    "order": {
                        "id": "f-beta",
                        "unit": "beta",
                        "host": "host-a",
                        "version": V_2,
                        "prior": V_1,
                        "build": B_DEPLOY
                    },
                    "signer": "U1",
                    "signature": "00"
                },
                "prior_build": B_OLD,
                "platform": "linux-x86_64",
                "without": [],
                "force": null,
                "request": null
            },
            "blocked": "unreadable host reports for host-z",
            "asks": {
                "ov-delta": {
                    "unit": "delta",
                    "version": V_2,
                    "prior": null,
                    "signed": null,
                    "force": "ov-delta",
                    "builds": {"linux-x86_64": B_BLD_1},
                    "since": "20261225T000000Z"
                },
                "ask-eps": {
                    "unit": "epsilon",
                    "version": V_3,
                    "prior": null,
                    "signed": null,
                    "force": null,
                    "builds": {},
                    "since": "20261225T000000Z"
                },
                "ov-eps": {
                    "unit": "epsilon",
                    "version": V_4,
                    "prior": null,
                    "signed": null,
                    "force": "ov-eps",
                    "builds": {"linux-x86_64": B_BLD_2},
                    "since": "20261225T000100Z"
                }
            },
            "stalled": {
                "delta": format!("{B_BLD_1} failed before"),
                "epsilon": "missing verdict",
                "zeta": "missing build"
            },
            "ended": {},
            "ends": {
                "end-healthy": {
                    "host": "host-a",
                    "unit": "beta",
                    "flight": "f-beta",
                    "since": "20261225T000000Z",
                    "report": 1,
                    "state": "pending"
                }
            },
            "health": {
                "behind": {},
                "active": {"host-a": [format!("broken-{V_2}")]},
                "missing": []
            }
        });
        put_doc(&deploy, SET, set).await;

        let mut alpha_broken = unit_rec_build(V_1, V_0, B_OLD, "broken", Some(V_2));
        alpha_broken["reason"] = json!("helper crashed");
        let mut gamma_rec = unit_rec_build(V_1, V_0, B_BLD_1, "idle", None);
        gamma_rec["failed"] = json!({V_3: "old build failed"});
        gamma_rec["failed_builds"] = json!([B_OLD]);
        gamma_rec["rollback"] =
            json!({"version": V_3, "build": B_OLD, "reason": "old build failed"});
        gamma_rec["reason"] = json!("old build failed");
        let mut delta_rec = unit_rec_build(V_1, V_0, B_OLD, "idle", None);
        delta_rec["failed"] = json!({V_2: "prior fail"});
        delta_rec["failed_builds"] = json!([B_BLD_1]);
        delta_rec["rollback"] = json!({"version": V_2, "build": B_BLD_1, "reason": "prior fail"});
        let mut zeta_left = unit_rec(V_0, V_0, "idle", None);
        zeta_left["installed"] = Value::Null;
        zeta_left["reason"] = json!("old failure before removal");
        let host_a = json!({
            "running_version": "0.1.0",
            "updated_at": "20261225T000000Z",
            "active": {"f-beta": "installing"},
            "blocked": null,
            "platform": "linux-x86_64",
            "units": {
                "alpha": alpha_broken,
                "beta": unit_rec_build(V_1, V_0, B_OLD, "installing", Some(V_2)),
                "gamma": gamma_rec,
                "delta": delta_rec,
                "epsilon": unit_rec_build(V_1, V_0, B_OLD, "idle", None),
                "zeta": zeta_left
            },
            "restarts": {"7": {"Waiting": "20261225T000000Z"}}
        });
        put_doc(&deploy, "doc.deploy.host.host-a", host_a).await;

        // host-r has historical refused hold 5 (already cleared, with stale refused_clears)
        // and active healthy hold 6.
        let host_r = json!({
            "running_version": "0.1.0",
            "updated_at": "20261225T000000Z",
            "active": {},
            "blocked": null,
            "platform": "linux-x86_64",
            "units": {
                "beta": unit_rec_build(V_2, V_1, B_DEPLOY, "idle", None)
            },
            "restarts": {
                "5": "Refused",
                "6": {"Waiting": "20261225T000000Z"}
            },
            "refused_clears": {"5": 2}
        });
        put_doc(&deploy, "doc.deploy.host.host-r", host_r).await;
        put_doc(&deploy, "doc.deploy.host.host-z", json!({"corrupt": true})).await;

        put_doc(
            &rules,
            RULES,
            json!({
                "dispatch_hold": {
                    "next": 8,
                    "holds": [
                        {
                            "id": 6,
                            "host": "host-r",
                            "restart": true,
                            "reason": "kernel",
                            "by": "deploy",
                            "at": "20261225T000000Z"
                        },
                        {
                            "id": 7,
                            "host": "host-a",
                            "restart": true,
                            "reason": "kernel",
                            "by": "deploy",
                            "at": "20261225T000000Z"
                        }
                    ]
                }
            }),
        )
        .await;

        let client = hub.connect("operator");
        let s = status(&client, &["--stalled"]).await;

        // Healthy flight `f-beta`, its pending end `end-healthy`, same-version replacement
        // `gamma` (+ old waiting `B_OLD`), forced-override retry `delta` (`ov-delta`),
        // unrelated healthy override `ov-eps`, left unit `zeta`, and healthy restarts 6 & 7
        // are ALL dropped!
        assert!(s["set"]["flight"].is_null());
        assert_eq!(
            s["set"]["blocked"],
            json!("unreadable host reports for host-z")
        );
        assert!(keys(&s["set"]["ends"]).is_empty());
        assert!(keys(&s["set"]["waiting"]).is_empty());
        assert_eq!(keys(&s["set"]["asks"]), vec!["ask-eps"]);
        assert_eq!(
            keys(&s["hosts"]),
            vec!["doc.deploy.host.host-a", "doc.deploy.host.host-z"]
        );
        assert_eq!(
            keys(&s["hosts"]["doc.deploy.host.host-a"]["units"]),
            vec!["alpha", "epsilon"]
        );
        assert!(keys(&s["hosts"]["doc.deploy.host.host-a"]["restarts"]).is_empty());
        assert!(keys(&s["restarts"]).is_empty());
        assert!(render(&s).contains("Restarts: none"));

        // `--unit beta --stalled` drops healthy flight `f-beta` completely (not promoted by
        // sibling broken `alpha`, pending end, or global unreadable host-z).
        let beta_s = status(&client, &["--unit", "beta", "--stalled"]).await;
        assert!(keys(&beta_s["hosts"]).is_empty());
        assert!(beta_s["set"]["flight"].is_null());
        assert!(beta_s["set"]["blocked"].is_null());
        assert_eq!(render(&beta_s), NONE_TEXT);

        // `--host host-r --stalled` does NOT mistake historical refused hold 5 (or stale
        // refused_clears for cleared hold 5) for active healthy hold 6.
        let r_s = status(&client, &["--host", "host-r", "--stalled"]).await;
        assert!(keys(&r_s["hosts"]).is_empty());
        assert!(keys(&r_s["restarts"]).is_empty());
        assert_eq!(render(&r_s), NONE_TEXT);

        // `--unit zeta --stalled` does NOT reintroduce a removed ("left") unit via `set.stalled`.
        let zeta_s = status(&client, &["--unit", "zeta", "--stalled"]).await;
        assert!(keys(&zeta_s["hosts"]).is_empty());
        assert!(keys(&zeta_s["set"]["stalled"]).is_empty());
        assert_eq!(render(&zeta_s), NONE_TEXT);
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_preserves_ambiguous_signed_stall_under_host_and_drops_settled_signed() {
        let (hub, _) = MemoryHub::scripted();
        let deploy = hub.connect("deploy");
        let set = json!({
            "units": {},
            "wanted": {"builder": V_A, "tester": V_A},
            "asks": {
                "s1": {
                    "unit": "builder",
                    "version": V_B,
                    "prior": V_A,
                    "signed": {
                        "order": {
                            "id": "ord-a",
                            "unit": "builder",
                            "host": "host-a",
                            "version": V_B,
                            "prior": V_A,
                            "build": B_BLD_2
                        },
                        "signer": "U1",
                        "signature": "00"
                    },
                    "force": null,
                    "builds": {},
                    "since": "20261225T000000Z"
                },
                "s2": {
                    "unit": "builder",
                    "version": V_B,
                    "prior": V_A,
                    "signed": {
                        "order": {
                            "id": "ord-b",
                            "unit": "builder",
                            "host": "host-b",
                            "version": V_B,
                            "prior": V_A,
                            "build": B_MAC_1
                        },
                        "signer": "U1",
                        "signature": "00"
                    },
                    "force": null,
                    "builds": {},
                    "since": "20261225T000000Z"
                },
                "s-settled": {
                    "unit": "tester",
                    "version": V_B,
                    "prior": V_A,
                    "signed": {
                        "order": {
                            "id": "ord-t",
                            "unit": "tester",
                            "host": "host-a",
                            "version": V_B,
                            "prior": V_A,
                            "build": B_NEW
                        },
                        "signer": "U1",
                        "signature": "00"
                    },
                    "force": null,
                    "builds": {},
                    "since": "20261225T000000Z"
                }
            },
            "stalled": {"builder": "signed wait", "tester": "stale signed stall"},
            "stalled_orders": {"builder": V_B, "tester": V_B},
            "flight": null,
            "ended": {},
            "ends": {}
        });
        put_doc(&deploy, SET, set).await;

        let host_a = json!({
            "running_version": "0.1.0",
            "updated_at": "20261225T000000Z",
            "active": {},
            "blocked": null,
            "platform": "linux-x86_64",
            "units": {
                "builder": unit_rec_build(V_A, V_0, B_BLD_1, "idle", None),
                "tester": unit_rec_build(V_B, V_A, B_NEW, "idle", None)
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
                "builder": unit_rec_build(V_A, V_0, B_OLD, "idle", None)
            },
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-b", host_b).await;

        let client = hub.connect("operator");

        // `--host host-a --stalled` preserves in-scope `s1`, `host-a`'s `builder`, and the
        // ambiguity row without assigning "signed wait" to `s1` or `host-a`, AND drops
        // `tester` whose single signed target `(V_B, B_NEW)` is already installed!
        let done = query_done(
            &client,
            &StatusFilter::parse(&["--host", "host-a", "--stalled"]).unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(keys(&done.value["set"]["asks"]), vec!["s1"]);
        assert_eq!(keys(&done.value["set"]["stalled"]), vec!["builder"]);
        assert_eq!(
            keys(&done.value["hosts"]["doc.deploy.host.host-a"]["units"]),
            vec!["builder"]
        );
        let amb = "ambiguous (host-a, host-b): signed wait";
        assert!(done.text.contains(amb), "{}", done.text);
        let s1_line = find_line(&done.text, "signed  s1");
        assert!(!s1_line.contains("signed wait"), "{s1_line}");
        let ha_line = find_line(&done.text, "host-a  builder");
        assert!(!ha_line.contains("signed wait"), "{ha_line}");
        assert!(!done.text.contains("tester"), "{}", done.text);

        // Plain `--host host-a` (without `--stalled`) keeps legacy single-signed-stall
        // behavior for `tester`.
        let plain_a = status(&client, &["--host", "host-a"]).await;
        assert_eq!(keys(&plain_a["set"]["stalled"]), vec!["tester"]);
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_handles_overrides_shared_waits_sibling_unreadable_behind_and_blocked_scope() {
        let (hub, _) = MemoryHub::scripted();
        let deploy = hub.connect("deploy");
        let r_run = "20261225-001000-aa0001";
        let set = json!({
            "units": {
                "deploy": {"version": V_2, "builds": {"linux-x86_64": B_DEPLOY}, "runs": {}},
                "epsilon": {"version": V_3, "builds": {"linux-x86_64": B_BLD_1}, "runs": {}},
                "ovrun": {"version": V_1, "builds": {}, "runs": {}},
                "ovdiff": {"version": V_3, "builds": {}, "runs": {}},
                "shared": {"version": V_2, "builds": {"linux-x86_64": B_NEW}, "runs": {}},
                "builder": {"version": V_A, "builds": {"linux-x86_64": B_BLD_2}, "runs": {}},
                "tester": {"version": V_2, "builds": {"linux-x86_64": B_MAC_1}, "runs": {}}
            },
            "wanted": {
                "deploy": V_2,
                "epsilon": V_3,
                "ovrun": V_1,
                "ovdiff": V_3,
                "shared": V_2,
                "builder": V_A,
                "tester": V_2
            },
            "builds": {
                B_OLD: {
                    "unit": "ovrun",
                    "version": V_2,
                    "platform": "linux-x86_64",
                    "without": [],
                    "passed": true,
                    "evidence": "doc.builder.build.ovrun",
                    "seq": 1
                },
                B_NEW: {
                    "unit": "shared",
                    "version": V_2,
                    "platform": "linux-x86_64",
                    "without": [],
                    "passed": true,
                    "evidence": "doc.builder.build.shared",
                    "seq": 2
                }
            },
            "runs": {B_OLD: r_run},
            "waiting": {r_run: r_run, B_NEW: B_RETRY},
            "flight": {
                "signed": {
                    "order": {
                        "id": "f-dep",
                        "unit": "deploy",
                        "host": "host-b",
                        "version": V_2,
                        "prior": V_1,
                        "build": B_DEPLOY
                    },
                    "signer": "U1",
                    "signature": "00"
                },
                "prior_build": B_OLD,
                "platform": "linux-x86_64",
                "without": [],
                "force": null,
                "request": null
            },
            "blocked": "unreadable host reports for host-ab, host-a",
            "asks": {
                "ov-eps-v4": {
                    "unit": "epsilon",
                    "version": V_4,
                    "prior": null,
                    "signed": null,
                    "force": "ov-eps-v4",
                    "builds": {"linux-x86_64": B_BLD_2},
                    "since": "20261225T000000Z"
                },
                "ov-run-only": {
                    "unit": "ovrun",
                    "version": V_2,
                    "prior": null,
                    "signed": null,
                    "force": "ov-run-only",
                    "builds": {"linux-x86_64": B_OLD},
                    "since": "20261225T000000Z"
                },
                "ov-diff-stalled": {
                    "unit": "ovdiff",
                    "version": V_4,
                    "prior": null,
                    "signed": null,
                    "force": "ov-diff-stalled",
                    "put_back": 5,
                    "builds": {"linux-x86_64": B_BLD_2},
                    "since": "20261225T000000Z"
                },
                "s-shared": {
                    "unit": "shared",
                    "version": V_2,
                    "prior": V_1,
                    "signed": {
                        "order": {
                            "id": "ord-sh",
                            "unit": "shared",
                            "host": "host-gone",
                            "version": V_2,
                            "prior": V_1,
                            "build": B_NEW
                        },
                        "signer": "U1",
                        "signature": "00"
                    },
                    "force": null,
                    "builds": {},
                    "since": "20261225T000000Z"
                },
                "ov-builder": {
                    "unit": "builder",
                    "version": V_B,
                    "prior": null,
                    "signed": null,
                    "force": "ov-builder",
                    "builds": {"linux-x86_64": B_BLD_1},
                    "since": "20261225T000000Z"
                }
            },
            "stalled": {
                "epsilon": "missing verdict",
                "ovdiff": "override build missing"
            },
            "ended": {},
            "ends": {},
            "health": {
                "behind": {},
                "active": {"host-beh": [format!("behind-{V_A}")]},
                "missing": []
            }
        });
        put_doc(&deploy, SET, set).await;

        // host-a has epsilon ALREADY settled on wanted (V_3, B_BLD_1) + healthy V_4 override,
        // ovrun with healthy override whose test run r_run is held (not build B_OLD),
        // ovdiff needing both ordinary V_3 and stalled put_back override V_4,
        // and shared lagging on ordinary build B_NEW (which is also targeted by s-shared on host-gone).
        let host_a = json!({
            "running_version": "0.1.0",
            "updated_at": "20261225T000000Z",
            "active": {},
            "blocked": null,
            "platform": "linux-x86_64",
            "units": {
                "epsilon": unit_rec_build(V_3, V_2, B_BLD_1, "idle", None),
                "ovrun": unit_rec_build(V_1, V_0, B_BLD_1, "idle", None),
                "ovdiff": unit_rec_build(V_1, V_0, B_BLD_1, "idle", None),
                "shared": unit_rec_build(V_1, V_0, B_BLD_1, "idle", None)
            },
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-a", host_a).await;

        // host-b has a healthy installing flight f-dep for `deploy` AND a malformed sibling
        // `bad-sib` record; `bad-sib` must NOT promote healthy flight `f-dep` to stalled.
        let host_b = json!({
            "running_version": "0.1.0",
            "updated_at": "20261225T000000Z",
            "active": {"f-dep": "installing"},
            "blocked": null,
            "platform": "linux-x86_64",
            "units": {
                "deploy": unit_rec_build(V_1, V_0, B_BLD_1, "installing", Some(V_2)),
                "bad-sib": {"state": "bogus"}
            },
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-b", host_b).await;

        // host-beh has `behind-*`, settled `builder` (V_A == wanted) with healthy override
        // `ov-builder` (V_B), and lagging `tester` (V_1 != V_2).
        let host_beh = json!({
            "running_version": "0.1.0",
            "updated_at": "20261225T000000Z",
            "active": {},
            "blocked": null,
            "platform": "linux-x86_64",
            "units": {
                "builder": unit_rec_build(V_A, V_0, B_BLD_2, "idle", None),
                "tester": unit_rec_build(V_1, V_0, B_BLD_1, "idle", None)
            },
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-beh", host_beh).await;

        let client = hub.connect("operator");

        // 1. epsilon (settled on V_3 + healthy V_4 override) and ovrun (only test run held,
        //    not build) are dropped; ovdiff (put_back=5 override on V_4) and shared (ordinary
        //    rollout sharing held build B_NEW with signed ask on host-gone) are kept!
        //    Also `blocked` is scoped to whole host name `host-a` (not `host-ab`).
        let a_s = status(&client, &["--host", "host-a", "--stalled"]).await;
        assert_eq!(
            keys(&a_s["hosts"]["doc.deploy.host.host-a"]["units"]),
            vec!["ovdiff", "shared"]
        );
        assert_eq!(keys(&a_s["set"]["asks"]), vec!["ov-diff-stalled"]);
        assert_eq!(keys(&a_s["set"]["waiting"]), vec![B_NEW]);
        assert_eq!(
            a_s["set"]["blocked"],
            json!("unreadable host reports for host-a")
        );

        // 2. `--host host-gone --stalled` retains both the unreported signed ask `s-shared`
        //    AND its held retry `B_NEW` in `waiting`, and clears `blocked` (neither host-ab
        //    nor host-a matches host-gone).
        let gone_s = status(&client, &["--host", "host-gone", "--stalled"]).await;
        assert_eq!(keys(&gone_s["set"]["asks"]), vec!["s-shared"]);
        assert_eq!(keys(&gone_s["set"]["waiting"]), vec![B_NEW]);
        assert!(gone_s["set"]["blocked"].is_null());

        // 3. `--host host-b --unit deploy --stalled` does NOT promote healthy flight `f-dep`
        //    despite malformed sibling `bad-sib`, while still alerting `Host host-b: unreadable`.
        let dep_b = query_done(
            &client,
            &StatusFilter::parse(&["--host", "host-b", "--unit", "deploy", "--stalled"]).unwrap(),
        )
        .await
        .unwrap();
        assert!(dep_b.value["set"]["flight"].is_null());
        assert!(keys(&dep_b.value["hosts"]["doc.deploy.host.host-b"]["units"]).is_empty());
        assert!(
            dep_b.text.contains("Host host-b: unreadable"),
            "{}",
            dep_b.text
        );

        // 4. `--unit builder --stalled` drops `host-beh` even though `builder` has a healthy
        //    override for `V_B`, because `builder` is already on `wanted` (`V_A`).
        let bld_s = status(&client, &["--unit", "builder", "--stalled"]).await;
        assert!(keys(&bld_s["hosts"]).is_empty());
        assert!(keys(&bld_s["set"]["asks"]).is_empty());
        assert_eq!(render(&bld_s), NONE_TEXT);

        // 5. Whole-host matching on `blocked`: `--host host-a` must NOT match `"host-ab"` alone.
        let doc = get_doc(&deploy, SET).await;
        let mut only_ab = doc.value;
        only_ab["blocked"] = json!("unreadable host reports for host-ab");
        update_doc(&deploy, SET, only_ab, doc.revision).await;
        let a_ab = status(&client, &["--host", "host-a", "--stalled"]).await;
        assert!(a_ab["set"]["blocked"].is_null());
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_handles_active_forced_flights_multiplatform_overrides_unadmitted_shared_and_left_asks()
     {
        let (hub, _) = MemoryHub::scripted();
        let deploy = hub.connect("deploy");
        let r_run = "20261225-001000-aa0001";

        // Part 1: Previously deferred override (`put_back: 5`) that has started a healthy
        // active forced flight on host-a with held release test run `r_run` (not build `B_OLD`).
        // Both the deferred `put_back` AND the held test run must be ignored for the active
        // healthy forced flight!
        let set_active_ov = json!({
            "units": {
                "ovrun": {"version": V_1, "builds": {}, "runs": {}}
            },
            "wanted": {"ovrun": V_1},
            "builds": {
                B_OLD: {
                    "unit": "ovrun",
                    "version": V_2,
                    "platform": "linux-x86_64",
                    "without": [],
                    "passed": true,
                    "evidence": "doc.builder.build.ovrun",
                    "seq": 1
                }
            },
            "runs": {B_OLD: r_run},
            "waiting": {r_run: r_run},
            "flight": {
                "signed": {
                    "order": {
                        "id": "f-ov",
                        "unit": "ovrun",
                        "host": "host-a",
                        "version": V_2,
                        "prior": V_1,
                        "build": B_OLD
                    },
                    "signer": "U1",
                    "signature": "00"
                },
                "prior_build": B_BLD_1,
                "platform": "linux-x86_64",
                "without": [],
                "force": "ov-active",
                "request": "ov-active"
            },
            "asks": {
                "ov-active": {
                    "unit": "ovrun",
                    "version": V_2,
                    "prior": null,
                    "signed": null,
                    "force": "ov-active",
                    "put_back": 5,
                    "builds": {"linux-x86_64": B_OLD},
                    "since": "20261225T000100Z"
                }
            },
            "ended": {},
            "ends": {}
        });
        put_doc(&deploy, SET, set_active_ov).await;
        let host_a = json!({
            "running_version": "0.1.0",
            "updated_at": "20261225T000000Z",
            "active": {"f-ov": "installing"},
            "blocked": null,
            "platform": "linux-x86_64",
            "units": {
                "ovrun": unit_rec_build(V_1, V_0, B_BLD_1, "installing", Some(V_2))
            },
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-a", host_a).await;

        let client = hub.connect("operator");
        let active_s = status(&client, &["--stalled"]).await;
        assert!(active_s["set"]["flight"].is_null());
        assert!(keys(&active_s["set"]["asks"]).is_empty());
        assert!(keys(&active_s["set"]["waiting"]).is_empty());
        assert!(keys(&active_s["hosts"]).is_empty());
        assert_eq!(render(&active_s), NONE_TEXT);

        // Part 2:
        // - Two-platform override `ov-multi`: Linux host-lin is settled on B_BLD_1, macOS
        //   host-mac is lagging and its B_MAC_1 is clear, while Linux B_BLD_1 is held in
        //   `waiting` (blocking the entire override fleet-wide!).
        // - Unadmitted shared build `B_NEW` (NO entry in `set.units` for `shared`!):
        //   `wanted["shared"] = V_2`, `builds[B_NEW]`, signed ask for `host-gone`, and
        //   `waiting[B_NEW]` -> lagging `host-lin` keeps `shared` and `waiting[B_NEW]`.
        // - Removed ("left") unit `zeta` with a queued `put_back=5` override `ov-zeta` ->
        //   dropped completely (NOT reintroduced via no-running-host fallback).
        // - Unhosted unit `ghost` with unrelated cancellation on `B_OLD` and fresh override
        //   `ov-ghost` on `B_BLD_2` -> fresh override is NOT flagged stalled.
        let set_p2 = json!({
            "units": {
                "multi": {"version": V_2, "builds": {"linux-x86_64": B_BLD_1}, "runs": {}}
            },
            "wanted": {
                "multi": V_2,
                "shared": V_2,
                "zeta": V_4,
                "ghost": V_3
            },
            "builds": {
                B_BLD_1: {
                    "unit": "multi",
                    "version": V_2,
                    "platform": "linux-x86_64",
                    "without": [],
                    "passed": true,
                    "evidence": "doc.builder.build.mlin",
                    "seq": 1
                },
                B_MAC_1: {
                    "unit": "multi",
                    "version": V_2,
                    "platform": "macos-arm64",
                    "without": [],
                    "passed": true,
                    "evidence": "doc.builder.build.mmac",
                    "seq": 2
                },
                B_NEW: {
                    "unit": "shared",
                    "version": V_2,
                    "platform": "linux-x86_64",
                    "without": [],
                    "passed": true,
                    "evidence": "doc.builder.build.shared",
                    "seq": 3
                },
                B_OLD: {
                    "unit": "ghost",
                    "version": V_2,
                    "platform": "linux-x86_64",
                    "without": [],
                    "passed": true,
                    "evidence": "doc.builder.build.ghost",
                    "seq": 4
                }
            },
            "waiting": {B_BLD_1: B_RETRY, B_NEW: B_RETRY},
            "asks": {
                "ov-multi": {
                    "unit": "multi",
                    "version": V_2,
                    "prior": null,
                    "signed": null,
                    "force": "ov-multi",
                    "builds": {"linux-x86_64": B_BLD_1, "macos-arm64": B_MAC_1},
                    "since": "20261225T000000Z"
                },
                "s-shared": {
                    "unit": "shared",
                    "version": V_2,
                    "prior": V_1,
                    "signed": {
                        "order": {
                            "id": "ord-sh",
                            "unit": "shared",
                            "host": "host-gone",
                            "version": V_2,
                            "prior": V_1,
                            "build": B_NEW
                        },
                        "signer": "U1",
                        "signature": "00"
                    },
                    "force": null,
                    "builds": {},
                    "since": "20261225T000000Z"
                },
                "ov-zeta": {
                    "unit": "zeta",
                    "version": V_4,
                    "prior": null,
                    "signed": null,
                    "force": "ov-zeta",
                    "put_back": 5,
                    "builds": {"linux-x86_64": B_BLD_2},
                    "since": "20261225T000000Z"
                },
                "ov-ghost": {
                    "unit": "ghost",
                    "version": V_3,
                    "prior": null,
                    "signed": null,
                    "force": "ov-ghost",
                    "builds": {"linux-x86_64": B_BLD_2},
                    "since": "20261225T000000Z"
                }
            },
            "stalled": {
                "multi": "missing verdict",
                "shared": "waiting for fresh proof",
                "zeta": "missing build"
            },
            "cancelled": {
                "ghost": {"build": B_OLD, "order": 1, "reason": "interrupted"}
            },
            "flight": null,
            "ended": {},
            "ends": {}
        });
        let doc = get_doc(&deploy, SET).await;
        update_doc(&deploy, SET, set_p2, doc.revision).await;

        let ha_doc = get_doc(&deploy, "doc.deploy.host.host-a").await;
        del_doc(&deploy, "doc.deploy.host.host-a", ha_doc.revision).await;

        let mut zeta_left = unit_rec(V_0, V_0, "idle", None);
        zeta_left["installed"] = Value::Null;
        let host_lin = json!({
            "running_version": "0.1.0",
            "updated_at": "20261225T000000Z",
            "active": {},
            "blocked": null,
            "platform": "linux-x86_64",
            "units": {
                "multi": unit_rec_build(V_2, V_1, B_BLD_1, "idle", None),
                "shared": unit_rec_build(V_1, V_0, B_OLD, "idle", None),
                "zeta": zeta_left
            },
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-lin", host_lin).await;

        let host_mac = json!({
            "running_version": "0.1.0",
            "updated_at": "20261225T000000Z",
            "active": {},
            "blocked": null,
            "platform": "macos-arm64",
            "units": {
                "multi": unit_rec_build(V_1, V_0, B_OLD, "idle", None)
            },
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-mac", host_mac).await;

        // Multi-platform override blocked by Linux build B_BLD_1 stays visible on lagging
        // macOS host-mac (both fleet view and `--host host-mac --stalled`), while settled
        // Linux host-lin drops `multi`.
        let fleet_m = status(&client, &["--unit", "multi", "--stalled"]).await;
        assert_eq!(keys(&fleet_m["hosts"]), vec!["doc.deploy.host.host-mac"]);
        assert_eq!(keys(&fleet_m["set"]["asks"]), vec!["ov-multi"]);
        assert_eq!(keys(&fleet_m["set"]["waiting"]), vec![B_BLD_1]);
        assert_eq!(keys(&fleet_m["set"]["stalled"]), vec!["multi"]);

        let mac_m = status(
            &client,
            &["--host", "host-mac", "--unit", "multi", "--stalled"],
        )
        .await;
        assert_eq!(keys(&mac_m["hosts"]), vec!["doc.deploy.host.host-mac"]);
        assert_eq!(keys(&mac_m["set"]["asks"]), vec!["ov-multi"]);
        assert_eq!(keys(&mac_m["set"]["waiting"]), vec![B_BLD_1]);

        let lin_m = status(
            &client,
            &["--host", "host-lin", "--unit", "multi", "--stalled"],
        )
        .await;
        assert!(keys(&lin_m["hosts"]).is_empty());
        assert_eq!(render(&lin_m), NONE_TEXT);

        // Unadmitted shared build B_NEW (no `set.units["shared"]`) is NOT suppressed by
        // `s-shared` on host-gone: `--host host-lin --unit shared --stalled` retains both
        // `shared` and `waiting[B_NEW]`.
        let lin_sh = status(
            &client,
            &["--host", "host-lin", "--unit", "shared", "--stalled"],
        )
        .await;
        assert_eq!(keys(&lin_sh["hosts"]), vec!["doc.deploy.host.host-lin"]);
        assert_eq!(keys(&lin_sh["set"]["stalled"]), vec!["shared"]);
        assert_eq!(keys(&lin_sh["set"]["waiting"]), vec![B_NEW]);

        // Removed ("left") `zeta` with `put_back=5` override `ov-zeta` is dropped completely.
        let z_s = status(&client, &["--unit", "zeta", "--stalled"]).await;
        assert!(keys(&z_s["hosts"]).is_empty());
        assert!(keys(&z_s["set"]["asks"]).is_empty());
        assert!(keys(&z_s["set"]["stalled"]).is_empty());
        assert_eq!(render(&z_s), NONE_TEXT);

        // Unhosted `ghost` with unrelated cancellation on `B_OLD` does NOT retain fresh
        // override `ov-ghost` targeting `B_BLD_2`.
        let g_s = status(&client, &["--unit", "ghost", "--stalled"]).await;
        assert!(keys(&g_s["set"]["asks"]).is_empty());

        // Part 3 (newer complete build supersedes held older build for `shared`):
        // Add newer complete Linux build `B_BLD_2` (`seq: 4`, `without: []`) and install it
        // on `host-lin`, remove `stalled.shared`, and keep `B_NEW` (`seq: 3`) held for
        // `host-gone`. `--host host-lin --unit shared --stalled` drops the settled unit and B_NEW!
        let doc = get_doc(&deploy, SET).await;
        let mut newer_set = doc.value;
        newer_set["builds"][B_BLD_2] = json!({
            "unit": "shared",
            "version": V_2,
            "platform": "linux-x86_64",
            "without": [],
            "passed": true,
            "evidence": "doc.builder.build.shared2",
            "seq": 4
        });
        newer_set["stalled"]
            .as_object_mut()
            .unwrap()
            .remove("shared");
        update_doc(&deploy, SET, newer_set, doc.revision).await;

        let hl_doc = get_doc(&deploy, "doc.deploy.host.host-lin").await;
        let mut hl_val = hl_doc.value;
        hl_val["units"]["shared"] = unit_rec_build(V_2, V_1, B_BLD_2, "idle", None);
        update_doc(&deploy, "doc.deploy.host.host-lin", hl_val, hl_doc.revision).await;

        let lin_settled = status(
            &client,
            &["--host", "host-lin", "--unit", "shared", "--stalled"],
        )
        .await;
        assert!(keys(&lin_settled["hosts"]).is_empty());
        assert!(keys(&lin_settled["set"]["waiting"]).is_empty());
        assert_eq!(render(&lin_settled), NONE_TEXT);

        // Part 4 (cross-host `--host B --stalled` with active `put_back` override on host A,
        // plus two overrides sharing Linux build/version where the second pins a held macOS build):
        let set_p4 = json!({
            "units": {
                "ovrun": {"version": V_1, "builds": {}, "runs": {}}
            },
            "wanted": {"ovrun": V_1},
            "builds": {
                B_OLD: {
                    "unit": "ovrun",
                    "version": V_2,
                    "platform": "linux-x86_64",
                    "without": [],
                    "passed": true,
                    "evidence": "doc.builder.build.ovlin",
                    "seq": 1
                },
                B_MAC_1: {
                    "unit": "ovrun",
                    "version": V_2,
                    "platform": "macos-arm64",
                    "without": [],
                    "passed": true,
                    "evidence": "doc.builder.build.ovmac1",
                    "seq": 2
                },
                B_BLD_2: {
                    "unit": "ovrun",
                    "version": V_2,
                    "platform": "macos-arm64",
                    "without": [],
                    "passed": true,
                    "evidence": "doc.builder.build.ovmac2",
                    "seq": 3
                }
            },
            "waiting": {},
            "flight": {
                "signed": {
                    "order": {
                        "id": "f-ov1",
                        "unit": "ovrun",
                        "host": "host-a",
                        "version": V_2,
                        "prior": V_1,
                        "build": B_OLD
                    },
                    "signer": "U1",
                    "signature": "00"
                },
                "prior_build": B_BLD_1,
                "platform": "linux-x86_64",
                "without": [],
                "force": "ov-1",
                "request": "ov-1"
            },
            "asks": {
                "ov-1": {
                    "unit": "ovrun",
                    "version": V_2,
                    "prior": null,
                    "signed": null,
                    "force": "ov-1",
                    "put_back": 5,
                    "builds": {"linux-x86_64": B_OLD, "macos-arm64": B_MAC_1},
                    "since": "20261225T000100Z"
                }
            },
            "ended": {},
            "ends": {}
        });
        let doc = get_doc(&deploy, SET).await;
        update_doc(&deploy, SET, set_p4, doc.revision).await;

        let ha_p4 = json!({
            "running_version": "0.1.0",
            "updated_at": "20261225T000000Z",
            "active": {"f-ov1": "installing"},
            "blocked": null,
            "platform": "linux-x86_64",
            "units": {
                "ovrun": unit_rec_build(V_1, V_0, B_BLD_1, "installing", Some(V_2))
            },
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-a", ha_p4).await;
        let hb_p4 = json!({
            "running_version": "0.1.0",
            "updated_at": "20261225T000000Z",
            "active": {},
            "blocked": null,
            "platform": "macos-arm64",
            "units": {
                "ovrun": unit_rec_build(V_1, V_0, B_BLD_1, "idle", None)
            },
            "restarts": {}
        });
        put_doc(&deploy, "doc.deploy.host.host-b", hb_p4).await;

        // Under `--host host-b --stalled`, unqueried `host-a`'s healthy active flight `f-ov1`
        // must NOT look missing or re-expose historical `put_back=5` on `ov-1`.
        let b_p4 = status(&client, &["--host", "host-b", "--stalled"]).await;
        assert!(keys(&b_p4["hosts"]).is_empty());
        assert!(keys(&b_p4["set"]["asks"]).is_empty());
        assert_eq!(render(&b_p4), NONE_TEXT);

        // Add second override `ov-2` sharing Linux build `B_OLD` and `V_2` with `ov-1` but
        // pinning a held macOS build `B_BLD_2`: `--host host-a --stalled` drops active `ov-1`
        // while keeping blocked `ov-2`, `host-a`'s `ovrun`, and `waiting[B_BLD_2]`.
        let doc = get_doc(&deploy, SET).await;
        let mut two_ov = doc.value;
        two_ov["waiting"] = json!({B_BLD_2: B_RETRY});
        two_ov["asks"]["ov-2"] = json!({
            "unit": "ovrun",
            "version": V_2,
            "prior": null,
            "signed": null,
            "force": "ov-2",
            "builds": {"linux-x86_64": B_OLD, "macos-arm64": B_BLD_2},
            "since": "20261225T000200Z"
        });
        update_doc(&deploy, SET, two_ov, doc.revision).await;

        let a_two = status(&client, &["--host", "host-a", "--stalled"]).await;
        assert_eq!(keys(&a_two["set"]["asks"]), vec!["ov-2"]);
        assert_eq!(keys(&a_two["set"]["waiting"]), vec![B_BLD_2]);
        assert_eq!(
            keys(&a_two["hosts"]["doc.deploy.host.host-a"]["units"]),
            vec!["ovrun"]
        );
    }
}
