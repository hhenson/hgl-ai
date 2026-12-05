use std::time::Duration;

use hgl_ai_bus::{Bus, BusError};
use hgl_ai_proto::precheck::{ModelBinding, REQUEST_TIMEOUT, RunId, RunRequest};
use tokio::time::Instant;

use super::evaluate::{Model, Reply, RunStatus, Runner};

pub(super) struct RemoteRunner {
    timeout: Duration,
    poll: Duration,
}

impl RemoteRunner {
    pub(super) fn new() -> Self {
        Self {
            timeout: REQUEST_TIMEOUT,
            poll: Duration::from_secs(1),
        }
    }
}

impl Runner for RemoteRunner {
    async fn run(
        &self,
        bus: &Bus,
        id: &RunId,
        model: &Model,
        prompt: &str,
    ) -> anyhow::Result<Reply> {
        let no_verdict = |status| Reply {
            status,
            text: String::new(),
            tokens: None,
        };
        let deadline = Instant::now() + self.timeout;
        let model = ModelBinding::from(&model.binding);
        let reply = tokio::time::timeout_at(deadline, async {
            bus.precheck_request_create(&RunRequest {
                id: id.clone(),
                model: model.clone(),
                prompt: prompt.to_owned(),
            })
            .await?;
            let Some(queued) = bus.precheck_request_get(id).await? else {
                return Ok(no_verdict(RunStatus::Failed));
            };
            if queued.request.model != model || queued.request.prompt != prompt {
                return Ok(no_verdict(RunStatus::InvalidOutput));
            }
            let remaining = REQUEST_TIMEOUT.saturating_sub(
                (chrono::Utc::now() - queued.created)
                    .to_std()
                    .unwrap_or_default(),
            );
            let deadline = deadline.min(Instant::now() + remaining);
            loop {
                match bus.precheck_reply_get(id).await {
                    Ok(Some(reply)) => return Ok(reply.into()),
                    Err(BusError::Undecodable { .. }) => {
                        return Ok(no_verdict(RunStatus::InvalidOutput));
                    }
                    Err(error) => return Err(error),
                    Ok(None) => {}
                }
                let now = Instant::now();
                if now >= deadline {
                    return Ok(no_verdict(RunStatus::TimedOut));
                }
                tokio::time::sleep_until(deadline.min(now + self.poll)).await;
            }
        })
        .await;
        match reply {
            Ok(result) => Ok(result?),
            Err(_) => Ok(no_verdict(RunStatus::TimedOut)),
        }
    }
}

#[cfg(all(test, feature = "integration-tests"))]
pub(super) fn scripted_timeout(timeout: Duration) -> RemoteRunner {
    RemoteRunner {
        timeout,
        poll: Duration::from_millis(10),
    }
}
