//! Compare the hub with what an attempt bound, last and under every lock.
//!
//! Only sequences are read. A document's revision, a set of documents and an
//! event subject are all the same question: does the stream hold a message on
//! this subject after that place? The content is the lander's to judge.
use super::Config;
use anyhow::{Context, Result, bail, ensure};
use hgl_ai_kit::hub::{cred::Credential, nats::API_PREFIX};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;

/// Nothing on `subject` is stored in `stream` later than sequence `after`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bound {
    pub stream: String,
    /// One subject, or a filter with wildcards for a set.
    pub subject: String,
    pub after: u64,
}

pub struct Reader {
    client: async_nats::Client,
}

impl Reader {
    pub(super) async fn open(cfg: &Config) -> Result<Self> {
        let hub = cfg.hub.as_ref().context("the settings name no hub")?;
        let credential = Credential::read(&hub.credential)?;
        Self::connect(&hub.url, &credential).await
    }

    pub async fn connect(url: &str, credential: &Credential) -> Result<Self> {
        let seed = credential
            .keypair()
            .seed()
            .map_err(|_| anyhow::anyhow!("the hub credential has no seed"))?;
        let client = async_nats::ConnectOptions::new()
            .name("hgl-ai receiver")
            .custom_inbox_prefix(credential.inbox_prefix())
            .nkey(seed)
            .connect(url)
            .await
            .context("the hub cannot be reached")?;
        Ok(Self { client })
    }

    /// The stream's leader answers, never a replica that may lag.
    async fn ask(&self, subject: String, body: Value) -> Result<Value> {
        let reply = self
            .client
            .request(subject, body.to_string().into())
            .await
            .context("the hub gave no answer")?;
        Ok(serde_json::from_slice(&reply.payload)?)
    }

    /// Refuse the first difference. A read that fails refuses too.
    pub async fn unchanged(&self, bound: &[Bound]) -> Result<()> {
        for b in bound {
            let name = &b.stream;
            ensure!(
                !name.is_empty() && !name.contains(['.', '*', '>', ' ']),
                "invalid stream name"
            );
            // A stream made again starts over, so nothing in it would be later.
            let info = self
                .ask(format!("{API_PREFIX}.STREAM.INFO.{name}"), json!({}))
                .await?;
            let last = info.pointer("/state/last_seq").and_then(Value::as_u64);
            ensure!(
                last.is_some_and(|last| last >= b.after),
                "stream {name} is not the one that the attempt read"
            );
            let next = b.after.checked_add(1).context("invalid sequence")?;
            let found = self
                .ask(
                    format!("{API_PREFIX}.STREAM.MSG.GET.{name}"),
                    json!({"seq": next, "next_by_subj": b.subject}),
                )
                .await?;
            if let Some(seq) = found.pointer("/message/seq") {
                bail!("the hub changed: {} at {seq}, after {}", b.subject, b.after);
            }
            // "No message found" is the only answer that lets a landing pass.
            ensure!(
                found.pointer("/error/err_code") == Some(&json!(10037)),
                "the hub refused to read {name}"
            );
        }
        Ok(())
    }
}

/// Run hub calls outside the adaptor's own runtime, within `limit`.
pub(super) fn within<T>(
    runtime: &tokio::runtime::Runtime,
    limit: Duration,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    runtime.block_on(async {
        tokio::time::timeout(limit, work)
            .await
            .context("the hub did not answer in time")?
    })
}

pub(super) fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}
