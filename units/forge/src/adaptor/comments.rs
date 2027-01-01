//! How far the send of one comment came, for the decisions, the landings and the receipts.
//! A POST with no answer can still arrive for `settle_s` of `[forge.write]`, and the marker
//! does not stop a second one. So each send is saved before it goes out, and after a lost
//! answer only a read that began once that time was over lets another go.
use super::{ForgejoForge, landings};
use crate::{
    Error, MAX_JSON,
    fact::digest,
    http::{Method, Request, unwritten},
};
use hgl_ai_kit::{Hub, HubError, Revision, Time};
use serde::{Deserialize, Serialize};
use serde_json::json;

const PREFIX: &str = "doc.forge.comment.";
const HUB: &str = "the hub could not be read or written";

/// The comment went out, or was about to.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Sent {
    /// When it was sent, or when a later try found that this was not saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dispatched_at: Option<Time>,
    /// The forge took it or showed it once: it is never sent again, also if somebody then
    /// removes it or its marker.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    answered: bool,
}

/// Why a send did not succeed.
pub(super) enum Failed {
    /// The hub is away, and nothing was sent.
    Hub(String),
    /// The forge took nothing.
    Refused(String),
    /// It was sent at this time, and can still arrive.
    Unsure(String, Time),
}

impl Failed {
    pub fn why(self) -> String {
        match self {
            Self::Hub(why) | Self::Refused(why) | Self::Unsure(why, _) => why,
        }
    }
}

/// The record of one comment. Only who has the turn of its event has it.
pub(super) struct Record<'a> {
    hub: &'a dyn Hub,
    key: String,
    revision: Option<Revision>,
    sent: Option<Sent>,
}

impl<'a> Record<'a> {
    async fn read(hub: &'a dyn Hub, on: (&str, u64), marker: &str) -> Result<Self, String> {
        let (repo, number) = on;
        let key = format!("{PREFIX}{}", digest(&(repo, number, marker)));
        let doc = hub.doc_get(&key).await.map_err(|_| HUB)?;
        let revision = doc.as_ref().map(|doc| doc.revision);
        let sent = doc
            .map(|doc| serde_json::from_value::<Sent>(doc.value))
            .transpose()
            .map_err(|_| format!("the record {key} is not readable"))?;
        Ok(Self {
            hub,
            key,
            revision,
            sent,
        })
    }

    /// The forge shows this comment. An error: that is not saved, so the caller tries again.
    pub async fn confirm(hub: &'a dyn Hub, on: (&str, u64), marker: &str) -> Result<(), String> {
        let mut record = Self::read(hub, on, marker).await?;
        let mut sent = record.sent.clone().unwrap_or_default();
        if !sent.answered {
            sent.answered = true;
            record.save(Some(sent)).await.map_err(|_| HUB)?;
        }
        Ok(())
    }

    /// Of a comment that the forge does not show. None: it was written all the same, and
    /// somebody removed it. An error: it can still arrive. `read_at`: when the read of the
    /// forge began, as one that began too early does not show that it is missing.
    pub async fn missing(
        hub: &'a dyn Hub,
        on: (&str, u64),
        marker: &str,
        read_at: Time,
        settle_s: u32,
    ) -> Result<Option<Self>, String> {
        let mut record = Self::read(hub, on, marker).await?;
        let Some(sent) = record.sent.clone() else {
            return Ok(Some(record));
        };
        if sent.answered {
            return Ok(None);
        }
        let settle = chrono::Duration::seconds(settle_s.into());
        match sent.dispatched_at {
            Some(at) if read_at >= at + settle => return Ok(Some(record)),
            Some(_) => (),
            None => {
                // A stop came before the time was saved, so nobody knows it: it counts from now.
                let sent = Sent {
                    dispatched_at: Some(hub.clock().now()),
                    answered: false,
                };
                // Where this is not saved, the next try does it.
                let _ = record.save(Some(sent)).await;
            }
        }
        let (repo, number) = on;
        Err(format!(
            "the comment on {repo}#{number} was sent, and the forge does not say yet whether it \
             is there"
        ))
    }

    async fn save(&mut self, sent: Option<Sent>) -> Result<(), HubError> {
        self.revision = match (&sent, self.revision) {
            (Some(sent), Some(at)) => Some(self.hub.doc_update(&self.key, json!(sent), at).await?),
            (Some(sent), None) => Some(self.hub.doc_create(&self.key, json!(sent)).await?),
            (None, Some(at)) => {
                self.hub.doc_delete(&self.key, at).await?;
                None
            }
            (None, None) => None,
        };
        self.sent = sent;
        Ok(())
    }

    /// One POST of the comment. On success: when it was sent.
    pub async fn send(
        mut self,
        repo: &ForgejoForge,
        path: &str,
        text: &str,
        what: &str,
    ) -> Result<Time, Failed> {
        let earlier = self.sent.clone();
        let saved = self.save(Some(Sent::default())).await;
        saved.map_err(|_| Failed::Hub(HUB.into()))?;
        let (url, authorization) = (repo.url(path), repo.read_authorization());
        let body = json!({"body":text});
        let request = Request::write(
            Method::Post,
            &url,
            Some(&body),
            Some(&authorization),
            MAX_JSON,
        );
        let at = self.hub.clock().now();
        // The status alone decides: a broken body takes nothing back.
        let status = repo.transport.send_status(request).await;
        let nothing = match &status {
            Ok(status) => unwritten(*status),
            Err(err) => matches!(err, Error::NotSent),
        };
        let taken = match status {
            Ok(status) => landings::taken(status, what),
            Err(_) => Err(format!("no answer to the write: {what}")),
        };
        // Where one of these is not saved, the next try only waits longer.
        if nothing {
            // An earlier one is old enough to hold back no try.
            let _ = self.save(earlier).await;
        } else {
            let sent = Sent {
                dispatched_at: Some(at),
                answered: taken.is_ok(),
            };
            let _ = self.save(Some(sent)).await;
        }
        match taken {
            Ok(()) => Ok(at),
            Err(why) if nothing => Err(Failed::Refused(why)),
            Err(why) => Err(Failed::Unsure(why, at)),
        }
    }
}
