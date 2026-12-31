//! Provider order survives intervening reads, supplements and restarts.
use super::{
    BAD, ForgejoForge, Outcome, Record, UNAVAILABLE, lookup_error, open_value, put, state_key,
};
use crate::{adaptor::sync, fact::digest};
use axum::http::StatusCode;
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

/// What the stream last said of an open pull request.
pub(in crate::adaptor) struct Published {
    pub head: Option<String>,
    /// The last push record that it accounts for; 0 for none.
    pub push: u64,
    pub progress: Option<sync::Progress>,
}

pub(in crate::adaptor) async fn published(
    hub: &dyn Hub,
    repo: &ForgejoForge,
    pr: u64,
) -> Outcome<Option<Published>> {
    let about = About {
        repo: Some(repo.repo.clone()),
        pr: Some(pr),
        ..Default::default()
    };
    let (push, _) = last_push(hub, &push_key(&about)).await?;
    let doc = hub
        .doc_get(&state_key(&about, "open"))
        .await
        .map_err(lookup_error)?;
    doc.filter(|doc| doc.value["unpublished"] != true)
        .map(|doc| {
            Ok(Published {
                head: crate::sha_at(&doc.value, "/open_head").map(str::to_owned),
                push,
                progress: match doc.value.get("progress") {
                    Some(_) => Some(progress(&doc.value)?),
                    None => None,
                },
            })
        })
        .transpose()
}

// Before open_head was stored, the event was the only source of the
// published head. An exact opening digest also works after retention.
async fn legacy_head(
    hub: &dyn Hub,
    cursor: &Value,
    about: &About,
    pull: Option<&Value>,
) -> Outcome<Option<String>> {
    if pull.is_some_and(|pull| cursor["value"] == open_value(about, pull)) {
        return Ok(about.head.clone());
    }
    let id = cursor["id"].as_str().ok_or(BAD)?;
    let Some(event) = hub.fetch(id).await.map_err(lookup_error)? else {
        return Ok(None);
    };
    let previous = event.env.about.ok_or(BAD)?;
    if event.env.sender != "forge"
        || event.env.kind != "evt.forge.pr"
        || previous.repo != about.repo
        || previous.pr != about.pr
    {
        return Err(BAD);
    }
    let head = previous
        .head
        .filter(|h| crate::fact::exact_commit(h))
        .ok_or(BAD)?;
    Ok(Some(head))
}

// Pending publications carry the same hint as a saved cursor. Remove it
// before deserialization can turn an absent creation time into JSON null.
pub(super) fn discard_legacy_anchor(saved: &mut Value) {
    if saved["anchor"].is_object() && saved["anchor"].get("created").is_none() {
        saved["anchor"] = Value::Null;
    }
}

pub(super) fn progress(cursor: &Value) -> Outcome<sync::Progress> {
    let mut saved = cursor
        .get("progress")
        .cloned()
        .unwrap_or_else(|| json!({"through": 0, "moves": [], "anchor": cursor["anchor"]}));
    // ID-only positions can skip a push written at a second boundary.
    // Rebuild these hints without losing the published push or pending moves.
    discard_legacy_anchor(&mut saved);
    if saved["reopen_action"][1].is_u64() {
        saved["reopen_action"] = Value::Null;
    }
    serde_json::from_value(saved).map_err(|_| BAD)
}

// A closure can be published before the preceding reopen. Fold the
// provisional observation and the stored pull ref into the pending
// visits without advancing either provider position.
pub(super) fn close_progress(previous: &Value, value: &mut Value) -> Outcome<()> {
    if previous.get("progress").is_none() {
        return Ok(());
    }
    let mut seen = progress(previous)?;
    let anchor = crate::sha_at(previous, "/open_head")
        .or_else(|| crate::sha_at(previous, "/closed_head"))
        .or_else(|| crate::sha_at(previous, "/create_head"));
    for head in [
        crate::sha_at(previous, "/observed_head"),
        crate::sha_at(value, "/closed_head"),
    ]
    .into_iter()
    .flatten()
    {
        if seen.moves.last().map(String::as_str).or(anchor) != Some(head) {
            if seen.moves.is_empty() {
                seen.gap_start = anchor.map(str::to_owned);
            }
            seen.moves.push(head.to_owned());
        }
    }
    value["progress"] = json!(seen);
    Ok(())
}

// A signed push may arrive on either side of the closure publication.
// Read its opening without treating the closed branch as a live move.
pub(in crate::adaptor) async fn saved_origin(
    hub: &dyn Hub,
    repo: &ForgejoForge,
    pr: u64,
) -> Outcome<sync::Origin> {
    let about = About {
        repo: Some(repo.repo.clone()),
        pr: Some(pr),
        ..Default::default()
    };
    let Some(doc) = hub
        .doc_get(&state_key(&about, "open"))
        .await
        .map_err(lookup_error)?
    else {
        return Ok(sync::Origin::default());
    };
    Ok(progress(&doc.value)?.origin())
}

// A verified create can precede the first opening. Track exact tips
// here until publication, without manufacturing an event or a receipt.
// All callers hold the PR lock and have drained the pending batch.
pub(in crate::adaptor) async fn begin_claim(
    hub: &dyn Hub,
    repo: &ForgejoForge,
    pr: u64,
    pull: &Value,
    create_head: Option<&str>,
    empty_opening: Option<&str>,
) -> Outcome<()> {
    let about = About {
        repo: Some(repo.repo.clone()),
        pr: Some(pr),
        ..Default::default()
    };
    let key = state_key(&about, "open");
    let (mut cursor, revision) = match hub.doc_get(&key).await.map_err(lookup_error)? {
        Some(doc) => {
            // A scan can precede the write of the create response.
            if empty_opening.is_none()
                && (create_head.is_none() || progress(&doc.value)?.opening.is_some())
            {
                return Ok(());
            }
            (doc.value, Some(doc.revision))
        }
        None => {
            let opening = match create_head.or(empty_opening) {
                Some(head) => head.to_owned(),
                None => sync::opening_head(repo, pr, pull).await?,
            };
            (json!({"unpublished":true, "create_head":opening}), None)
        }
    };
    // The feed can lack the opening for good. Keep what the claim knew.
    let mut seen = progress(&cursor)?;
    if seen.opening.is_none() {
        seen.opening = create_head
            .or_else(|| crate::sha_at(&cursor, "/create_head"))
            .map(str::to_owned);
    }
    if let Some(head) = empty_opening {
        if let Some(previous) = seen.empty_opening {
            return if previous == head { Ok(()) } else { Err(BAD) };
        }
        // A scan while POST was in flight used the pre-create activity
        // as its anchor. Rebase only that first observation before any
        // verified position, preserving all subsequent visits.
        if seen.through == 0 && seen.claimed == 0 {
            if cursor["unpublished"] == true {
                cursor["create_head"] = json!(head);
                if cursor["observed_head"] == head {
                    cursor.as_object_mut().ok_or(BAD)?.remove("observed_head");
                }
            }
            if seen.moves.first().is_some_and(|first| first == head) {
                seen.moves.remove(0);
                seen.gap_start = (!seen.moves.is_empty()).then(|| head.to_owned());
            }
        }
        // Rebase only counts which included the verified opening edge.
        // In particular, a lagging feed can include that edge in its
        // length while the update minimum came solely from live reads.
        if seen.updates_first.take().as_deref() == Some(head) {
            seen.updates = seen.updates.checked_sub(1).ok_or(BAD)?;
        }
        if seen.length_first.take().as_deref() == Some(head) {
            seen.activity_length = seen.activity_length.checked_sub(1).ok_or(BAD)?;
        }
        // A scan may have counted this opening as an update.
        seen.anchor = None;
        seen.empty_opening = Some(head.to_owned());
    }
    cursor["progress"] = json!(seen);
    put(hub, &key, cursor, revision).await?;
    Ok(())
}

pub(in crate::adaptor) enum Observation<'a> {
    Branch { head: &'a str, verified_open: bool },
    Index(&'a Value),
    Claim { head: &'a str, index: usize },
    Snapshot { pull: &'a Value, assigned: bool },
}

// Called once per live read under the PR lock, after pending publication
// has drained. The first observation is provisional until we can check
// the histories. A successful publication replaces the cursor. If the
// attempt stops early, a retry of that same head can still verify it.
// A different head must account for the missed observation in order.
pub(in crate::adaptor) async fn observe_cursor(
    hub: &dyn Hub,
    repo: &ForgejoForge,
    pr: u64,
    observation: Observation<'_>,
) -> Outcome<(bool, sync::Progress)> {
    let (head, pull, assigned) = match observation {
        Observation::Branch { head, .. } | Observation::Claim { head, .. } => (head, None, true),
        Observation::Index(pull) => (
            crate::sha_at(pull, "/head/sha").ok_or(BAD)?,
            Some(pull),
            true,
        ),
        Observation::Snapshot { pull, assigned } => (
            crate::sha_at(pull, "/head/sha").ok_or(BAD)?,
            Some(pull),
            assigned,
        ),
    };
    let about = About {
        repo: Some(repo.repo.clone()),
        pr: Some(pr),
        head: Some(head.into()),
        ..Default::default()
    };
    let key = state_key(&about, "open");
    let Some(doc) = hub.doc_get(&key).await.map_err(lookup_error)? else {
        if matches!(observation, Observation::Claim { .. }) {
            return Err(UNAVAILABLE);
        }
        return Ok((false, sync::Progress::default()));
    };
    let mut cursor = doc.value;
    let mut seen = progress(&cursor)?;
    let closed = cursor.get("closed_head").is_some();
    // A Ready preflight can read the branch before it checks the PR.
    // A branch alone can move while closed. Once open, retain exact
    // observations even if no webhook has published the reopen yet.
    let reopened = if closed
        && matches!(
            observation,
            Observation::Branch {
                verified_open: false,
                ..
            }
        ) {
        let item = repo
            .pr_value(&repo.repo, pr, crate::MAX_JSON)
            .await
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
        if item["number"] != pr || item["state"] != "open" {
            return Ok((false, seen));
        }
        (item["head"]["sha"] != head).then_some(item)
    } else {
        None
    };
    // Commit each imported tip and its position in the same cursor
    // write. Replay after a failed write or a scan cannot invent moves.
    if let Observation::Claim { index, .. } = observation {
        if index < seen.claimed {
            return Ok((false, seen));
        }
        if index != seen.claimed || !crate::fact::exact_commit(head) {
            return Err(BAD);
        }
        seen.claimed += 1;
    }
    let tracked = cursor.get("progress").is_some();
    if !tracked && !assigned {
        return Ok((false, seen));
    }
    // Save the exact snapshot even if the provider lookup fails.
    // A retry must still see the closure and any intervening visit.
    let boundary = if tracked
        && let Observation::Snapshot { pull, .. } = observation
        && let Some(close) = cursor["close_id"].as_u64()
        && seen.reopen_action.is_none_or(|(id, _)| id < close)
    {
        sync::reopen_boundary(repo, pr, pull, close, &seen.origin()).await
    } else {
        Ok(None)
    };
    if let Ok(Some(action)) = boundary {
        seen.reopen_action = Some(action);
    }
    let unpublished = cursor["unpublished"] == true;
    let legacy = !closed && !unpublished && cursor.get("open_head").is_none();
    let mut recovered = None;
    if legacy {
        recovered = legacy_head(hub, &cursor, &about, pull).await?;
        // After a failed comparison this snapshot may never be seen
        // again. Only the stored digest can anchor an expired event.
        if recovered.is_none()
            && matches!(observation, Observation::Branch { .. })
            && let Ok(snapshot) = repo.pr_value(&repo.repo, pr, crate::MAX_JSON).await
            && snapshot["number"] == pr
            && snapshot["state"] == "open"
            && let Some(indexed) = crate::sha_at(&snapshot, "/head/sha")
        {
            let candidate = About {
                head: Some(indexed.into()),
                ..about.clone()
            };
            if cursor["value"] == open_value(&candidate, &snapshot) {
                recovered = candidate.head;
            } else if indexed != head {
                seen.indexed.insert(indexed.to_owned());
            }
        }
    }
    if let Some(previous) = recovered {
        // A ref alone cannot match the opening digest. The PR read can
        // still prove that this provisional observation was unchanged.
        if cursor["observed_head"] == previous {
            cursor.as_object_mut().ok_or(BAD)?.remove("observed_head");
        }
        cursor["open_head"] = json!(previous);
    }
    // With an expired event and a different digest we still need an
    // unused push. Never install the new observation as the old head.
    let previous = crate::sha_at(
        &cursor,
        if closed {
            "/closed_head"
        } else if unpublished {
            "/create_head"
        } else {
            "/open_head"
        },
    );
    // Publication must still reopen the PR, even at a different tip.
    let moved = !closed && !unpublished && previous != Some(head);
    let first = cursor
        .get("observed_head")
        .map(|_| crate::sha_at(&cursor, "/observed_head").ok_or(BAD))
        .transpose()?;
    let last = seen.moves.last().map(String::as_str).or(first).or(previous);
    let mut retain_index = |item: &Value| -> Outcome<bool> {
        let head = crate::sha_at(item, "/head/sha").ok_or(BAD)?;
        // An older indexed revision can repeat a known head. A newer
        // one may witness a return between two identical exact reads.
        let known = previous == Some(head)
            || first == Some(head)
            || seen.gap_start.as_deref() == Some(head)
            || seen.moves.iter().any(|h| h == head);
        let published = sync::date(if closed {
            &cursor["closed_at"]
        } else {
            &cursor["open_revision"]
        });
        let indexed = sync::date(&item["updated_at"]);
        let newer = match (published, indexed) {
            (Some(published), Some(indexed)) => indexed > published,
            _ => {
                !closed
                    && !unpublished
                    && previous == Some(head)
                    && cursor["value"] != open_value(&about, item)
            }
        };
        if known && !newer {
            return Ok(false);
        }
        let added = seen.indexed.insert(head.to_owned());
        if previous == Some(head)
            && newer
            && let Some(at) = indexed
            && (added || seen.revisions.get(head).is_some_and(|saved| *saved < at))
        {
            // Keep the latest disagreement. A revision alone cannot
            // distinguish a return from an edit at the previous head.
            seen.revisions.insert(head.to_owned(), at);
            return Ok(true);
        }
        Ok(added)
    };
    if let Observation::Index(item) = observation {
        if !retain_index(item)? {
            return Ok((moved, seen));
        }
    } else {
        // A failed comparison can make this the only read of a
        // disagreeing reopen snapshot. Save it with the exact tip.
        let indexed = match &reopened {
            Some(item) => retain_index(item)?,
            None => false,
        };
        if last == Some(head) {
            if !indexed
                && matches!(boundary, Ok(None))
                && tracked
                && !legacy
                && !matches!(observation, Observation::Claim { .. })
            {
                return Ok((moved, seen));
            }
        } else if seen.moves.is_empty() && first.is_none() {
            cursor["observed_head"] = json!(head);
        } else {
            if let Some(first) = first {
                seen.gap_start = previous.map(str::to_owned);
                seen.moves.push(first.to_owned());
                cursor.as_object_mut().ok_or(BAD)?.remove("observed_head");
            }
            seen.moves.push(head.to_owned());
        }
    }
    // An opening from a scan or hook can precede the first binding.
    // Subsequent scans and hooks must retain its observations too.
    cursor["progress"] = json!(seen);
    put(hub, &key, cursor, Some(doc.revision)).await?;
    boundary?;
    Ok((moved, seen))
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
                stale = !moved || seen.live || seen.needs_sync || seen.has_gap();
            } else if seen.has_gap()
                || seen.needs_sync
                || (seen.empty_opening.is_some() && seen.through == 0)
            {
                let pr = self.about.pr.ok_or(BAD)?;
                match sync::current_position(repo, pr, pull, &seen, moved, Some(push)).await? {
                    found if found.push == Some(push) => {
                        self.observed_updates = found.updates;
                        self.anchor = found.anchor;
                    }
                    // The saved prefix is still ambiguous. Do not
                    // spend this push on a receipt.
                    sync::Position { push: None, .. } => return Ok(false),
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
            if let Some(anchor) = previous.get("anchor") {
                value["anchor"] = anchor.clone();
            }
            return Ok(());
        }
        let mut seen = progress(previous)?;
        // Even if neither feed has caught up, every observed change of
        // head requires at least one more update. Never lose an earlier
        // lower bound when a later read returns a shorter history.
        let published = crate::sha_at(previous, "/open_head")
            .or_else(|| crate::sha_at(previous, "/closed_head"));
        if let Some(old) = published
            && self.about.head.as_deref() != Some(old)
        {
            if !self.is_push() && self.about.issue.is_none() {
                if seen.live
                    && !seen.needs_sync
                    && self.observed_updates <= seen.updates.max(seen.activity_length)
                    && self.observed_push.is_none()
                {
                    seen.needs_sync = true;
                }
                seen.live = true;
            }
            seen.updates = seen.updates.checked_add(1).ok_or(BAD)?;
        }
        if self.is_push() || self.about.issue.is_some() {
            seen.live = false;
            seen.needs_sync = false;
            seen.activity_length = 0;
            seen.length_first = None;
        } else if let Some(length) = self.activity_length {
            seen.activity_length = length;
            seen.length_first.clone_from(&self.activity_first);
        }
        if self.observed_updates > seen.updates {
            seen.updates = self.observed_updates;
            seen.updates_first.clone_from(&self.activity_first);
        }
        if self.anchor.is_some() {
            seen.anchor.clone_from(&self.anchor);
        }
        if let Some(push) = self.position() {
            // Ready and signed gap recovery checked the entire feed.
            // An ordinary snapshot supplies only a lower bound.
            if self.about.issue.is_some() || (self.is_push() && self.observed_updates > 0) {
                seen.verified_position = Some((push, self.observed_updates));
            }
            seen.through = push;
            seen.moves.clear();
            seen.indexed.clear();
            seen.revisions.clear();
            seen.gap_start = None;
        } else if let Some(head) = self.about.head.as_ref()
            // A scan may first publish the very tip recovered from
            // the claim. Keep that move pending until it is proved.
            && let Some(old) = published.or_else(|| crate::sha_at(previous, "/create_head"))
            && old != head
        {
            if seen.moves.is_empty() {
                seen.gap_start = Some(old.to_owned());
            }
            if seen.moves.last() != Some(head) {
                seen.moves.push(head.clone());
            }
        }
        value["progress"] = json!(seen);
        Ok(())
    }
}
