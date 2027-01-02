//! Compare the hub with what an attempt bound, last and under every lock.
//!
//! A document's revision, a set of documents and an
//! event subject are all the same question: does the stream hold a message on
//! this subject after that place? A unit train also needs the contents of
//! its exact build and test records before the final check of all bounds.
//!
//! "No" counts only if the stream could still answer. It must be the one that
//! the lander read, and must have lost nothing that it stored after the place.
mod scoped;
pub use scoped::scoped_events;
pub(super) use scoped::{EvtCoverage, Related, Tasks, related};

use super::Config;
use anyhow::{Context, Result, bail, ensure};
use hgl_ai_kit::hub::{cred::Credential, nats::API_PREFIX};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;

/// Nothing on `subject` is stored in `stream` later than sequence `after`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bound {
    pub stream: String,
    /// One subject, or a filter with wildcards for a set.
    pub subject: String,
    pub after: u64,
    /// When the hub made the stream, from its stream info. A stream that was
    /// deleted and made again has another time, whatever its sequence is.
    pub created: chrono::DateTime<chrono::Utc>,
}

impl Bound {
    /// The stream's name goes into a subject of the hub.
    pub(super) fn valid(&self) -> bool {
        let name = |b: u8| b.is_ascii_alphanumeric() || b"_-".contains(&b);
        !self.stream.is_empty()
            && self.stream.bytes().all(name)
            && !self.subject.is_empty()
            && !self.subject.contains(char::is_whitespace)
    }
}

/// The receiver compares sequence numbers. Deciding whether each PR has
/// enough reviews belongs to the lander. Legacy trains always require receipts.
/// No train may bind receiver reports, even indirectly through a wildcard.
pub(super) fn train_bounds(bounds: &[Bound]) -> Result<()> {
    validate_bounds(bounds, true)
}

pub(super) fn validate_bounds(bounds: &[Bound], require_receipts: bool) -> Result<()> {
    const STREAMS: &[&str] = include!(concat!(env!("OUT_DIR"), "/streams.rs"));
    let mut receipts = false;
    for b in bounds {
        ensure!(
            b.valid() && STREAMS.contains(&b.stream.as_str()),
            "invalid train stream or subject"
        );
        let subject = b.subject.as_str();
        if b.stream == hgl_ai_kit::hub::EVENTS {
            ensure!(
                subject.starts_with("evt.")
                    && !subject.starts_with("evt.receiver.")
                    && !subject.contains(['*', '>']),
                "expected an exact train event subject"
            );
            receipts |= subject == "evt.roles.receipt";
        } else {
            let bucket = b
                .stream
                .strip_prefix("KV_doc_")
                .context("not a document stream")?;
            ensure!(
                bucket != "receiver" && subject.starts_with(&format!("$KV.doc_{bucket}.")),
                "document subject does not match its stream"
            );
        }
        let mut tokens = subject.split('.').peekable();
        while let Some(token) = tokens.next() {
            ensure!(
                !token.is_empty()
                    && (token == "*"
                        || (token == ">" && tokens.peek().is_none())
                        || !token.contains(['*', '>', '\0'])),
                "invalid train subject"
            );
        }
    }
    ensure!(
        !require_receipts || receipts,
        "the train binds no receipt events"
    );
    Ok(())
}

/// The hub has gone past a bound place: `found` is the first message after it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("the hub changed: {subject} at {found}, after {after}")]
pub struct Passed {
    pub stream: String,
    pub subject: String,
    pub after: u64,
    pub found: u64,
}

pub struct Reader {
    client: async_nats::Client,
}

/// By sequence, never by latest value. The bucket sequence can name another
/// key, or a deletion. Neither proves anything about this key.
fn payload(mut reply: Value, subject: &str, seq: u64) -> Result<Vec<u8>> {
    use async_nats::jetstream::{message::StreamMessage, stream::RawMessage};
    ensure!(reply.get("error").is_none(), "the hub refused a gate read");
    let raw: RawMessage = serde_json::from_value(
        reply
            .get_mut("message")
            .context("missing gate message")?
            .take(),
    )
    .ok()
    .context("missing gate message")?;
    let message = StreamMessage::try_from(raw)
        .ok()
        .context("invalid gate message")?;
    ensure!(
        message.subject.as_str() == subject
            && message.sequence == seq
            && message
                .headers
                .get("KV-Operation")
                .is_none_or(|op| op.as_str() == "PUT")
            && message
                .headers
                .get(async_nats::header::NATS_MARKER_REASON)
                .is_none(),
        "wrong gate message or deleted record"
    );
    Ok(message.payload.to_vec())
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

    pub(super) async fn exact(&self, stream: &str, subject: &str, seq: u64) -> Result<Vec<u8>> {
        let reply = self
            .ask(
                format!("{API_PREFIX}.STREAM.MSG.GET.{stream}"),
                json!({"seq": seq}),
            )
            .await?;
        check_stream(&reply, stream)?;
        payload(reply, subject, seq)
    }

    /// Read an immutable create-only PUT KV entry under the bound stream
    /// identity, verifying no earlier revision, no later revision or deletion,
    /// and matching stream creation time.
    pub(super) async fn immutable_kv(
        &self,
        stream: &str,
        subject: &str,
        created: chrono::DateTime<chrono::Utc>,
        expected_rev: Option<u64>,
    ) -> Result<(u64, Vec<u8>)> {
        ensure!(
            !stream.is_empty() && !subject.is_empty() && !subject.contains(['*', '>']),
            "invalid immutable KV target"
        );
        let reply = self
            .ask(
                format!("{API_PREFIX}.STREAM.MSG.GET.{stream}"),
                json!({"last_by_subj": subject}),
            )
            .await?;
        check_stream(&reply, stream)?;
        let rev = reply["message"]["seq"]
            .as_u64()
            .filter(|n| *n > 0)
            .context("missing immutable KV record")?;
        ensure!(
            expected_rev.is_none_or(|want| rev == want),
            "unexpected immutable KV revision"
        );
        let bytes = payload(reply, subject, rev)?;
        super::unique::check(&bytes)?;
        let first = self
            .ask(
                format!("{API_PREFIX}.STREAM.MSG.GET.{stream}"),
                json!({"seq": 1, "next_by_subj": subject}),
            )
            .await?;
        check_stream(&first, stream)?;
        ensure!(
            first.get("error").is_none()
                && first.pointer("/message/seq").and_then(Value::as_u64) == Some(rev)
                && first.pointer("/message/subject").and_then(Value::as_str) == Some(subject),
            "immutable KV record has an earlier revision"
        );
        let b = Bound {
            stream: stream.to_owned(),
            subject: subject.to_owned(),
            after: rev,
            created,
        };
        self.unchanged(std::slice::from_ref(&b)).await?;
        Ok((rev, bytes))
    }

    /// Refuse the first difference. A read that fails refuses too.
    pub async fn unchanged(&self, bound: &[Bound]) -> Result<()> {
        for b in bound {
            let name = &b.stream;
            ensure!(b.valid(), "invalid stream or subject");
            let next = b.after.checked_add(1).context("invalid sequence")?;
            let found = self
                .ask(
                    format!("{API_PREFIX}.STREAM.MSG.GET.{name}"),
                    json!({"seq": next, "next_by_subj": b.subject}),
                )
                .await?;
            let matched = found
                .pointer("/message/seq")
                .map(|seq| seq.as_u64().context("the hub gave no sequence"))
                .transpose()?;
            ensure!(
                matched.is_some_and(|seq| seq >= next && found.get("error").is_none())
                    || (found.get("message").is_none()
                        && found.pointer("/error/err_code") == Some(&json!(10037))),
                "the hub refused to read {name}"
            );
            // Asked after the search: a stream that is the same one and whole
            // now was so then. The other order would miss a change in between.
            let info = self
                .ask(format!("{API_PREFIX}.STREAM.INFO.{name}"), json!({}))
                .await?;
            let created = info.pointer("/created").and_then(Value::as_str);
            let state = |key: &str| {
                info.pointer(&format!("/state/{key}"))
                    .and_then(Value::as_u64)
            };
            ensure!(
                info.get("error").is_none()
                    && info["config"]["name"].as_str() == Some(name.as_str())
                    && created.and_then(|t| t.parse().ok()) == Some(b.created)
                    && state("last_seq").is_some_and(|last| last >= matched.unwrap_or(b.after)),
                "stream {name} is not the one that the attempt read"
            );
            // Age removes the oldest messages first. With the next one gone, a
            // later message on the subject may have come and gone too.
            ensure!(
                state("first_seq").is_some_and(|first| first <= next),
                "stream {name} no longer holds what came after {}",
                b.after
            );
            if let Some(found) = matched {
                bail!(Passed {
                    stream: name.clone(),
                    subject: b.subject.clone(),
                    after: b.after,
                    found,
                });
            }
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

fn check_stream(reply: &Value, stream: &str) -> Result<()> {
    for row in [reply, &reply["message"]] {
        ensure!(
            row.get("stream").is_none_or(|s| s == stream),
            "wrong stream"
        );
    }
    Ok(())
}

// All reads use the receiver's existing leader MSG.GET right. In particular
// listing a set needs neither a consumer nor a subscription to the bucket.
impl Reader {
    pub(super) async fn event_at(&self, seq: u64) -> Result<(String, Vec<u8>)> {
        let reply = self
            .ask(
                format!("{API_PREFIX}.STREAM.MSG.GET.EVT"),
                json!({"seq":seq}),
            )
            .await?;
        check_stream(&reply, hgl_ai_kit::hub::EVENTS)?;
        let subject = reply["message"]["subject"]
            .as_str()
            .context("missing event subject")?
            .to_owned();
        let data = payload(reply, &subject, seq)?;
        super::unique::check(&data)?;
        Ok((subject, data))
    }

    pub(super) async fn next_value(
        &self,
        b: &Bound,
        start: u64,
    ) -> Result<Option<(u64, String, Vec<u8>)>> {
        let reply = self
            .ask(
                format!("{API_PREFIX}.STREAM.MSG.GET.{}", b.stream),
                json!({"seq":start,"next_by_subj":b.subject}),
            )
            .await?;
        check_stream(&reply, &b.stream)?;
        if reply.get("message").is_none() && reply.pointer("/error/err_code") == Some(&json!(10037))
        {
            return Ok(None);
        }
        let seq = reply["message"]["seq"]
            .as_u64()
            .context("missing proof sequence")?;
        let subject = reply["message"]["subject"]
            .as_str()
            .context("missing proof subject")?
            .to_owned();
        ensure!(
            seq >= start
                && (subject == b.subject
                    || b.subject
                        .strip_suffix('>')
                        .is_some_and(|s| subject.starts_with(s))),
            "unexpected proof message"
        );
        let bytes = payload(reply, &subject, seq)?;
        super::unique::check(&bytes)?;
        Ok(Some((seq, subject, bytes)))
    }

    pub(super) async fn finish(
        &self,
        bounds: &[Bound],
        tasks: Option<&Tasks>,
        dir: &std::path::Path,
    ) -> Result<()> {
        use super::flow;
        self.check(bounds, tasks).await?;
        let repo = super::train::scope::destination(dir)?;
        let reply = self
            .ask(
                format!("{API_PREFIX}.STREAM.MSG.GET.KV_doc_rules"),
                json!({"last_by_subj":flow::RULES}),
            )
            .await
            .context("cannot read current landing rules")?;
        let rev = reply["message"]["seq"]
            .as_u64()
            .filter(|n| *n > 0)
            .context("missing current landing rules")?;
        let bytes = payload(reply, flow::RULES, rev)?;
        super::unique::check(&bytes)?;
        let rules = serde_json::from_slice(&bytes)?;
        if let Some(proof) = tasks.and_then(|t| t.compile.as_ref()) {
            ensure!(proof.rules_rev == rev, "compile rules changed");
        }
        if let Some(land) = tasks.and_then(|t| t.flow.as_ref()) {
            flow::final_rules(land, &rules, rev)
        } else {
            flow::legacy(&rules, repo)?;
            if tasks.is_some_and(|t| t.group_of_one) {
                ensure!(
                    bounds
                        .iter()
                        .any(|b| b.subject == flow::RULES && b.after == rev),
                    "the landing rules changed"
                );
                flow::full_train(&rules, repo)?;
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_stream_claims_must_match() {
        check_stream(&json!({"message":{"seq":1}}), "EVT").unwrap();
        assert!(check_stream(&json!({"stream":"wrong"}), "EVT").is_err());
        assert!(check_stream(&json!({"message":{"stream":"wrong"}}), "EVT").is_err());
    }

    #[test]
    fn a_bucket_sequence_must_hold_the_requested_key_and_a_value() {
        let subject = "$KV.doc_builder.build.one";
        let mut reply = json!({"message":{"subject":subject,"seq":17,"data":"e30=","time":"2026-12-21T01:00:00Z"}});
        assert_eq!(payload(reply.clone(), subject, 17).unwrap(), b"{}");
        assert!(payload(reply.clone(), subject, 18).is_err());
        assert!(payload(reply.clone(), "$KV.doc_builder.build.two", 17).is_err());
        // NATS/1.0 with KV-Operation: DEL. Even a nonempty payload is no value.
        reply["message"]["hdrs"] = "TkFUUy8xLjANCktWLU9wZXJhdGlvbjogREVMDQoNCg==".into();
        assert!(payload(reply, subject, 17).is_err());
        for bad in [json!(true), json!({}), json!({"error":{"err_code":10037}})] {
            assert!(payload(bad, subject, 17).is_err());
        }
    }
}
