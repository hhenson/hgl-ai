//! The landing fence (hgl-ai#123, the fencing design, section 1): one sequence per
//! repository, asserted by the store. A write may assert the last sequence of a subject
//! filter, not only of its own key: `Nats-Expected-Last-Subject-Sequence: N` with
//! `Nats-Expected-Last-Subject-Sequence-Subject: $KV.HGL_STATE.landing.<repo>.*`. The server
//! refuses it (error 10071) unless the newest message on any key under the filter is `N`.
//! The filter header is nats-server 2.11.0's (nats-io/nats-server#5281), but 2.11.0 to
//! 2.11.6 can skip the comparison when the longer header comes first, which async-nats
//! allows (a header map is written in hash order); 2.11.7 fixed the parser. An older
//! server would accept a stale write silently, so [`Bus::fence_check`] fails closed on
//! one, and on any server whose answer to a stale fenced write is not a refusal; and a
//! fenced write is made only on the server that check passed on.

use async_nats::jetstream::context::PublishErrorKind;
use async_nats::{HeaderMap, HeaderValue, header};
use hgl_ai_proto::{KV_STATE, check_state_key};
use semver::Version;

use crate::{Bus, BusError, Result, check_value_size, nats};

/// The first nats-server whose `Nats-Expected-Last-Subject-Sequence-Subject` is honoured
/// whatever the header order (nats-io/nats-server 2.11.7's release notes).
pub const FENCE_MIN_SERVER: (u64, u64, u64) = (2, 11, 7);

fn parse_server_version(text: &str) -> Option<Version> {
    let text = text.trim();
    let text = text.strip_prefix('v').unwrap_or(text);
    // Older version strings may omit the patch number.
    let (core, suffix) = text.split_at(text.find(['-', '+']).unwrap_or(text.len()));
    if core.split('.').count() == 2 {
        Version::parse(&format!("{core}.0{suffix}")).ok()
    } else {
        Version::parse(text).ok()
    }
}

/// `major.minor.patch` of a server version string (`2.15.3`, `v2.11.0-RC.1`).
pub fn server_version(v: &str) -> Option<(u64, u64, u64)> {
    parse_server_version(v).map(|v| (v.major, v.minor, v.patch))
}

/// Whether a nats-server of `version` fences ([`FENCE_MIN_SERVER`] or later). Landings
/// need it, and the hub is never taken below it while they run (docs/protocol.md §8).
pub fn fence_supported(version: &str) -> bool {
    let (major, minor, patch) = FENCE_MIN_SERVER;
    parse_server_version(version)
        .is_some_and(|v| v.cmp_precedence(&Version::new(major, minor, patch)).is_ge())
}

/// The error of a fenced write that got no answer: the hub is unreachable (exit 10), and
/// whether it was written is unknown.
fn unanswered(bus: &Bus, key: &str, why: impl std::fmt::Display) -> BusError {
    BusError::Unreachable {
        url: bus.url.clone(),
        reason: format!("writing state {key} (fenced): {why}; whether it was written is unknown"),
    }
}

impl Bus {
    /// The version the hub's server reported in its `INFO` on this connection.
    pub fn server_version_text(&self) -> String {
        self.client.server_info().version
    }

    /// The stream subject of the `HGL_STATE` keys one token under `prefix`
    /// (`landing.<repo>.`), as the filter a fenced write asserts: the stored subject, not
    /// the publish route. One token, so `landing.alpha.` does not take in the keys of a
    /// repository `alpha.docs` (`landing.alpha.docs.<pr>`).
    pub fn state_filter(prefix: &str) -> String {
        format!("$KV.{KV_STATE}.{prefix}*")
    }

    /// Write `value` to `key` (`None`: purge it), only if the newest message under
    /// `filter` ([`Bus::state_filter`]) is still `token`. Returns the new sequence: the
    /// next token. [`BusError::Fenced`] when another write under the filter came first;
    /// [`BusError::FenceUnsupported`] unless [`Bus::fence_check`] passed on the server this
    /// connection is on now; [`BusError::Unreachable`] when the write got no answer, or the
    /// connection moved to another server during it. Never retried here: a write with no
    /// answer leaves the token unknown.
    pub async fn fenced_write(
        &self,
        key: &str,
        value: Option<&str>,
        filter: &str,
        token: u64,
    ) -> Result<u64> {
        let server = self.fence_server()?;
        let r = self.publish_fenced(key, value, filter, token).await;
        if self.client.server_info().server_id != server {
            return Err(unanswered(
                self,
                key,
                "the connection moved to another server during the write",
            ));
        }
        r
    }

    /// The server id [`Bus::fence_check`] passed on, if the connection is on it now.
    fn fence_server(&self) -> Result<String> {
        let now = self.client.server_info().server_id;
        let checked = self.fence_checked.lock().expect("the fence check").clone();
        match checked {
            Some(id) if id == now => Ok(id),
            _ => Err(BusError::FenceUnsupported(
                "the fence is not checked on the server this connection is on now".into(),
            )),
        }
    }

    /// [`Bus::fenced_write`] without the check of the server.
    async fn publish_fenced(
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
                .map_err(|e| match e.kind() {
                    PublishErrorKind::TimedOut | PublishErrorKind::BrokenPipe => {
                        unanswered(self, key, &e)
                    }
                    _ => nats(&format!("writing state {key} (fenced)"), e),
                })?;
            ack.await.map(|a| a.sequence).map_err(|e| match e.kind() {
                PublishErrorKind::WrongLastSequence => BusError::Fenced {
                    key: key.to_string(),
                    filter: filter.to_string(),
                    token,
                },
                PublishErrorKind::TimedOut | PublishErrorKind::BrokenPipe => {
                    unanswered(self, key, &e)
                }
                _ => nats(&format!("writing state {key} (fenced)"), e),
            })
        })
        .await
    }

    /// Whether this hub fences, checked on each server the connection is on before a
    /// fenced write there (a reconnect to another server checks again): the server is
    /// nats-server 2.11.7 or later (from its `INFO`), and a deliberately stale fenced write
    /// is refused with 10071. The probe writes `probe`, a key under `filter`, asserting the
    /// probe key's own newest sequence, which is not the filter's while another key under
    /// it was written later (the holder's epoch): a server that honours the filter refuses
    /// it; one that checks only the key's own sequence accepts it. A refusal counts only
    /// while the probe key is still at that sequence afterwards (otherwise it may have been
    /// the key's own). Accepted, the probe is purged and the check fails:
    /// [`BusError::FenceUnsupported`]. A failure is not kept.
    pub async fn fence_check(&self, filter: &str, probe: &str) -> Result<()> {
        let info = self.client.server_info();
        if self
            .fence_checked
            .lock()
            .expect("the fence check")
            .as_deref()
            == Some(info.server_id.as_str())
        {
            return Ok(());
        }
        match fence_supported(&info.version) {
            true => {}
            false => {
                return Err(BusError::FenceUnsupported(format!(
                    "nats-server {} is older than 2.11.7 (Nats-Expected-Last-Subject-Sequence-Subject missing, or skipped by header order)",
                    info.version.chars().take(40).collect::<String>()
                )));
            }
        }
        let (_, own) = self.state_last(probe).await?;
        match self
            .publish_fenced(probe, Some("fence probe"), filter, own)
            .await
        {
            Err(BusError::Fenced { .. }) => {}
            Ok(_) => {
                let _ = self.state_del(probe).await;
                return Err(BusError::FenceUnsupported(format!(
                    "a stale fenced write to {probe} was accepted: the server checked only the key's own sequence"
                )));
            }
            Err(e) => return Err(e),
        }
        let (_, after) = self.state_last(probe).await?;
        if after != own {
            return Err(BusError::FenceUnsupported(format!(
                "{probe} was written during the fence check, so its refusal proves nothing; try again"
            )));
        }
        if self.client.server_info().server_id != info.server_id {
            return Err(BusError::FenceUnsupported(
                "the connection moved to another server during the fence check; try again".into(),
            ));
        }
        *self.fence_checked.lock().expect("the fence check") = Some(info.server_id);
        Ok(())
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
        // r6's finding 2 on #254: 2.11.0 to 2.11.6 can skip the filter comparison.
        assert!(server_version("2.11.0").unwrap() < FENCE_MIN_SERVER);
        assert!(server_version("2.11.6").unwrap() < FENCE_MIN_SERVER);
        assert!(server_version("2.11.7").unwrap() >= FENCE_MIN_SERVER);
        assert!(server_version("2.12.0").unwrap() >= FENCE_MIN_SERVER);
        assert!(!fence_supported("2.11.6") && fence_supported("v2.11.7") && !fence_supported("x"));
        // r6's finding 4: one token, so a dotted repository is not under its parent.
        assert_eq!(
            Bus::state_filter("landing.alpha."),
            "$KV.HGL_STATE.landing.alpha.*"
        );
    }
}
