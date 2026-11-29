//! The landing fence (hgl-ai#123, the fencing design, section 1): one sequence per
//! repository, asserted by the store. A write may assert the last sequence of a subject
//! filter, not only of its own key: `Nats-Expected-Last-Subject-Sequence: N` with
//! `Nats-Expected-Last-Subject-Sequence-Subject: $KV.HGL_STATE.landing.<repo>.>`. The server
//! refuses it (error 10071) unless the newest message on any key under the filter is `N`.
//! The filter header is nats-server 2.11.0's (nats-io/nats-server#5281); an older server
//! would check only the key's own sequence, silently, so [`Bus::fence_check`] fails closed
//! on one, and on any server whose answer to a stale fenced write is not a refusal.

use async_nats::jetstream::context::PublishErrorKind;
use async_nats::{HeaderMap, HeaderValue, header};
use hgl_ai_proto::{KV_STATE, check_state_key};

use crate::{Bus, BusError, Result, check_value_size, nats};

/// The first nats-server with `Nats-Expected-Last-Subject-Sequence-Subject`.
pub const FENCE_MIN_SERVER: (u64, u64, u64) = (2, 11, 0);

/// `major.minor.patch` of a server version string (`2.15.3`, `v2.11.0-RC.1`).
pub fn server_version(v: &str) -> Option<(u64, u64, u64)> {
    let v = v.trim().trim_start_matches('v');
    let core = v.split(['-', '+']).next()?;
    let mut parts = core.split('.').map(|p| p.parse::<u64>().ok());
    Some((
        parts.next()??,
        parts.next()??,
        parts.next().flatten().unwrap_or(0),
    ))
}

impl Bus {
    /// The stream subject of `HGL_STATE` keys under `prefix` (`landing.<repo>.`), as the
    /// filter a fenced write asserts: the stored subject, not the publish route.
    pub fn state_filter(prefix: &str) -> String {
        format!("$KV.{KV_STATE}.{prefix}>")
    }

    /// Write `value` to `key` (`None`: purge it), only if the newest message under
    /// `filter` ([`Bus::state_filter`]) is still `token`. Returns the new sequence: the
    /// next token. [`BusError::Fenced`] when another write under the filter came first.
    /// Never retried here: a write with no answer leaves the token unknown.
    pub async fn fenced_write(
        &self,
        key: &str,
        value: Option<&str>,
        filter: &str,
        token: u64,
    ) -> Result<u64> {
        check_state_key(key)?;
        let payload = value.unwrap_or("");
        check_value_size(key, payload.len())?;
        let mut h = HeaderMap::new();
        h.insert(
            header::NATS_EXPECTED_LAST_SUBJECT_SEQUENCE,
            HeaderValue::from(token),
        );
        h.insert(
            "Nats-Expected-Last-Subject-Sequence-Subject",
            HeaderValue::from(filter),
        );
        if value.is_none() {
            h.insert("KV-Operation", HeaderValue::from("PURGE"));
            h.insert("Nats-Rollup", HeaderValue::from("sub"));
        }
        let subject = self.kv_subject(KV_STATE, key);
        self.guarded(&subject, async {
            let ack = self
                .js
                .publish_with_headers(subject.clone(), h, payload.to_owned().into())
                .await
                .map_err(|e| nats(&format!("writing state {key} (fenced)"), e))?;
            ack.await.map(|a| a.sequence).map_err(|e| match e.kind() {
                PublishErrorKind::WrongLastSequence => BusError::Fenced {
                    key: key.to_string(),
                    filter: filter.to_string(),
                    token,
                },
                _ => nats(&format!("writing state {key} (fenced)"), e),
            })
        })
        .await
    }

    /// Whether this hub fences, checked once per connection before any fenced landing
    /// write: the server is nats-server 2.11.0 or later (from its `INFO`), and a
    /// deliberately stale fenced write is refused with 10071. The probe writes `probe`
    /// (a key under `filter`, which must hold at least one message, so its last sequence
    /// is not 0) asserting 0: a server that honours the filter refuses it; one that checks
    /// only the key's own sequence (0, absent) would accept it. Accepted, it is purged and
    /// the check fails: [`BusError::FenceUnsupported`].
    pub async fn fence_check(&self, filter: &str, probe: &str) -> Result<()> {
        self.fence_checked
            .get_or_try_init(|| async {
                let version = self.client.server_info().version;
                match server_version(&version) {
                    Some(v) if v >= FENCE_MIN_SERVER => {}
                    _ => {
                        return Err(BusError::FenceUnsupported(format!(
                            "nats-server {} is older than 2.11.0 (no Nats-Expected-Last-Subject-Sequence-Subject)",
                            version.chars().take(40).collect::<String>()
                        )));
                    }
                }
                match self.fenced_write(probe, Some("fence probe"), filter, 0).await {
                    Err(BusError::Fenced { .. }) => Ok(()),
                    Ok(_) => {
                        let _ = self.state_del(probe).await;
                        Err(BusError::FenceUnsupported(format!(
                            "a stale fenced write to {probe} was accepted: the server checked only the key's own sequence"
                        )))
                    }
                    Err(e) => Err(e),
                }
            })
            .await
            .map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert_eq!(server_version("2.15.3"), Some((2, 15, 3)));
        assert_eq!(server_version("v2.11.0-RC.1"), Some((2, 11, 0)));
        assert_eq!(server_version("2.10"), Some((2, 10, 0)));
        assert_eq!(server_version("x"), None);
        assert!(server_version("2.10.29").unwrap() < FENCE_MIN_SERVER);
        assert!(server_version("2.11.0").unwrap() >= FENCE_MIN_SERVER);
        assert_eq!(
            Bus::state_filter("landing.alpha."),
            "$KV.HGL_STATE.landing.alpha.>"
        );
    }
}
