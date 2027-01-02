//! A service's host-scoped overrides from the rules document.
use crate::hub::{Hub, HubError};
use futures::StreamExt;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::sync::watch;

tokio::task_local! {
    pub(crate) static SERVICE_TIMING: Timing;
}

pub(crate) const RULES: &str = "doc.rules.rules";
const LIMITS: [(&str, u64, u64); 7] = [
    ("alive_every", 1, 600),
    ("silent_after", 2, 100),
    ("ready_every", 1, 60),
    ("stop_for", 1, 3600),
    ("job_look_again", 1, 60),
    ("pull_for", 1, 30),
    ("return_after_s", 1, 300),
];

/// Shared by a service and the durable readers of its hub connection.
#[doc(hidden)]
#[derive(Clone, Default)]
pub struct Timing {
    state: Arc<watch::Sender<Snapshot>>,
}

#[derive(Default)]
struct Snapshot {
    values: BTreeMap<&'static str, u64>,
    refusal: Option<String>,
}

impl Timing {
    pub(crate) fn value(&self, key: &str) -> Option<u64> {
        self.state.borrow().values.get(key).copied()
    }

    pub(crate) fn refusal(&self) -> Option<String> {
        self.state.borrow().refusal.clone()
    }

    fn apply(&self, host: &str, value: Option<&Value>) {
        let candidate = parse(host, value);
        self.state.send_if_modified(|current| match candidate {
            Ok(values) if current.values != values || current.refusal.is_some() => {
                *current = Snapshot {
                    values,
                    refusal: None,
                };
                true
            }
            Err(why) if current.refusal.as_ref() != Some(&why) => {
                tracing::warn!(%why, "keeping the last usable kit timing rules");
                current.refusal = Some(why);
                true
            }
            _ => false,
        });
    }

    pub(crate) async fn follow(&self, hub: &dyn Hub, host: &str) {
        if !crate::hub::is_host(host) {
            return;
        }
        loop {
            let result = async {
                // The watch supplies the initial value or absence at its own
                // opening position, then every retained change in order.
                let mut changes = crate::hub::KIT_WATCH
                    .scope((), hub.doc_watch(RULES))
                    .await?;
                while let Some(change) = changes.next().await {
                    let doc = change?;
                    self.apply(host, (!doc.is_deleted()).then_some(&doc.value));
                }
                Ok::<(), HubError>(())
            }
            .await;
            if let Err(error) = result {
                if matches!(error, HubError::Denied { .. }) {
                    tracing::debug!(%error, "kit timing rules are unavailable to this identity");
                    return;
                }
                tracing::warn!(%error, "kit timing rules watch ended");
            }
            let clock = hub.clock();
            clock
                .until(clock.now() + chrono::Duration::seconds(30))
                .await;
        }
    }
}

fn parse(host: &str, value: Option<&Value>) -> Result<BTreeMap<&'static str, u64>, String> {
    let mut values = BTreeMap::new();
    let Some(value) = value else {
        return Ok(values);
    };
    let root = value.as_object().ok_or("rules document is not an object")?;
    let Some(kit) = root.get("kit") else {
        return Ok(values);
    };
    let kit = kit.as_object().ok_or("kit rules are not an object")?;
    for (key, least, most) in LIMITS {
        let Some(by_host) = kit.get(key) else {
            continue;
        };
        let by_host = by_host
            .as_object()
            .ok_or_else(|| format!("kit.{key} is not a host map"))?;
        if by_host.keys().any(|name| !crate::hub::is_host(name)) {
            return Err(format!("kit.{key} contains an invalid host name"));
        }
        if let Some(value) = by_host.get(host) {
            let number = value
                .as_u64()
                .filter(|number| (least..=most).contains(number))
                .ok_or_else(|| {
                    format!("kit.{key} must be a whole number from {least} to {most}")
                })?;
            values.insert(key, number);
        }
    }
    Ok(values)
}

#[cfg(windows)]
static JOB_TIMING: std::sync::Mutex<Option<Timing>> = std::sync::Mutex::new(None);

#[cfg(windows)]
impl Timing {
    // Windows hosts one SCM service per process. Its blocking job drains can
    // run on ordinary threads without a Tokio runtime.
    pub(crate) fn for_windows_jobs(&self) -> JobTiming {
        *JOB_TIMING.lock().unwrap() = Some(self.clone());
        JobTiming {
            timing: self.clone(),
        }
    }

    pub(crate) fn windows_jobs() -> Self {
        JOB_TIMING.lock().unwrap().clone().unwrap_or_default()
    }
}

#[cfg(windows)]
pub(crate) struct JobTiming {
    timing: Timing,
}

#[cfg(windows)]
impl Drop for JobTiming {
    fn drop(&mut self) {
        let mut current = JOB_TIMING.lock().unwrap();
        if current
            .as_ref()
            .is_some_and(|timing| Arc::ptr_eq(&self.timing.state, &timing.state))
        {
            *current = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::memory::MemoryHub;
    use crate::service::{Service, Unit};
    use crate::testing::hub_process::OwnedDir;
    use crate::{Clock, ScriptedClock};
    use serde_json::json;

    struct Worker;

    #[async_trait::async_trait]
    impl Unit for Worker {}

    async fn change_running_service(
        worker: Arc<dyn Hub>,
        rules: &dyn Hub,
        operator: &dyn Hub,
        clock: &ScriptedClock,
    ) {
        let health = || async {
            let answer = operator
                .request(
                    crate::hub::Draft::new("req.worker.health", json!({})),
                    clock.now() + chrono::Duration::minutes(1),
                )
                .await
                .unwrap();
            let crate::hub::Answer::Reply(reply) = answer else {
                panic!("the service did not answer health");
            };
            reply.body["value"]["checks"].as_array().unwrap().clone()
        };
        let timing = worker.kit_timing();
        let mut updates = timing.state.subscribe();
        let dir = OwnedDir::new("kit-timing-rules").unwrap();
        let file = dir.path().join("host.toml");
        std::fs::write(&file, "[kit]\nstop_for = \"20s\"\n").unwrap();
        let running = Service::new("worker", "test", worker)
            .boot(clock.now(), Some("test-host"))
            .host_file(&file)
            .start(Worker)
            .await
            .unwrap();
        assert_eq!(running.stop_seconds(), 20);

        let overrides = json!({
            "kit": {
                "alive_every": {"test-host": 10, "other-host": 50},
                "silent_after": {"test-host": 4},
                "ready_every": {"test-host": 2},
                "stop_for": {"test-host": 30},
                "job_look_again": {"test-host": 3},
                "pull_for": {"test-host": 5},
                "return_after_s": {"test-host": 30}
            }
        });
        let rev = rules.doc_create(RULES, overrides.clone()).await.unwrap();
        updates.changed().await.unwrap();
        let expected = [10, 4, 2, 30, 3, 5, 30];
        assert_eq!(LIMITS.map(|(key, ..)| timing.value(key).unwrap()), expected);
        assert_eq!(running.stop_seconds(), 30);
        std::fs::write(&file, "[kit]\nstop_for = \"0s\"\n").unwrap();

        let mut bad = overrides;
        bad["kit"]["alive_every"]["test-host"] = json!(1);
        bad["kit"]["pull_for"]["test-host"] = json!(31);
        let rev = rules.doc_update(RULES, bad, rev).await.unwrap();
        updates.changed().await.unwrap();
        assert!(timing.refusal().unwrap().contains("kit.pull_for"));
        assert_eq!(LIMITS.map(|(key, ..)| timing.value(key).unwrap()), expected);

        assert_eq!(running.stop_seconds(), 30);
        assert!(health().await.iter().any(|check| {
            check["name"] == "kit_rules"
                && check["detail"].as_str().unwrap().contains("kit.pull_for")
        }));

        rules.doc_delete(RULES, rev).await.unwrap();
        let recreated = rules
            .doc_create(
                RULES,
                json!({
                    "kit": {"pull_for": {"test-host": 31}}
                }),
            )
            .await
            .unwrap();
        updates
            .wait_for(|state| state.values.is_empty() && state.refusal.is_some())
            .await
            .unwrap();
        assert_eq!(running.stop_seconds(), 20);
        assert_eq!(LIMITS.map(|(key, ..)| timing.value(key)), [None; 7]);

        rules.doc_delete(RULES, recreated).await.unwrap();
        updates
            .wait_for(|state| state.refusal.is_none())
            .await
            .unwrap();
        assert!(
            !health()
                .await
                .iter()
                .any(|check| check["name"] == "kit_rules")
        );
        running.stop().await.unwrap();
    }

    #[cfg(feature = "integration")]
    #[test]
    fn a_resolved_job_interval_is_used_in_a_separate_owner() {
        let timing = Timing::default();
        timing.apply(
            "test-host",
            Some(&json!({"kit": {"job_look_again": {"test-host": 5}}})),
        );
        let interval = crate::drain::resolve(None, timing);
        assert_eq!(interval.seconds(), 5);
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "drain::tests::separate_owner_uses_the_passed_interval",
                "--ignored",
            ])
            .env("HGL_AI_TEST_DRAIN_INTERVAL", interval.seconds().to_string())
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stdout)
        );
        assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
    }

    #[tokio::test]
    async fn a_running_service_follows_host_timing_rules() {
        let (memory, clock) = MemoryHub::scripted();
        memory.only("req.worker.health", &["operator"]);
        change_running_service(
            Arc::new(memory.connect("worker")),
            &memory.connect("rules"),
            &memory.connect("operator"),
            &clock,
        )
        .await;
    }

    /// Without the rule it takes the host file's wait, and again once the rule is gone.
    #[tokio::test]
    async fn a_standby_gives_requests_back_after_the_wait_of_the_rules() {
        use crate::hub::memory::Ev;
        use crate::{Draft, Message, Place};
        use std::time::Duration;

        let (memory, clock) = MemoryHub::scripted();
        let rules = memory.connect("rules");
        let worker: Arc<dyn Hub> = Arc::new(memory.connect("worker"));
        let mut updates = worker.kit_timing().state.subscribe();
        let dir = OwnedDir::new("kit-timing-standby").unwrap();
        let file = dir.path().join("host.toml");
        std::fs::write(&file, "[kit]\nreturn_after_s = 7\n").unwrap();
        let open = watch::Sender::new(false);
        let running = Service::new("worker", "test", worker)
            .boot(clock.now(), Some("test-host"))
            .host_file(&file)
            .standby(open.subscribe())
            .start(Worker)
            .await
            .unwrap();
        let returned = async |id: &str| {
            let kind = "req.worker.work";
            let draft = Draft::new(kind, json!({})).id(id);
            let (mut env, body) = draft.stamp("operator", &clock);
            env.until = Some(clock.now() + chrono::Duration::minutes(1));
            env.reply = Some(format!("_INBOX.operator.{id}"));
            let place = Place::new("REQ", 0);
            let place = memory.inject(kind, Message { env, body, place }.encode());
            memory.until(|hub| !hub.events(&place).is_empty()).await;
            memory.events(&place)
        };
        let after = |secs| [Ev::Nak(Duration::from_secs(secs))];
        assert_eq!(returned("before").await, after(7));

        // `stop_for` makes this an update also where the wait is not read.
        let value = json!({"kit": {
            "return_after_s": {"test-host": 30, "other-host": 40},
            "stop_for": {"test-host": 20}
        }});
        let rev = rules.doc_create(RULES, value).await.unwrap();
        updates.changed().await.unwrap();
        assert_eq!(returned("ruled").await, after(30));

        rules.doc_delete(RULES, rev).await.unwrap();
        updates.changed().await.unwrap();
        assert_eq!(returned("removed").await, after(7));
        running.stop().await.unwrap();
    }

    /// The kit's own read is no read of the unit, and the unit's own is still found.
    #[tokio::test]
    async fn a_service_that_may_not_read_the_rules_keeps_its_local_timing() {
        let (memory, clock) = MemoryHub::scripted();
        memory.reads("worker", &[]);
        let rules = memory.connect("rules");
        let value = json!({"kit": {"stop_for": {"test-host": 30}}});
        rules.doc_create(RULES, value).await.unwrap();
        let worker = Arc::new(memory.connect("worker"));
        let timing = Timing::default();
        // It ends where the read is refused.
        timing.follow(worker.as_ref(), "test-host").await;
        assert_eq!(timing.value("stop_for"), None);
        assert_eq!(timing.refusal(), None);

        let dir = OwnedDir::new("kit-timing-denied").unwrap();
        let file = dir.path().join("host.toml");
        std::fs::write(&file, "[kit]\nstop_for = \"20s\"\n").unwrap();
        let running = Service::new("worker", "test", worker.clone())
            .boot(clock.now(), Some("test-host"))
            .host_file(&file)
            .start(Worker)
            .await
            .unwrap();
        assert_eq!(running.stop_seconds(), 20);
        running.stop().await.unwrap();
        assert!(memory.refused_reads().is_empty());

        let own = worker.doc_watch(RULES).await.map(drop);
        assert!(matches!(own, Err(HubError::Denied { .. })));
        assert_eq!(memory.refused_reads(), [("worker".into(), RULES.into())]);
    }

    #[cfg(feature = "integration")]
    #[tokio::test]
    async fn a_running_service_follows_host_timing_rules_on_jetstream() {
        use crate::testing::layout::{LaidOut, Layout};

        let files = [
            (
                "common/hub.toml".into(),
                "operator = \"operator\"\n[[stream]]\nname = \"EVT\"\nsubjects = [\"evt.>\"]\n[[request]]\nname = \"req.*.health\"\nsenders = [\"operator\"]"
                    .into(),
            ),
            (
                "worker/hub.toml".into(),
                "unit = \"worker\"\nidentity = \"worker\"".into(),
            ),
            (
                "rules/hub.toml".into(),
                "unit = \"rules\"\nidentity = \"rules\"".into(),
            ),
        ];
        // The installer renders accounts from a layout without unit manifests.
        let layout = Layout::from_files(&files).unwrap();
        let live = LaidOut::start(&layout, &["worker", "rules", "operator"]).await;
        let clock = ScriptedClock::at_epoch();
        let worker = live
            .connect("worker", Arc::new(clock.clone()))
            .await
            .unwrap();
        let rules = live
            .connect("rules", Arc::new(clock.clone()))
            .await
            .unwrap();
        let operator = live
            .connect("operator", Arc::new(clock.clone()))
            .await
            .unwrap();
        change_running_service(Arc::new(worker), &rules, &operator, &clock).await;
    }
}
