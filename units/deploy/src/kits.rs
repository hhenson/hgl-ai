//! The kit in each installed build, for deploy status. Display only: nothing is decided by it.
use super::*;
use futures::future::join_all;
use hgl_ai_kit::{clock::parse_stamp, hub::is_head};

/// Build records read at once.
const READS: usize = 8;

/// What the build records say of each unit that is installed on `hosts`, by host and unit:
/// `commit`, `time` and `age_seconds` of the kit, or why it is `unknown`.
/// A record that cannot be read fails no status.
pub(crate) async fn installed(h: &dyn Hub, hosts: &Value) -> Value {
    let ids: Set<&str> = units(hosts)
        .filter_map(|(_, _, rec)| rec["build"].as_str())
        .filter(|id| build_id(id))
        .collect();
    let ids: Vec<&str> = ids.into_iter().collect();
    let mut records = Map::new();
    // The same answer awaits every other read.
    let mut stopped = None;
    for some in ids.chunks(READS) {
        let reads = some.iter().map(|id| async move {
            let key = format!("doc.builder.build.{id}");
            (*id, h.doc_get(&key).await)
        });
        for (id, read) in join_all(reads).await {
            let record = read.map_err(|e| {
                let why = format!("cannot read the build records: {e}");
                if matches!(e, HubError::Denied { .. } | HubError::Unreachable { .. }) {
                    stopped = Some(why.clone());
                }
                why
            });
            records.insert(id, record.map(|d| d.map(|d| d.value)));
        }
        if stopped.is_some() {
            break;
        }
    }
    let now = h.clock().now();
    let mut kits: Map<&str, Map<&str, Value>> = Map::new();
    for (host, unit, rec) in units(hosts) {
        let id = rec["build"].as_str().unwrap_or_default();
        let kit = match records.get(id) {
            Some(Ok(Some(record))) => of_record(record, id, unit, &rec["installed"]),
            Some(Ok(None)) => Err(format!("no record of build {id}")),
            Some(Err(why)) => Err(why.clone()),
            None if !build_id(id) => Err("the host names no build".into()),
            None => Err(stopped.clone().unwrap_or_default()),
        };
        let kit = match kit {
            Ok((commit, time)) => json!({
                "commit": commit,
                "time": utc_stamp(time),
                // The clock here can be behind the one that made the commit.
                "age_seconds": (now - time).num_seconds().max(0),
            }),
            Err(why) => json!({"unknown": why}),
        };
        kits.entry(host).or_default().insert(unit, kit);
    }
    json!(kits)
}

/// Each installed unit: its host, its name and its record there.
fn units(hosts: &Value) -> impl Iterator<Item = (&str, &str, &Value)> {
    let hosts = hosts.as_object().into_iter().flatten();
    hosts.flat_map(|(key, host)| {
        let name = status::host_name(key);
        let units = host["units"].as_object().into_iter().flatten();
        units
            .filter(|(_, rec)| rec["installed"].is_string())
            .map(move |(unit, rec)| (name, unit.as_str(), rec))
    })
}

fn of_record(
    record: &Value,
    id: &str,
    unit: &str,
    installed: &Value,
) -> Result<(String, hgl_ai_kit::clock::Time), String> {
    if record["id"] != id || record["unit"] != unit || record["version"] != *installed {
        return Err(format!("build {id} is not of the installed version"));
    }
    let kit = &record["kit"];
    if kit.is_null() {
        return Err(format!("the record of build {id} names no kit"));
    }
    let commit = kit["commit"].as_str().filter(|c| is_head(c));
    let time = kit["time"].as_str().and_then(parse_stamp);
    commit
        .map(String::from)
        .zip(time)
        .ok_or_else(|| format!("the record of build {id} has an invalid kit"))
}

/// The cells `KIT` and `KIT-AGE` of an installed unit.
pub(crate) fn cells(kit: &Value) -> [String; 2] {
    match (kit["commit"].as_str(), kit["age_seconds"].as_u64()) {
        (commit @ Some(_), Some(seconds)) => [status::short_ver(commit), age(seconds)],
        _ => ["unknown".into(), "unknown".into()],
    }
}

/// In whole minutes below an hour, hours below two days, and days from there.
fn age(seconds: u64) -> String {
    const HOUR: u64 = 3600;
    const DAY: u64 = 24 * HOUR;
    match seconds {
        s if s < HOUR => format!("{}m", s / 60),
        s if s < 2 * DAY => format!("{}h", s / HOUR),
        s => format!("{}d", s / DAY),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::hub::memory::MemoryHub;

    const RECORD: &str = include_str!(
        "../../../contracts/builder/doc.builder.build.v2.examples/ok/artifact-kit.json"
    );
    const HOST: &str = "doc.deploy.host.demo";

    fn record() -> Value {
        serde_json::from_str(RECORD).unwrap()
    }

    fn host(units: Value) -> Value {
        json!({"platform": "linux-x86_64", "units": units})
    }

    async fn lines(h: &dyn Hub) -> (Value, Vec<String>) {
        let filter = status::StatusFilter::default();
        let done = status::query_done(h, &filter).await.unwrap();
        let lines = done.text.lines().map(String::from).collect();
        (done.value["kits"].clone(), lines)
    }

    #[tokio::test(start_paused = true)]
    async fn status_shows_the_kit_of_the_installed_build_and_its_age() {
        let (hub, clock) = MemoryHub::scripted();
        let record = record();
        let id = record["id"].as_str().unwrap();
        let key = format!("doc.builder.build.{id}");
        let builder = hub.connect("builder");
        builder.doc_create(&key, record.clone()).await.unwrap();
        let unit = json!({
            "installed": record["version"], "build": id, "prior": null, "state": "idle",
        });
        let doc = host(json!({"tester": unit}));
        hub.connect("deploy").doc_create(HOST, doc).await.unwrap();
        let commit = record["kit"]["commit"].as_str().unwrap();
        let time = parse_stamp(record["kit"]["time"].as_str().unwrap()).unwrap();
        clock.set(time + chrono::Duration::days(16));

        let (kits, lines) = lines(&hub.connect("operator")).await;
        assert_eq!(
            kits,
            json!({"demo": {"tester": {
                "commit": commit, "time": record["kit"]["time"], "age_seconds": 16 * 86400,
            }}})
        );
        let row = lines.iter().find(|l| l.starts_with("demo  tester"));
        let cells: Vec<&str> = row.unwrap().split_whitespace().collect();
        let version = record["version"].as_str().unwrap();
        let want = ["demo", "tester", &version[..12], "-", &commit[..12], "16d"];
        assert_eq!(cells[..6], want);
    }

    #[tokio::test(start_paused = true)]
    async fn missing_evidence_is_unknown_and_says_why() {
        let (hub, _) = MemoryHub::scripted();
        let builder = hub.connect("builder");
        let version = record()["version"].clone();
        let id = |n: usize| format!("20261218-17192{n}-7c31e6");
        let mut units = json!({
            "bare": {"installed": version, "state": "idle"},
            "gone": {"installed": version, "build": id(0), "state": "idle"},
            "absent": {"installed": null, "state": "idle"},
        });
        type Change = fn(&mut Value);
        let cases: [(&str, Change); 4] = [
            ("older", |d| {
                d.as_object_mut().unwrap().remove("kit");
            }),
            ("invalid", |d| d["kit"]["time"] = json!("20261399T000000Z")),
            ("moved", |d| d["version"] = json!("a".repeat(40))),
            ("other", |d| d["unit"] = json!("builder")),
        ];
        for (n, (unit, change)) in cases.into_iter().enumerate() {
            let id = id(n + 1);
            let mut doc = record();
            doc["id"] = json!(id);
            doc["unit"] = json!(unit);
            change(&mut doc);
            let key = format!("doc.builder.build.{id}");
            builder.doc_create(&key, doc).await.unwrap();
            units[unit] = json!({"installed": version, "build": id, "state": "idle"});
        }
        let doc = host(units);
        hub.connect("deploy").doc_create(HOST, doc).await.unwrap();

        let (kits, lines) = lines(&hub.connect("operator")).await;
        for (unit, why) in [
            ("bare", "names no build"),
            ("gone", "no record"),
            ("older", "names no kit"),
            ("invalid", "invalid kit"),
            ("moved", "not of the installed version"),
            ("other", "not of the installed version"),
        ] {
            let said = kits["demo"][unit]["unknown"].as_str().unwrap();
            assert!(said.contains(why), "{unit}: {said}");
            let row = lines
                .iter()
                .find(|l| l.starts_with(&format!("demo  {unit}")));
            assert_eq!(row.unwrap().matches("unknown").count(), 2, "{unit}");
        }
        // Nothing is installed, so there is no kit to know.
        assert!(kits["demo"]["absent"].is_null());
        let row = lines.iter().find(|l| l.starts_with("demo  absent"));
        assert!(!row.unwrap().contains("unknown"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_reader_without_the_right_sees_the_rest_of_the_status() {
        let (hub, _) = MemoryHub::scripted();
        let version = record()["version"].clone();
        let units: serde_json::Map<String, Value> = (10..30)
            .map(|n| {
                let id = format!("20261218-1719{n}-7c31e6");
                let rec = json!({"installed": version, "build": id, "state": "idle"});
                (format!("unit-{n}"), rec)
            })
            .collect();
        let doc = host(json!(units));
        hub.connect("deploy").doc_create(HOST, doc).await.unwrap();
        let given = ["doc.deploy.>", "doc.rules.>"].map(String::from);
        hub.reads("operator", &given);

        let (kits, lines) = lines(&hub.connect("operator")).await;
        let kits = kits["demo"].as_object().unwrap();
        assert_eq!(kits.len(), 20);
        for (unit, kit) in kits {
            let why = kit["unknown"].as_str().unwrap();
            assert!(
                why.contains("cannot read the build records"),
                "{unit}: {why}"
            );
        }
        // One refusal is enough: the later reads are not tried.
        let refused = hub.refused_reads();
        assert_eq!(refused.len(), READS, "{refused:?}");
        assert!(lines.iter().any(|l| l.starts_with("demo  unit-29")));
    }

    #[test]
    fn an_age_has_one_unit() {
        for (seconds, want) in [
            (0, "0m"),
            (3599, "59m"),
            (3600, "1h"),
            (172_799, "47h"),
            (172_800, "2d"),
        ] {
            assert_eq!(age(seconds), want);
        }
    }
}
