//! Provider order survives intervening reads, supplements and restarts.
use super::{BAD, Outcome, Record, UNAVAILABLE, lookup_error, open_value, put, state_key};
use crate::{adaptor::sync, fact::digest};
use hgl_ai_kit::{About, Hub, Revision};
use serde_json::{Value, json};
use std::collections::BTreeMap;

// A live snapshot, including a Ready supplement, replaces the open
// cursor. Keep provider order independently, scoped to the PR.
fn push_key(about: &About) -> String {
    format!(
        "doc.forge.last.{}",
        digest(&(&about.repo, None::<u64>, about.pr, "push"))
    )
}

async fn last_push(hub: &dyn Hub, key: &str) -> Outcome<(u64, Option<Revision>)> {
    match hub.doc_get(key).await.map_err(lookup_error)? {
        Some(doc) => Ok((doc.value.as_u64().ok_or(BAD)?, Some(doc.revision))),
        None => Ok((0, None)),
    }
}

// Read under the PR lock after draining pending publication. A saved
// creation intent alone does not prove an opening reached the stream.
pub(in crate::adaptor) async fn ready_progress(
    hub: &dyn Hub,
    repo: &str,
    pr: u64,
    pull: &Value,
) -> Outcome<Option<sync::Progress>> {
    let head = crate::sha_at(pull, "/head/sha").ok_or(BAD)?;
    let about = About {
        repo: Some(repo.into()),
        pr: Some(pr),
        head: Some(head.into()),
        ..Default::default()
    };
    let Some(last) = hub
        .doc_get(&state_key(&about, "open"))
        .await
        .map_err(lookup_error)?
    else {
        return Ok(None);
    };
    let cursor = last.value;
    if cursor.get("closed_head").is_some() {
        return Ok(None);
    }
    if let Some(previous) = crate::sha_at(&cursor, "/open_head") {
        return if previous == head {
            Ok(None)
        } else {
            Ok(Some(progress(&cursor)?))
        };
    }
    // An unchanged startup scan can leave a legacy cursor in place
    // beyond stream retention. Its digest still proves an exact match.
    if cursor["value"] == open_value(&about, pull) {
        return Ok(None);
    }
    let id = cursor["id"].as_str().ok_or(BAD)?;
    let Some(event) = hub.fetch(id).await.map_err(lookup_error)? else {
        // A different snapshot alone cannot prove a move. Require a
        // verified, unused timeline push before publishing the binding.
        return Ok(Some(sync::Progress::default()));
    };
    let previous = event.env.about.ok_or(BAD)?;
    if event.env.sender != "forge"
        || event.env.kind != "evt.forge.pr"
        || previous.repo != about.repo
        || previous.pr != about.pr
    {
        return Err(BAD);
    }
    Ok((previous.head.as_deref().ok_or(BAD)? != head).then(sync::Progress::default))
}

pub(super) fn progress(cursor: &Value) -> Outcome<sync::Progress> {
    match cursor.get("progress") {
        Some(saved) => serde_json::from_value(saved.clone()).map_err(|_| BAD),
        None => Ok(sync::Progress::default()),
    }
}

impl Record {
    pub(super) async fn stage_push(
        &mut self,
        hub: &dyn Hub,
        staged: &mut BTreeMap<String, Value>,
    ) -> Outcome<()> {
        let key = push_key(&self.about);
        let through = match staged.get(&key) {
            Some(value) => value.as_u64().ok_or(BAD)?,
            None => last_push(hub, &key).await?.0,
        };
        let push = self.body["push"].as_u64().ok_or(BAD)?;
        if push <= through {
            if self.about.issue.is_some() {
                return Err(UNAVAILABLE);
            }
            // Keep the evidence, never expose a superseded head or
            // its thread count, even if its own webhook was missed.
            self.historical = true;
            self.state = None;
        } else {
            staged.insert(key, json!(push));
        }
        Ok(())
    }

    fn position(&self) -> Option<u64> {
        self.observed_push.or_else(|| self.body["push"].as_u64())
    }

    pub(super) async fn finish_order(&self, hub: &dyn Hub) -> Outcome<()> {
        // Finish the order write under the pending batch, including
        // after recovery found the receipt and skipped publication.
        if let Some(push) = self.position()
            && !self.historical
        {
            let key = push_key(&self.about);
            let (through, revision) = last_push(hub, &key).await?;
            if push > through {
                put(hub, &key, json!(push), revision).await?;
            }
        }
        Ok(())
    }

    pub(super) fn advance_progress(&self, previous: &Value, value: &mut Value) -> Outcome<()> {
        if self.about.issue.is_none() && previous.get("progress").is_none() {
            return Ok(());
        }
        let mut seen = progress(previous)?;
        if let Some(push) = self.position() {
            seen.through = push;
            seen.moves.clear();
        } else if let Some(head) = self.about.head.as_ref()
            && let Some(old) = crate::sha_at(previous, "/open_head")
            && old != head
        {
            seen.moves.push(head.clone());
        }
        value["progress"] = json!(seen);
        Ok(())
    }
}
