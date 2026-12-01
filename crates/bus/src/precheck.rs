use super::*;
use futures::TryStreamExt;

impl Bus {
    /// Read the rule list and its revision on either hub layout.
    pub async fn precheck_rules_get(&self) -> Result<Option<(String, u64)>> {
        Ok(self
            .precheck_entry()
            .await?
            .and_then(|(value, revision)| value.map(|v| (v, revision))))
    }

    // The inner Option distinguishes a deletion marker from a live value; retain its
    // revision so a subsequent create cannot overwrite an intervening writer.
    async fn precheck_entry(&self) -> Result<Option<(Option<String>, u64)>> {
        let key = format!("DIRECT.GET.KV_{KV_PRECHECK}.$KV.{KV_PRECHECK}.rules");
        let native = format!("$JS.API.{key}");
        let imported = format!("{}.{key}", hgl_ai_proto::HUB_API_PREFIX);
        match self.precheck_get_on(&native).await {
            Err(BusError::Denied { .. } | BusError::NoRoute(_)) => {
                self.precheck_get_on(&imported).await
            }
            result => result,
        }
    }

    async fn precheck_get_on(&self, subject: &str) -> Result<Option<(Option<String>, u64)>> {
        self.guarded(subject, async {
            let msg = self
                .client
                .request(subject.to_string(), "".into())
                .await
                .map_err(|e| {
                    if e.kind() == async_nats::client::RequestErrorKind::NoResponders {
                        BusError::NoRoute(subject.into())
                    } else {
                        nats("reading pre-check rules", e)
                    }
                })?;
            if msg.status == Some(async_nats::StatusCode::NOT_FOUND) {
                return Ok(None);
            }
            if let Some(status) = msg.status {
                return Err(BusError::Nats(format!("reading pre-check rules: {status}")));
            }
            let rev = msg
                .headers
                .as_ref()
                .and_then(|h| h.get(async_nats::header::NATS_SEQUENCE))
                .and_then(|v| v.as_str().parse().ok())
                .ok_or_else(|| BusError::Nats("pre-check rules missing revision".into()))?;
            if msg
                .headers
                .as_ref()
                .and_then(|h| h.get("KV-Operation"))
                .is_some_and(|v| matches!(v.as_str(), "DEL" | "PURGE"))
            {
                return Ok(Some((None, rev)));
            }
            check_value_size("precheck rules", msg.payload.len())?;
            let value = String::from_utf8(msg.payload.to_vec())
                .map_err(|_| BusError::Nats("pre-check rules are not UTF-8".into()))?;
            Ok(Some((Some(value), rev)))
        })
        .await
    }

    /// Compare-and-set; revision zero creates only if absent or deleted.
    pub async fn precheck_rules_set(&self, value: &str, expected: u64) -> Result<u64> {
        check_value_size("precheck rules", value.len())?;
        let result = self.precheck_set_route(value, expected).await;
        if expected == 0
            && matches!(result, Err(BusError::Conflict { .. }))
            && let Some((None, deleted_revision)) = self.precheck_entry().await?
        {
            return self
                .precheck_set_route(value, deleted_revision)
                .await
                .map_err(|e| match e {
                    BusError::Conflict { key, .. } => BusError::Conflict { key, expected: 0 },
                    other => other,
                });
        }
        result
    }

    // Try another route only after an explicit refusal or no responder: an uncertain
    // publish must not be replayed on a second route.
    async fn precheck_set_route(&self, value: &str, expected: u64) -> Result<u64> {
        let native = format!("$KV.{KV_PRECHECK}.rules");
        let imported = format!("{}.{native}", hgl_ai_proto::HUB_API_PREFIX);
        match self.precheck_set_on(&native, value, expected).await {
            Err(BusError::Denied { .. } | BusError::NoRoute(_)) => {
                self.precheck_set_on(&imported, value, expected).await
            }
            result => result,
        }
    }

    async fn precheck_set_on(&self, subject: &str, value: &str, expected: u64) -> Result<u64> {
        let mut headers = async_nats::HeaderMap::new();
        headers.insert(
            async_nats::header::NATS_EXPECTED_LAST_SUBJECT_SEQUENCE,
            async_nats::HeaderValue::from(expected),
        );
        self.guarded(subject, async {
            let ack = self
                .js
                .publish_with_headers(subject.to_string(), headers, value.to_owned().into())
                .await
                .map_err(|e| nats("writing pre-check rules", e))?;
            ack.await.map(|a| a.sequence).map_err(|e| match e.kind() {
                jetstream::context::PublishErrorKind::WrongLastSequence => BusError::Conflict {
                    key: "precheck rules".into(),
                    expected,
                },
                jetstream::context::PublishErrorKind::StreamNotFound => {
                    BusError::NoRoute(subject.into())
                }
                _ => nats("writing pre-check rules", e),
            })
        })
        .await
    }
}

use async_nats::jetstream::context::Publish;
use hgl_ai_proto::{
    KV_PRECHECK_REQUESTS, KV_PRECHECK_RUNS,
    precheck::{RUN_REQUEST_KEYS, RunId, RunReply, RunRequest},
};
use serde::Serialize;

/// Read the request and the broker timestamp used to expire it.
pub struct QueuedRun {
    pub request: RunRequest,
    pub created: chrono::DateTime<chrono::Utc>,
}

impl Bus {
    /// Create once. A restarted coordinator keeps the original request and deadline.
    pub async fn precheck_request_create(&self, request: &RunRequest) -> Result<()> {
        if !request.valid() {
            return Err(nats("pre-check request", "invalid request"));
        }
        let key = run_key("request", &request.id)?;
        self.precheck_run_create(KV_PRECHECK_REQUESTS, &key, request)
            .await
            .map(drop)
    }

    pub async fn precheck_request_get(&self, id: &RunId) -> Result<Option<QueuedRun>> {
        let key = run_key("request", id)?;
        let kv = self.precheck_mailbox(KV_PRECHECK_REQUESTS).await?;
        let Some(message) = kv.get(&key).await? else {
            return Ok(None);
        };
        let invalid = || BusError::Undecodable {
            key: "pre-check request".into(),
        };
        let request: RunRequest =
            serde_json::from_slice(&message.payload).map_err(|_| invalid())?;
        if request.id != *id || !request.valid() {
            return Err(invalid());
        }
        let created = chrono::DateTime::from_timestamp(
            message.time.unix_timestamp(),
            message.time.nanosecond(),
        )
        .ok_or_else(|| nats("pre-check request", "invalid timestamp"))?;
        Ok(Some(QueuedRun { request, created }))
    }

    /// The worker lists only request subjects, without a consumer or sequential stream reads.
    pub async fn precheck_requests(&self) -> Result<Vec<RunId>> {
        let kv = self.precheck_mailbox(KV_PRECHECK_REQUESTS).await?;
        let stream = kv.stream().await?;
        let info = format!("{}.STREAM.INFO.KV_{KV_PRECHECK_REQUESTS}", kv.api);
        let prefix = format!("$KV.{KV_PRECHECK_REQUESTS}.precheck.request.");
        self.guarded(&info, async {
            let mut subjects = stream
                .info_with_subjects(format!("$KV.{KV_PRECHECK_REQUESTS}.{RUN_REQUEST_KEYS}"))
                .await
                .map_err(|e| nats("listing pre-check requests", e))?;
            let mut ids = Vec::new();
            while let Some((subject, _)) = subjects
                .try_next()
                .await
                .map_err(|e| nats("listing pre-check requests", e))?
            {
                if let Some((digest, binding)) = subject
                    .strip_prefix(&prefix)
                    .and_then(|name| name.split_once('.'))
                    && let Ok(binding) = Seat::new(binding)
                {
                    let id = RunId {
                        digest: digest.to_owned(),
                        binding,
                    };
                    if id.valid() {
                        ids.push(id);
                    }
                }
            }
            Ok(ids)
        })
        .await
    }

    /// Reserve the one model invocation before starting it. A claim left by an
    /// interrupted invocation gives no verdict and still prevents another invocation.
    pub async fn precheck_claim(&self, id: &RunId) -> Result<bool> {
        self.precheck_run_create(KV_PRECHECK_RUNS, &run_key("claim", id)?, &true)
            .await
    }

    pub async fn precheck_reply_get(&self, id: &RunId) -> Result<Option<RunReply>> {
        let key = run_key("reply", id)?;
        let kv = self.precheck_mailbox(KV_PRECHECK_RUNS).await?;
        let Some(message) = kv.get(&key).await? else {
            return Ok(None);
        };
        let invalid = || BusError::Undecodable {
            key: "pre-check reply".into(),
        };
        let reply: RunReply = serde_json::from_slice(&message.payload).map_err(|_| invalid())?;
        if !reply.valid() {
            return Err(invalid());
        }
        Ok(Some(reply))
    }

    /// The first reply wins, including on a retry after an uncertain publish.
    pub async fn precheck_reply_create(&self, id: &RunId, reply: &RunReply) -> Result<bool> {
        if !reply.valid() {
            return Err(nats("pre-check reply", "invalid reply"));
        }
        self.precheck_run_create(KV_PRECHECK_RUNS, &run_key("reply", id)?, reply)
            .await
    }

    async fn precheck_mailbox(&self, bucket: &'static str) -> Result<crate::screen::ScopedKv<'_>> {
        self.scoped_kv(
            KV_PRECHECK_REQUESTS,
            "precheck.request.0000000000000000000000000000000000000000.probe",
        )
        .await
        .map(|kv| kv.with_bucket(bucket))
    }

    async fn precheck_run_create(
        &self,
        bucket: &'static str,
        key: &str,
        record: &impl Serialize,
    ) -> Result<bool> {
        let payload =
            serde_json::to_vec(record).map_err(|_| nats("pre-check run", "invalid record"))?;
        check_value_size("pre-check run", payload.len())?;
        let kv = self.precheck_mailbox(bucket).await?;
        match kv
            .update(key, Publish::build().payload(payload.into()), 0)
            .await
        {
            Ok(_) => Ok(true),
            Err(BusError::Conflict { .. }) => Ok(false),
            Err(error) => Err(error),
        }
    }
}

fn run_key(kind: &str, id: &RunId) -> Result<String> {
    if !id.valid() {
        return Err(nats("pre-check run", "invalid run ID"));
    }
    Ok(format!("precheck.{kind}.{}.{}", id.digest, id.binding))
}
