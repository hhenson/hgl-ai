//! Operating overrides from the rules document Slack already reads.

use std::num::NonZeroU32;
use std::sync::Mutex;
use std::time::Duration;

use hgl_ai_kit::Hub;
use serde::Deserialize;
use serde_json::Value;
use tokio::time::timeout;

use crate::service::HealthState;

use crate::{RULES_DOC, schema, settings::OwnerTimeZone};

const REFRESH_TIMEOUT: Duration = Duration::from_millis(250);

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

/// Share the last usable section between Slack's delivery and socket loops.
#[derive(Default)]
pub(crate) struct Reader {
    current: Mutex<Operating>,
    refresh: tokio::sync::Mutex<()>,
}

impl Reader {
    pub async fn read(&self, hub: &dyn Hub, health: Option<&HealthState>) -> Operating {
        let Ok(_refresh) = self.refresh.try_lock() else {
            return *self.current.lock().unwrap();
        };
        let candidate = match timeout(REFRESH_TIMEOUT, hub.doc_get(RULES_DOC)).await {
            Ok(Ok(Some(doc))) if !doc.is_deleted() => Operating::from_document(doc.value),
            Ok(Ok(_)) => Some(Operating::default()),
            _ => return *self.current.lock().unwrap(),
        };
        if let Some(health) = health {
            health.set_refused(RULES_DOC, candidate.is_none());
        }
        let mut current = self.current.lock().unwrap();
        if let Some(candidate) = candidate {
            *current = candidate;
        }
        *current
    }
}

pub(crate) fn duration(value: Option<NonZeroU32>, default: Duration) -> Duration {
    value.map_or(default, |seconds| {
        Duration::from_secs(u64::from(seconds.get()))
    })
}
