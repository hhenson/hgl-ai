//! Operating overrides from the rules document Slack already reads.

use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hgl_ai_kit::Hub;
use serde::Deserialize;
use serde_json::Value;
use tokio::time::timeout;

use crate::service::HealthState;

use crate::{RULES_DOC, schema, settings::OwnerTimeZone};

const CALLER_WAIT: Duration = Duration::from_millis(250);
const REFRESH_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Default, Deserialize)]
pub(crate) struct Operating {
    pub answer_seconds: Option<NonZeroU32>,
    pub timezone: Option<OwnerTimeZone>,
    pub delivery_timeout: Option<NonZeroU32>,
    pub healthy: Option<NonZeroU32>,
    pub retry_after: Option<NonZeroU32>,
    pub reconnect_cap: Option<NonZeroU32>,
    pub web_timeout: Option<NonZeroU32>,
    pub wait: Option<NonZeroU32>,
    pub text_limit: Option<NonZeroU32>,
}

impl Operating {
    fn from_document(value: Value) -> Option<Self> {
        if !value.as_object()?.contains_key("slack") {
            return Some(Self::default());
        }
        if !schema::accepts("doc.rules.v2", &value) {
            return None;
        }
        let mut value = value;
        serde_json::from_value(value["slack"].take()).ok()
    }

    pub fn text_limit(&self) -> usize {
        self.text_limit
            .map_or(crate::SLACK_TEXT_LIMIT, |limit| limit.get() as usize)
    }
}

async fn fetch(hub: &dyn Hub, budget: Duration) -> anyhow::Result<Option<Operating>> {
    let candidate = match timeout(budget, hub.doc_get(RULES_DOC)).await?? {
        Some(doc) if !doc.is_deleted() => Operating::from_document(doc.value),
        _ => Some(Operating::default()),
    };
    Ok(candidate)
}

pub(crate) async fn read_once(hub: &dyn Hub) -> Operating {
    fetch(hub, CALLER_WAIT)
        .await
        .ok()
        .flatten()
        .unwrap_or_default()
}

/// Share the last usable section between Slack's delivery and socket loops.
pub(crate) struct Reader {
    hub: Arc<dyn Hub>,
    health: Arc<HealthState>,
    current: Mutex<Operating>,
    refresh: Arc<tokio::sync::Mutex<()>>,
}

impl Reader {
    pub fn new(hub: Arc<dyn Hub>, health: Arc<HealthState>) -> Self {
        Self {
            hub,
            health,
            current: Mutex::default(),
            refresh: Arc::default(),
        }
    }

    pub async fn read(self: &Arc<Self>) -> Operating {
        if let Ok(refresh) = self.refresh.clone().try_lock_owned() {
            let reader = self.clone();
            let task = tokio::spawn(async move {
                let _refresh = refresh;
                match fetch(reader.hub.as_ref(), REFRESH_TIMEOUT).await {
                    Ok(candidate) => {
                        reader.health.set_refused(RULES_DOC, candidate.is_none());
                        reader.health.set_rules_unavailable(false);
                        if let Some(candidate) = candidate {
                            *reader.current.lock().unwrap() = candidate;
                        }
                    }
                    Err(_) => reader.health.set_rules_unavailable(true),
                }
            });
            // Dropping the join handle leaves the single refresh running.
            let _ = timeout(CALLER_WAIT, task).await;
        }
        *self.current.lock().unwrap()
    }
}

pub(crate) fn duration(value: Option<NonZeroU32>, default: Duration) -> Duration {
    value.map_or(default, |seconds| {
        Duration::from_secs(u64::from(seconds.get()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::hub::memory::MemoryHub;
    use serde_json::json;

    #[tokio::test(start_paused = true)]
    async fn one_shot_read_uses_fallback_if_rules_are_stalled() {
        let (memory, _) = MemoryHub::scripted();
        let hub = memory.connect("rules");
        hub.doc_create(RULES_DOC, json!({"slack": {"wait": 90}}))
            .await
            .unwrap();
        assert_eq!(read_once(&hub).await.wait.unwrap().get(), 90);

        let gate = memory.gate(&format!("get:{RULES_DOC}"));
        let lookup = read_once(&hub);
        tokio::pin!(lookup);
        assert!(futures::poll!(&mut lookup).is_pending());
        gate.reached().await;
        tokio::time::advance(CALLER_WAIT).await;
        let std::task::Poll::Ready(settings) = futures::poll!(&mut lookup) else {
            panic!("the CLI lookup must finish within the caller budget");
        };
        assert!(settings.wait.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn slow_refresh_outlives_the_caller_and_other_reads_use_the_snapshot() {
        let (memory, _) = MemoryHub::scripted();
        let hub = memory.connect("rules");
        let rev = hub
            .doc_create(RULES_DOC, json!({"slack": {"answer_seconds": 12}}))
            .await
            .unwrap();
        let reader = Arc::new(Reader::new(
            Arc::new(memory.connect("slack")),
            Arc::default(),
        ));
        assert_eq!(reader.read().await.answer_seconds.unwrap().get(), 12);

        hub.doc_update(RULES_DOC, json!({"slack": {"answer_seconds": 42}}), rev)
            .await
            .unwrap();
        let gate = memory.gate(&format!("get:{RULES_DOC}"));
        let first = reader.read();
        tokio::pin!(first);
        assert!(futures::poll!(&mut first).is_pending());
        gate.reached().await;

        let second = reader.read();
        tokio::pin!(second);
        let std::task::Poll::Ready(cached) = futures::poll!(&mut second) else {
            panic!("a concurrent read must use the cached snapshot");
        };
        assert_eq!(cached.answer_seconds.unwrap().get(), 12);

        tokio::time::advance(CALLER_WAIT).await;
        assert_eq!(first.await.answer_seconds.unwrap().get(), 12);
        gate.open();
        let _refresh = reader.refresh.lock().await;
        assert_eq!(
            reader.current.lock().unwrap().answer_seconds.unwrap().get(),
            42
        );
    }
}
