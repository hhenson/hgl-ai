//! The front's own `health.v1`, which deploy asks for after a roll.

use std::{
    collections::BTreeMap,
    fs::OpenOptions,
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    sync::Arc,
    time::Duration,
};

use hgl_ai_kit::hub::{
    EVENTS, EventStep, Place, cred::Credential, nats::NatsHub, relay::RELAY_ENV,
};
use hgl_ai_kit::settings::{self, ConfigError, HubSettings};
use hgl_ai_kit::{Hub, Time, UtcClock};
use serde::Serialize;

use hgl_ai_kit::command::{EXIT_FAIL, EXIT_OK};
use hgl_ai_kit::way::{self, Check};
use serde_json::json;

use crate::Reply;
use crate::installed::{Installed, built_in};

const UNIT: &str = "cli";

/// Deploy starts the program where no command tree is beside it, so an empty one is no
/// failure. One that cannot be read is: the front can then run no group.
fn groups(installed: io::Result<Installed>) -> Check {
    let name = "groups";
    let installed = match installed {
        Ok(installed) => installed,
        Err(e) => {
            return Check::fail(
                name,
                format!("cannot read installed units: {e}"),
                "repair or reinstall the unit that is named",
            );
        }
    };
    // No removal of other units frees a name of the front itself.
    let (own, shared): (Vec<_>, Vec<_>) = installed
        .conflicts()
        .into_iter()
        .partition(|group| built_in(group));
    let (mut details, mut fixes) = (Vec::new(), Vec::new());
    if !own.is_empty() {
        let own = own.join(", ");
        details.push(format!("installed units name the front's own {own}"));
        fixes.push(format!("rename or remove {own} in each installed unit"));
    }
    if !shared.is_empty() {
        let shared = shared.join(", ");
        details.push(format!("more than one unit names {shared}"));
        fixes.push(format!("leave {shared} to one unit each"));
    }
    if !details.is_empty() {
        let fix = format!("{}; `hgl-ai help` lists the units", fixes.join("; "));
        return Check::warn(name, details.join("; "), fix);
    }
    match installed.count() {
        0 => Check::ok(name, "no command group is installed here"),
        count => Check::ok(name, format!("{count} installed")),
    }
}

const MINUTES: i64 = 10;
const MAX_READS: usize = 4096;

#[derive(Serialize)]
struct Minute {
    minute: String,
    counts: BTreeMap<String, u64>,
}

struct Traffic {
    first: i64,
    minutes: Vec<Minute>,
    incomplete: bool,
}

impl Traffic {
    fn new(now: Time) -> Self {
        let first = now.timestamp().div_euclid(60) - MINUTES + 1;
        Self {
            first,
            minutes: (first..first + MINUTES)
                .map(|minute| Minute {
                    minute: Time::from_timestamp(minute * 60, 0)
                        .expect("UTC minute in range")
                        .to_rfc3339(),
                    counts: BTreeMap::new(),
                })
                .collect(),
            incomplete: false,
        }
    }

    fn record(&mut self, step: EventStep) {
        let EventStep::Event(event) = step else {
            self.incomplete = true;
            return;
        };
        let Some(at) = event.accepted_at() else {
            self.incomplete = true;
            return;
        };
        let minute = at.timestamp().div_euclid(60);
        if (self.first..self.first + MINUTES).contains(&minute) {
            *self.minutes[(minute - self.first) as usize]
                .counts
                .entry(event.env.kind)
                .or_default() += 1;
        }
    }
}

async fn count_events(hub: &dyn Hub, traffic: &mut Traffic) -> hgl_ai_kit::hub::Result<()> {
    let mut through = hub.events_tail().await?;
    let filters = ["evt.>".into()];
    let mut remaining = MAX_READS;
    let mut width = 1_u64;
    // Visit disjoint ranges from the tail toward the start. Grow ranges across
    // sparse history, but keep dense ranges small so recent writes arrive first.
    while through.seq > 0 {
        let start = through.seq.saturating_sub(width);
        let mut after = Place::new(EVENTS, start);
        let mut has_records = false;
        while after != through {
            if remaining == 0 {
                traffic.incomplete = true;
                return Ok(());
            }
            remaining -= 1;
            let step = hub.event_next(&filters, &after, &through).await?;
            let Some(place) = step.place() else {
                traffic.incomplete = true;
                return Ok(());
            };
            after = place.clone();
            has_records |= !matches!(step, EventStep::Gap { .. });
            traffic.record(step);
        }
        through.seq = start;
        width = if has_records {
            16
        } else {
            width.saturating_mul(2)
        };
    }
    Ok(())
}

fn read_regular_file(path: &Path) -> io::Result<String> {
    if !path.metadata()?.is_file() {
        return Err(io::Error::other("expected a regular file"));
    }
    // Open without waiting if the path was replaced with a FIFO after stat.
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("expected a regular file"));
    }
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok(text)
}

fn event_traffic() -> Result<Option<Traffic>, &'static str> {
    // Agent commands use the bridge. Health remains local in those turns.
    if [RELAY_ENV, "HGL_AI_NOTE_ENDPOINT"]
        .into_iter()
        .any(|name| std::env::var_os(name).is_some())
    {
        return Ok(None);
    }
    let path = match settings::default_path() {
        Ok(path) => path,
        Err(ConfigError::NoHome) => return Ok(None),
        Err(_) => return Err("cannot locate operator hub settings"),
    };
    let text = match read_regular_file(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("cannot read operator hub settings"),
    };
    let table: toml::Table =
        settings::parse_at(&text, &path, "hub").map_err(|_| "invalid operator hub settings")?;
    if table.is_empty() {
        return Ok(None);
    }
    let cfg: HubSettings = table
        .try_into()
        .map_err(|_| "invalid operator hub settings")?;
    let credential = cfg
        .credential_path()
        .map_err(|_| "invalid operator credential path")?;
    let credential =
        read_regular_file(&credential).map_err(|_| "cannot read operator credential")?;
    let credential = Credential::parse(&credential).map_err(|_| "invalid operator credential")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "cannot start the hub client")?;
    runtime.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let hub = tokio::time::timeout_at(
            deadline,
            NatsHub::connect_with(&cfg.url, &credential, Arc::new(UtcClock)),
        )
        .await
        .map_err(|_| "EVT count timed out")?
        .map_err(|_| "cannot read EVT from the configured hub")?;
        let mut traffic = Traffic::new(hub.clock().now());
        match tokio::time::timeout_at(deadline, count_events(&hub, &mut traffic)).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return Err("cannot read EVT from the configured hub"),
            Err(_) => traffic.incomplete = true,
        }
        Ok(Some(traffic))
    })
}

pub fn report(
    installed: io::Result<Installed>,
    commit: Option<&str>,
    json: bool,
    operator: bool,
) -> Reply {
    let traffic = if operator { event_traffic() } else { Ok(None) };
    render(installed, commit, json, traffic)
}

fn render(
    installed: io::Result<Installed>,
    commit: Option<&str>,
    json: bool,
    traffic: Result<Option<Traffic>, &'static str>,
) -> Reply {
    let version = env!("CARGO_PKG_VERSION");
    let mut checks = vec![groups(installed)];
    let fix = "check EVT retention and the operator's hub access";
    match &traffic {
        Ok(Some(traffic)) if traffic.incomplete => checks.push(Check::warn(
            "event_traffic",
            "retained EVT counts are incomplete",
            fix,
        )),
        Ok(Some(_)) => checks.push(Check::ok("event_traffic", "counted retained EVT records")),
        Ok(None) => {}
        Err(reason) => checks.push(Check::warn("event_traffic", *reason, fix)),
    }
    let failed = way::any_fail(&checks);
    let stdout = if json {
        let mut value = way::health(UNIT, version, &checks);
        // The kit states the commit built into this program. The argument decides here, and
        // without one no commit is stated.
        if let Some(fields) = value.as_object_mut() {
            fields.remove("running_commit");
        }
        if let Some(commit) = commit {
            value["running_commit"] = json!(commit);
        }
        if let Ok(Some(traffic)) = traffic {
            value["events_per_minute"] = json!(traffic.minutes);
        }
        value.to_string()
    } else {
        let mut lines = vec![format!("{UNIT} {}", crate::version(commit))];
        lines.extend(checks.iter().map(Check::line));
        if let Ok(Some(traffic)) = traffic {
            for minute in traffic.minutes {
                let counts = if minute.counts.is_empty() {
                    "0 events".into()
                } else {
                    minute
                        .counts
                        .into_iter()
                        .map(|(kind, count)| format!("{kind}={count}"))
                        .collect::<Vec<_>>()
                        .join(" ")
                };
                lines.push(format!("{} {counts}", minute.minute));
            }
        }
        lines.join("\n")
    };
    Reply {
        code: if failed { EXIT_FAIL } else { EXIT_OK },
        stdout,
        stderr: if failed {
            "hgl-ai: a check failed".into()
        } else {
            String::new()
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    async fn scan(hub: &dyn Hub) -> Traffic {
        let mut traffic = Traffic::new(hub.clock().now());
        count_events(hub, &mut traffic).await.unwrap();
        traffic
    }

    #[test]
    fn counts_retained_events_by_utc_minute_and_warns_on_a_gap() {
        use hgl_ai_kit::{Draft, hub::memory::MemoryHub};

        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                let (memory, clock) = MemoryHub::scripted();
                let hub = memory.connect("builder");
                for (at, kind) in [
                    ("2026-12-18T00:01:58Z", "evt.builder.built"),
                    ("2026-12-18T00:02:00Z", "evt.builder.built"),
                    ("2026-12-18T00:01:59Z", "evt.builder.built"),
                    ("2026-12-18T00:10:58Z", "evt.builder.built"),
                    ("2026-12-18T00:10:59Z", "evt.builder.progress"),
                    ("2026-12-18T00:11:00Z", "evt.builder.progress"),
                    ("2026-12-18T00:11:01Z", "evt.builder.progress"),
                    ("2026-12-18T00:11:02Z", "evt.builder.built"),
                ] {
                    clock.set(at.parse().unwrap());
                    hub.publish(Draft::new(kind, json!({}))).await.unwrap();
                }
                assert!(!scan(&hub).await.incomplete);
                memory.remove(&Place::new(EVENTS, 1));
                assert!(scan(&hub).await.incomplete);
                memory.remove(&Place::new(EVENTS, 4));
                let traffic = scan(&hub).await;
                let reply = render(Ok(Installed::default()), None, true, Ok(Some(traffic)));
                assert_eq!(reply.code, EXIT_OK);
                let report: Value = serde_json::from_str(&reply.stdout).unwrap();
                assert_eq!(report["checks"][1]["level"], "warn");
                let minutes = report["events_per_minute"].as_array().unwrap();
                assert_eq!(minutes.len(), 10);
                assert_eq!(minutes[0]["minute"], "2026-12-18T00:02:00+00:00");
                assert_eq!(minutes[0]["counts"], json!({"evt.builder.built": 1}));
                assert_eq!(minutes[1]["counts"], json!({}));
                assert_eq!(minutes[8]["counts"], json!({"evt.builder.progress": 1}));
                assert_eq!(
                    minutes[9]["counts"],
                    json!({"evt.builder.progress": 2, "evt.builder.built": 1}),
                );

                for seq in 2..=8 {
                    memory.remove(&Place::new(EVENTS, seq));
                }
                let traffic = scan(&hub).await;
                assert!(traffic.incomplete);
                assert!(
                    traffic
                        .minutes
                        .iter()
                        .all(|minute| minute.counts.is_empty())
                );
            });
    }

    #[test]
    fn counts_both_ends_of_a_gap_larger_than_the_read_budget() {
        use hgl_ai_kit::{Draft, hub::memory::MemoryHub};

        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                let (memory, clock) = MemoryHub::scripted();
                clock.set("2026-12-18T00:11:00Z".parse().unwrap());
                let hub = memory.connect("builder");
                let kind = "evt.builder.progress";
                hub.publish(Draft::new(kind, json!({}))).await.unwrap();
                for _ in 0..MAX_READS + 1 {
                    let place = memory.inject(kind, Vec::new());
                    memory.remove(&place);
                }
                hub.publish(Draft::new(kind, json!({}))).await.unwrap();

                let traffic = scan(&hub).await;
                assert!(traffic.incomplete);
                assert_eq!(traffic.minutes.last().unwrap().counts[kind], 2);
            });
    }

    #[test]
    fn only_a_stamped_build_states_its_commit() {
        let commit = "0123456789abcdef0123456789abcdef01234567";
        for stamp in [None, Some(commit)] {
            let reply = render(Ok(Installed::default()), stamp, true, Ok(None));
            assert_eq!(reply.code, EXIT_OK);
            let value: Value = serde_json::from_str(&reply.stdout).unwrap();
            assert_eq!(value["unit"], UNIT);
            assert_eq!(value.get("running_commit").and_then(Value::as_str), stamp);
        }
    }
}
