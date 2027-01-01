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
    let records = read(&ids, |id| async move {
        let key = format!("doc.builder.build.{id}");
        h.doc_get(&key).await.map(|d| d.map(|d| d.value))
    })
    .await;
    let now = h.clock().now();
    let mut kits: Map<&str, Map<&str, Value>> = Map::new();
    for (host, unit, rec) in units(hosts) {
        let id = rec["build"].as_str().unwrap_or_default();
        let kit = match records.get(id) {
            Some(Ok(Some(record))) => of_record(record, id, unit, &rec["installed"]),
            Some(Ok(None)) => Err(format!("no record of build {id}")),
            Some(Err(why)) => Err(why.clone()),
            None if !build_id(id) => Err("the host names no build".into()),
            None => Err("not read, as the hub answered none of the reads just before".into()),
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

/// Each record that was read, or why it could not be. The hub can refuse one document and
/// give the next, so a refusal is of its own build alone. Only where it answers none of the
/// reads made at once are the later ones left out, as each would wait as long.
async fn read<'a, F>(
    ids: &[&'a str],
    get: impl Fn(&'a str) -> F,
) -> Map<&'a str, Result<Option<Value>, String>>
where
    F: Future<Output = Result<Option<Value>, HubError>>,
{
    let mut records = Map::new();
    for some in ids.chunks(READS) {
        let reads = join_all(some.iter().map(|id| get(id))).await;
        let away = |r: &Result<_, HubError>| matches!(r, Err(HubError::Unreachable { .. }));
        let silent = reads.iter().all(away);
        for (id, read) in some.iter().zip(reads) {
            let read = read.map_err(|e| format!("cannot read the record of build {id}: {e}"));
            records.insert(*id, read);
        }
        if silent {
            break;
        }
    }
    records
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
    async fn a_refused_record_hides_no_other() {
        let (hub, _) = MemoryHub::scripted();
        let builder = hub.connect("builder");
        let version = record()["version"].clone();
        let mut units = json!({});
        let mut given = ["doc.deploy.>", "doc.rules.>"].map(String::from).to_vec();
        // More than two batches, and the first record is refused.
        for n in 10..30 {
            let (unit, id) = (format!("unit-{n}"), format!("20261218-1719{n}-7c31e6"));
            let key = format!("doc.builder.build.{id}");
            let mut doc = record();
            doc["id"] = json!(id);
            doc["unit"] = json!(unit);
            builder.doc_create(&key, doc).await.unwrap();
            units[unit] = json!({"installed": version, "build": id, "state": "idle"});
            if n > 10 {
                given.push(key);
            }
        }
        let doc = host(units);
        hub.connect("deploy").doc_create(HOST, doc).await.unwrap();
        hub.reads("operator", &given);

        let (kits, lines) = lines(&hub.connect("operator")).await;
        let kits = kits["demo"].as_object().unwrap();
        assert_eq!(kits.len(), 20);
        for (unit, kit) in kits {
            if unit == "unit-10" {
                let why = kit["unknown"].as_str().unwrap();
                assert!(why.contains("20261218-171910-7c31e6"), "{why}");
            } else {
                assert_eq!(kit["commit"], record()["kit"]["commit"], "{unit}: {kit}");
            }
        }
        assert!(lines.iter().any(|l| l.starts_with("demo  unit-10")));
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_hub_that_answers_nothing_ends_the_reads() {
        let ids: Vec<String> = (10..30).map(|n| n.to_string()).collect();
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        let away = || HubError::Unreachable {
            url: "demo".into(),
            reason: "no answer".into(),
        };
        let none = read(&ids, |_| async { Err(away()) }).await;
        assert_eq!(none.len(), READS);
        let one = read(&ids, |id| async move {
            match id {
                "10" => Err(away()),
                _ => Ok(None),
            }
        });
        let one = one.await;
        assert_eq!(one.len(), ids.len());
        assert_eq!(one.values().filter(|r| r.is_err()).count(), 1);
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
