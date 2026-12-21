//! Provider order survives intervening reads, supplements and restarts.
use super::{
    BAD, ForgejoForge, Outcome, Record, UNAVAILABLE, lookup_error, open_value, put, state_key,
};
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
) -> Outcome<(bool, sync::Progress)> {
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
        return Ok((false, sync::Progress::default()));
    };
    let cursor = last.value;
    if cursor.get("closed_head").is_some() {
        return Ok((false, sync::Progress::default()));
    }
    if let Some(previous) = crate::sha_at(&cursor, "/open_head") {
        return Ok((previous != head, progress(&cursor)?));
    }
    // An unchanged startup scan can leave a legacy cursor in place
    // beyond stream retention. Its digest still proves an exact match.
    if cursor["value"] == open_value(&about, pull) {
        return Ok((false, sync::Progress::default()));
    }
    let id = cursor["id"].as_str().ok_or(BAD)?;
    let Some(event) = hub.fetch(id).await.map_err(lookup_error)? else {
        // A different snapshot alone cannot prove a move. Require a
        // verified, unused timeline push before publishing the binding.
        return Ok((true, sync::Progress::default()));
    };
    let previous = event.env.about.ok_or(BAD)?;
    if event.env.sender != "forge"
        || event.env.kind != "evt.forge.pr"
        || previous.repo != about.repo
        || previous.pr != about.pr
    {
        return Err(BAD);
    }
    Ok((
        previous.head.as_deref().ok_or(BAD)? != head,
        sync::Progress::default(),
    ))
}

pub(super) fn progress(cursor: &Value) -> Outcome<sync::Progress> {
    match cursor.get("progress") {
        Some(saved) => serde_json::from_value(saved.clone()).map_err(|_| BAD),
        None => Ok(sync::Progress::default()),
    }
}

// Under the PR lock, after draining the prior batch. A single signed
// revision can match several rows. Its newest match is one observation,
// never independent confirmation of its own earlier matches. Keep it
// across restart without advancing the publication cursor.
pub(super) async fn remember_delivery(
    hub: &dyn Hub,
    repo: &str,
    pr: u64,
    push: u64,
    pull: &Value,
) -> Outcome<()> {
    let about = About {
        repo: Some(repo.into()),
        pr: Some(pr),
        ..Default::default()
    };
    let key = state_key(&about, "open");
    let Some(mut cursor) = hub.doc_get(&key).await.map_err(lookup_error)? else {
        return Ok(());
    };
    let mut seen = progress(&cursor.value)?;
    if seen.needs_sync && push > seen.through && !seen.signed.contains_key(&push) {
        let moved = cursor.value["open_head"] != pull["head"]["sha"];
        seen.signed.insert(push, seen.visit(moved));
        cursor.value["progress"] = json!(seen);
        hub.doc_update(&key, cursor.value, cursor.revision)
            .await
            .map_err(|_| UNAVAILABLE)?;
    }
    Ok(())
}

impl Record {
    pub(super) async fn stage_push(
        &mut self,
        hub: &dyn Hub,
        repo: &ForgejoForge,
        pull: &Value,
        staged: &mut BTreeMap<String, Value>,
    ) -> Outcome<bool> {
        let key = push_key(&self.about);
        let through = match staged.get(&key) {
            Some(value) => value.as_u64().ok_or(BAD)?,
            None => last_push(hub, &key).await?.0,
        };
        let push = self.body["push"].as_u64().ok_or(BAD)?;
        // Both histories can have missed an entire return at the time
        // of a Ready. A delayed delivery for another SHA cannot advance
        // a bound cursor already at the live head, or resolve a gap that
        // requires a signed synchronization for the current head.
        let mut stale = push <= through;
        if !stale
            && self.about.issue.is_none()
            && let Some(state) = &self.state
            && let Some(head) = crate::sha_at(pull, "/head/sha")
            && let Some(cursor) = hub.doc_get(&state.key).await.map_err(lookup_error)?
            && cursor.value.get("progress").is_some()
        {
            let seen = progress(&cursor.value)?;
            let moved = cursor.value["open_head"] != head;
            if self.about.head.as_deref() != Some(head) {
                // A live read may already have counted this intermediate
                // push in its activity position before its timeline row
                // arrived. Follow the current snapshot without rewinding.
                stale = !moved || seen.live || seen.needs_sync;
            } else if seen.needs_sync {
                let pr = self.about.pr.ok_or(BAD)?;
                match sync::current_position(repo, pr, pull, &seen, moved, Some(push)).await? {
                    (Some(id), updates) if id == push => self.observed_updates = updates,
                    // Evidence saved by remember_delivery is still
                    // ambiguous. Do not spend this push on a receipt.
                    (None, _) => return Ok(false),
                    _ => stale = true,
                }
            }
        }
        if stale {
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
        Ok(true)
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
        // Even if neither feed has caught up, every observed change of
        // head requires at least one more update. Never lose an earlier
        // lower bound when a later read returns a shorter history.
        if let Some(old) = crate::sha_at(previous, "/open_head")
            && self.about.head.as_deref() != Some(old)
        {
            if !self.is_push() && self.about.issue.is_none() {
                if seen.live
                    && !seen.needs_sync
                    && self.observed_updates <= seen.updates.max(seen.activity_length)
                    && self.observed_push.is_none()
                {
                    // A visit at through is relevant to a later return
                    // but cannot be required again after that position.
                    if seen.moves.is_empty() {
                        seen.gap_start = Some(old.to_owned());
                    }
                    seen.needs_sync = true;
                }
                seen.live = true;
            }
            seen.updates = seen.updates.checked_add(1).ok_or(BAD)?;
        }
        if self.is_push() || self.about.issue.is_some() {
            seen.live = false;
            seen.needs_sync = false;
            seen.gap_start = None;
            seen.signed.clear();
            seen.activity_length = 0;
        } else if let Some(length) = self.activity_length {
            seen.activity_length = length;
        }
        seen.updates = seen.updates.max(self.observed_updates);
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
