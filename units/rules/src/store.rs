//! The current document is the commit point. A compare-and-set on the
//! journal reserves the next edit before that write. A second writer (or
//! a restarted service) finishes the same plan before planning its own.
//! No host-local lock, clock lease, or assumption of consecutive revisions.
use crate::{
    RULES, edit, flow, landing_check, operating,
    runbook::{key_revision, revision_key},
    schema, validate, waiver,
};
use anyhow::{Context, Result, bail, ensure};
use hgl_ai_kit::{
    Doc, Draft, EventStep, Hub, HubError, Message, Place, Reply, Revision, State, Time,
    clock::utc_stamp, hub,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const JOURNAL: &str = "doc.rules.journal";
/// What the reply's envelope, or the receipt's fingerprint, adds to an answer.
const ANSWER_SPARE: usize = 16 * 1024;
const RECOVERY_REASON: &str = "recover missing rules";

/// Every attempt lost a document or event position to another writer.
#[derive(Debug, thiserror::Error)]
#[error("rules kept changing, retry")]
struct Contended;

pub enum Input<'a> {
    Initialize,
    Request(&'a Message),
    Tick(Time),
    HeadChanged,
}

#[derive(Serialize, Deserialize)]
struct Plan {
    base: Revision,
    document: Value,
    event: Value,
    fingerprint: String,
    // Only the rules writer sets this, after authorization and validation.
    // Older plans carry no authenticated evidence of who changed review.
    #[serde(default)]
    review_checked: bool,
    // What the lander found wrong before this edit too. Only it can tell, so unlike
    // the other warnings these cannot be worked out again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    landing_warnings: Vec<String>,
}

pub async fn cas(
    h: &dyn Hub,
    key: &str,
    value: Value,
    old: Option<&Doc>,
) -> hub::Result<Option<Revision>> {
    let result = match old {
        None => h.doc_create(key, value).await,
        Some(d) => h.doc_update(key, value, d.revision).await,
    };
    match result {
        Ok(rev) => Ok(Some(rev)),
        Err(HubError::Conflict { .. }) => Ok(None),
        Err(e) => Err(e),
    }
}

// v2 runbook archive: an existing entry is success only for identical content.
// Return the hub's write time for a previous entry, None for a fresh write.
async fn once(h: &dyn Hub, key: &str, value: Value) -> Result<Option<Time>> {
    if cas(h, key, value.clone(), None).await?.is_none() {
        let previous = h
            .doc_get(key)
            .await?
            .filter(|d| d.value == value)
            .context("history disagrees with committed change")?;
        return Ok(Some(previous.created));
    }
    Ok(None)
}
// A bucket write can be visible before finish archives it. Never restore a
// review policy from that write alone, or from a different revision's event.
fn check_archive(n: u64, document: &Value, archive: Option<&Doc>) -> Result<()> {
    if document.get("review").is_some() {
        let kept = &archive.context("missing review history")?.value;
        let event = &kept["event"];
        ensure!(
            kept["review_checked"] == true
                && event["revision"] == n
                && schema::accepts("evt.rules.changed.v1", event),
            "invalid review history"
        );
        // The contract permits older events without by or line. This
        // writer always supplies both, even for expiry and recovery.
        edit::check_attribution(event)?;
        let verb = kept["verb"].as_str().context("missing review verb")?;
        let origin_matches = match (verb, event.get("request"), event.get("reverted_to")) {
            ("set" | "unset", Some(_), None) | ("revert", Some(_), Some(_)) => true,
            ("revert", None, Some(_)) => {
                event["by"] == "rules" && event["reason"] == RECOVERY_REASON
            }
            ("ended", None, None) => event["by"] == "rules",
            _ => false,
        };
        ensure!(
            origin_matches && kept.get("request") == Some(&event["request"]),
            "inconsistent review origin"
        );
        ensure!(
            event["line"] == decision_line(event, verb, Revision(n)),
            "inconsistent review decision line"
        );
    }
    ensure!(
        archive.is_none_or(|d| d.value["document"] == *document),
        "revision differs from archive"
    );
    Ok(())
}

// The base writer stored exactly the document and event. Recognize that
// shape only for repair of a settled head, never as proof for any reader.
fn legacy_review(n: u64, document: &Value, archive: &Doc) -> bool {
    let kept = &archive.value;
    let event = &kept["event"];
    document.get("review").is_some()
        && kept.as_object().is_some_and(|fields| fields.len() == 2)
        && kept["document"] == *document
        && event["revision"] == n
        && schema::accepts("evt.rules.changed.v1", event)
        && edit::check_attribution(event).is_ok()
        && event["line"].is_string()
}

// The public current read checks the independent archive even after the
// notification ages out of EVT. Historical reads use the same comparison.
pub async fn current(h: &dyn Hub) -> Result<Doc> {
    let doc = h.doc_get(RULES).await?.context("rules not initialized")?;
    if doc.value.get("review").is_some() {
        let archive = h.doc_get(&revision_key(doc.revision.0)).await?;
        check_archive(doc.revision.0, &doc.value, archive.as_ref())?;
    }
    Ok(doc)
}

pub async fn at(h: &dyn Hub, n: u64) -> Result<Value> {
    let archived = h.doc_get(&revision_key(n)).await?;
    let document = h
        .doc_get_at(RULES, Revision(n))
        .await?
        .map(|d| d.value)
        .or_else(|| archived.as_ref()?.value.get("document").cloned())
        .context("unknown rules revision")?;
    check_archive(n, &document, archived.as_ref())?;
    Ok(document)
}
/// The revisions that the archive holds, oldest first.
pub async fn revisions(h: &dyn Hub) -> Result<Vec<u64>> {
    let keys = h.doc_keys("doc.rules.archive.").await?;
    let mut revisions: Vec<_> = keys.iter().filter_map(|s| key_revision(s)).collect();
    revisions.sort_unstable();
    Ok(revisions)
}
pub async fn log(h: &dyn Hub) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    for n in revisions(h).await? {
        let mut value = h
            .doc_get(&revision_key(n))
            .await?
            .context("missing archive")?
            .value;
        out.push(value["event"].take());
    }
    Ok(out)
}
pub(crate) fn receipt(id: &str) -> String {
    format!("doc.rules.request.{:x}", Sha256::digest(id.as_bytes()))
}

// The warnings are for the asker alone. The journal has no copy, so they cost an edit
// none of its room, and whoever finishes a plan works out the same ones.
fn answer(state: &str, rev: Revision, document: &Value, keys: &Value) -> Value {
    let mut result = json!({"state":state,"revision":rev});
    let mut warnings = validate::warnings(document, keys);
    warnings.extend(
        validate::rows(keys)
            .filter_map(Value::as_str)
            .filter_map(|key| waiver::consequence(document, key)),
    );
    if !warnings.is_empty() {
        result["warnings"] = json!(warnings);
    }
    result
}

fn decision_line(event: &Value, verb: &str, revision: Revision) -> String {
    let stamp = event["stamp"].as_str().unwrap();
    let reason = event["reason"].as_str().unwrap();
    let key = event["keys"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(",");
    format!("{stamp} rules {verb} {key} (revision {revision}): {reason}")
}

async fn reserve(h: &dyn Hub, claim: Revision) -> Result<Option<(Revision, u64)>> {
    let Some(mut journal) = h.doc_get(JOURNAL).await?.filter(|j| j.revision == claim) else {
        return Ok(None);
    };
    let tail = h.events_tail().await?.seq;
    journal.value["tail"] = json!(tail);
    match h.doc_update(JOURNAL, journal.value, claim).await {
        Ok(next) => Ok(Some((next, tail))),
        Err(HubError::Conflict { .. }) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

// All helpers of a claim may append only at the same next place. Even if a
// publish reaches the hub after duplicate expiry, it cannot take that place
// twice. Only replace a reservation when another event has occupied it.
async fn publish_change(
    h: &dyn Hub,
    mut claim: Revision,
    mut reserved: Option<u64>,
    archived: Option<Time>,
    id: &str,
    event: &Value,
    attempts: usize,
) -> Result<Option<Revision>> {
    let draft = Draft::new("evt.rules.changed", event.clone()).id(id);
    // A legacy writer did not reserve a place. Also retain the lookup for
    // old or future-dated archives. Age alone never authorizes an append.
    let recent = archived.is_none_or(|created| {
        (h.clock().now() - created)
            .to_std()
            .is_ok_and(|age| age < hgl_ai_kit::testing::layout::DUPLICATE_WINDOW)
    });
    if (reserved.is_none() || !recent) && h.fetch(id).await?.is_some() {
        return Ok(Some(claim));
    }
    for _ in 0..attempts {
        // Only the first attempt can use the journal's original reservation.
        let tail = if let Some(seq) = reserved.take() {
            seq
        } else {
            let Some((next, seq)) = reserve(h, claim).await? else {
                return Ok(None);
            };
            claim = next;
            seq
        };
        match h.publish(draft.clone().expected_events_tail(tail)).await {
            Ok(_) => return Ok(Some(claim)),
            Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e.into()),
        }
        let after = Place::new(hub::EVENTS, tail);
        let through = h.events_tail().await?;
        ensure!(through.seq > tail, "event stream moved backwards");
        let published = match h
            .event_next(std::slice::from_ref(&draft.kind), &after, &through)
            .await?
        {
            EventStep::Event(m) => m.env.id == id,
            EventStep::Passed(_) => false,
            _ => h.fetch(id).await?.is_some(),
        };
        if published {
            return Ok(Some(claim));
        }
    }
    Err(Contended.into())
}

// After any stop the journal still names the same base and complete result.
// Another helper can have finished the plan and advanced the journal.
async fn finish(
    h: &dyn Hub,
    claim: Revision,
    plan: Plan,
    tail: Option<u64>,
) -> Result<Option<Value>> {
    let old = h.doc_get(RULES).await?;
    let current = old.as_ref().map_or(Revision(0), |d| d.revision);
    let revision = if current == plan.base {
        let Some(rev) = cas(h, RULES, plan.document.clone(), old.as_ref()).await? else {
            return Ok(None);
        };
        rev
    } else {
        if h.doc_get(JOURNAL)
            .await?
            .is_none_or(|d| d.revision != claim)
        {
            return Ok(None);
        }
        ensure!(
            old.is_some_and(|d| d.value == plan.document),
            "unexpected change outside the rules writer"
        );
        current
    };
    let mut event = plan.event;
    let verb = event.as_object_mut().unwrap().remove("verb").unwrap();
    event["revision"] = json!(revision);
    event["line"] = json!(decision_line(&event, verb.as_str().unwrap(), revision));
    ensure!(
        schema::accepts("evt.rules.changed.v1", &event),
        "invalid change event"
    );
    let mut archive = json!({"document":plan.document,"event":event});
    if plan.document.get("review").is_some() {
        archive["review_checked"] = json!(plan.review_checked);
        archive["verb"] = verb;
        // Explicit null distinguishes automatic recovery or expiry from
        // an edit whose request id was lost from the retained event.
        archive["request"] = event["request"].clone();
    }
    let archived = once(h, &revision_key(revision.0), archive).await?;
    let id = format!("rules-rev-{revision}");
    let attempts = operating::count(&plan.document, "attempts", crate::ATTEMPTS);
    let Some(claim) = publish_change(h, claim, tail, archived, &id, &event, attempts).await? else {
        return Ok(None);
    };
    let mut result = json!({"state":"changed","revision":revision});
    // An expiry or a recovery has no asker to warn.
    if let Some(id) = event["request"].as_str() {
        result = answer("changed", revision, &plan.document, &event["keys"]);
        if !plan.landing_warnings.is_empty() {
            let mut warnings = plan.landing_warnings;
            warnings.extend(
                validate::rows(&result["warnings"])
                    .filter_map(Value::as_str)
                    .map(str::to_owned),
            );
            result["warnings"] = json!(warnings);
        }
        once(
            h,
            &receipt(id),
            json!({"fingerprint":plan.fingerprint,"result":result}),
        )
        .await?;
    }
    release(h, claim, revision).await?;
    Ok(Some(result))
}

async fn release(h: &dyn Hub, claim: Revision, revision: Revision) -> Result<()> {
    match h
        .doc_update(JOURNAL, json!({"current":revision}), claim)
        .await
    {
        Ok(_) | Err(HubError::Conflict { .. }) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

// Finish an answer without a rules revision. A refused edit or a clear that
// found nothing must keep its answer even after the rules change.
async fn settle(h: &dyn Hub, claim: Revision, outcome: &Value) -> Result<()> {
    let id = outcome["id"].as_str().context("missing request id")?;
    once(h, &receipt(id), outcome["receipt"].clone()).await?;
    release(h, claim, serde_json::from_value(outcome["base"].clone())?).await
}
async fn remember(
    h: &dyn Hub,
    journal: Option<&Doc>,
    base: Revision,
    id: &str,
    fingerprint: &str,
    reply: Reply,
) -> Result<Option<Reply>> {
    // f3a08bb2 settles a pending receipt verbatim and treats any matching
    // fingerprint as success, even without a result. Reserve that field for
    // results from the first durable write so old readers refuse the ID.
    let receipt = if reply.state == State::Refused {
        json!({"refusal_fingerprint":fingerprint,"refusal":reply})
    } else {
        json!({"fingerprint":fingerprint,"result":reply.value})
    };
    let outcome = json!({"base":base,"id":id,"receipt":receipt});
    let Some(claim) = cas(h, JOURNAL, json!({"outcome":outcome}), journal).await? else {
        return Ok(None);
    };
    settle(h, claim, &outcome).await?;
    Ok(Some(reply))
}

fn replay(saved: &Value, fingerprint: &str) -> Result<Reply> {
    let reply = if let Some(refusal) = saved.get("refusal") {
        // Also replay refusals stored before the fields were split.
        let key = saved
            .get("refusal_fingerprint")
            .unwrap_or(&saved["fingerprint"]);
        ensure!(key == fingerprint, "request id already used");
        let reply = serde_json::from_value::<Reply>(refusal.clone())?;
        ensure!(reply.state == State::Refused, "invalid refusal receipt");
        reply
    } else {
        ensure!(
            saved["fingerprint"] == fingerprint,
            "request id already used"
        );
        let result = saved.get("result").context("missing rules result")?;
        Reply::value(result.clone())
    };
    Ok(reply.repeated())
}

pub async fn apply(h: &dyn Hub, input: Input<'_>) -> Result<Reply> {
    apply_with_waiver_readers(h, input, waiver::READABLE_PROOFS).await
}

pub(crate) async fn apply_with_waiver_readers(
    h: &dyn Hub,
    input: Input<'_>,
    readable: &[&str],
) -> Result<Reply> {
    let mut fingerprint = String::new();
    if let Input::Request(m) = input {
        edit::authorize(m)?;
        // Preserve existing receipt fingerprints for senders using a plain seat.
        let seat = match &m.env.seat_parts {
            Some(parts) => json!(parts),
            None => json!(m.env.seat),
        };
        let identity = json!([m.env.sender, seat, m.env.role, m.body]);
        fingerprint = format!("{:x}", Sha256::digest(serde_json::to_vec(&identity)?));
    }
    // The first successful recovery is free. Helping later claimants costs an attempt.
    let mut free_recovery = true;
    'attempt: for _ in 0..operating::attempts(h).await? {
        let journal = loop {
            let journal = h.doc_get(JOURNAL).await?;
            if let Input::Request(m) = input
                && let Some(saved) = h.doc_get(&receipt(&m.env.id)).await?
            {
                return replay(&saved.value, &fingerprint);
            }
            if let Some(j) = &journal
                && j.value.get("plan").is_some()
            {
                let plan: Plan = serde_json::from_value(j.value["plan"].clone())?;
                if !plan.review_checked {
                    // A legacy plan may already have replaced RULES. Compare
                    // with its base, not today's bucket value or the claimed by.
                    ensure!(
                        plan.document.get("review").is_none()
                            && (plan.base.0 == 0
                                || at(h, plan.base.0).await?.get("review").is_none()),
                        "pending review change lacks authorization evidence"
                    );
                }
                if plan.document.get("review").is_some() {
                    validate::typed(&plan.document)?;
                }
                if finish(h, j.revision, plan, j.value["tail"].as_u64())
                    .await?
                    .is_none()
                {
                    continue 'attempt;
                }
            } else if let Some(j) = &journal
                && let Some(outcome) = j.value.get("outcome")
            {
                settle(h, j.revision, outcome).await?;
            } else {
                break journal;
            }
            if !std::mem::take(&mut free_recovery) {
                continue 'attempt;
            }
        };
        let current = h.doc_get(RULES).await?;
        let base = current.as_ref().map_or(Revision(0), |d| d.revision);
        let old = current.map_or_else(|| json!({}), |d| d.value);
        if let Some(j) = &journal
            && j.value["current"] != base.0
            && !(matches!(input, Input::Initialize) && base.0 == 0)
        {
            if h.doc_get(JOURNAL)
                .await?
                .is_some_and(|d| d.revision != j.revision)
            {
                continue;
            }
            bail!("rules changed outside the journal")
        }
        let mut legacy = false;
        if base.0 != 0 && (journal.is_some() || old.get("review").is_some()) {
            let archive = h.doc_get(&revision_key(base.0)).await?;
            legacy = journal.is_some()
                && archive
                    .as_ref()
                    .is_some_and(|a| legacy_review(base.0, &old, a));
            if !legacy {
                check_archive(base.0, &old, archive.as_ref())?;
            }
        }
        let now = h.clock().now();
        let mut stamp = utc_stamp(now);
        let planned = match input {
            Input::Initialize => {
                if base.0 != 0 {
                    return Ok(Reply::done());
                }
                // As in runbook repair, never restart the id sequence when
                // the current key is missing but its history survived.
                let latest = revisions(h).await?.last().copied();
                if let Some(j) = &journal {
                    ensure!(
                        j.value["current"].as_u64() == Some(latest.unwrap_or(0)),
                        "incomplete rules archive"
                    );
                }
                Ok(if let Some(n) = latest {
                    let restored = at(h, n).await?;
                    let keys = restored
                        .as_object()
                        .context("invalid archive")?
                        .keys()
                        .collect::<Vec<_>>();
                    let event = json!({"verb":"revert","keys":keys,"by":"rules","reason":RECOVERY_REASON,"reverted_to":n});
                    (restored, event)
                } else {
                    let initial: Value = serde_json::from_str(include_str!("defaults.json"))?;
                    (
                        initial,
                        json!({"verb":"set","keys":["fleet","stall_limits","urgent"],"by":"rules","reason":"initial v2 limits and urgent events"}),
                    )
                })
            }
            Input::Tick(time) => {
                let mut holds = edit::holds(&old)?;
                stamp = utc_stamp(time);
                let Some(ended) = holds
                    .holds
                    .iter()
                    .find(|h| h.until.as_ref().is_some_and(|s| s <= &stamp))
                else {
                    return Ok(Reply::done());
                };
                // Only an actual expiry would carry unverified review into
                // a new revision. A no-op tick must not stall later events.
                ensure!(!legacy, "hold expiry needs owner repair of legacy review");
                let id = ended.id;
                let reason = format!("until {}", ended.until.as_ref().unwrap());
                holds.remove(|h| h.id == id);
                let mut next = old.clone();
                next["dispatch_hold"] = json!(holds);
                Ok((
                    next,
                    json!({"verb":"ended","keys":[format!("dispatch_hold.{id}")],"by":"rules","reason":reason}),
                ))
            }
            Input::HeadChanged => {
                let mut next = old.clone();
                if !waiver::prune_superseded(h, &mut next).await? {
                    return Ok(Reply::done());
                }
                ensure!(
                    !legacy,
                    "waiver cleanup needs owner repair of legacy review"
                );
                Ok((
                    next,
                    json!({"verb":"ended","keys":["waivers"],"by":"rules","reason":"pull request head changed"}),
                ))
            }
            Input::Request(m) => 'edit: {
                if legacy && !(edit::owner(m) && m.body["key"] == "review") {
                    break 'edit Err(anyhow::anyhow!(
                        "owner must replace or remove unverified legacy review"
                    ));
                }
                let plan = match m.body["revert"].as_u64() {
                    Some(n) => at(h, n)
                        .await
                        .and_then(|doc| edit::plan(&old, m, Some(doc))),
                    None => edit::plan(&old, m, None),
                };
                // A failed read says nothing about the edit: record no result.
                let plan = match plan {
                    Ok((mut doc, mut event)) => {
                        if m.body["key"] == "flow" || m.body.get("revert").is_some() {
                            flow::attribute(&old, &mut doc, &event, base.0, &stamp);
                            if m.body.get("revert").is_some() && old.get("flow") == doc.get("flow")
                            {
                                event["keys"]
                                    .as_array_mut()
                                    .unwrap()
                                    .retain(|key| key != "flow");
                            }
                        }
                        let key = m.body["key"].as_str().unwrap_or_default();
                        let checked = if key.starts_with("waivers.") {
                            waiver::attribute(&old, &mut doc, &event, base.0, &stamp, now, readable)
                        } else {
                            Ok(())
                        };
                        checked.map(|()| (doc, event))
                    }
                    Err(e) if passing(&e) => return Err(e),
                    plan => plan,
                };
                // Check owner fields before recording even a stale result.
                if let Ok((next, _)) = &plan
                    && let Err(err) = edit::authorize_change(m, &old, next, now)
                {
                    break 'edit Err(err);
                }
                let plan = match plan {
                    Ok((mut doc, mut event)) if event["verb"] == "revert" => {
                        waiver::prune(&mut doc, now);
                        waiver::prune_superseded(h, &mut doc).await?;
                        let checked = waiver::attribute(
                            &old, &mut doc, &event, base.0, &stamp, now, readable,
                        );
                        let keys = event["keys"].as_array_mut().unwrap();
                        keys.retain(|key| key != "waivers");
                        if old.get("waivers") != doc.get("waivers") {
                            keys.push(json!("waivers"));
                        }
                        checked.map(|()| (doc, event))
                    }
                    plan => plan,
                };
                // v2 CapsWrite: a retry which has already converged is
                // unchanged even when the caller's snapshot is stale. A
                // revert compares after its holds are normalized.
                if let Some(expected) = m.body["if_revision"].as_u64()
                    && base.0 != expected
                    && (legacy || !plan.as_ref().is_ok_and(|(next, _)| next == &old))
                {
                    let result =
                        json!({"state":"stale","stale":{"expected":expected,"current":base}});
                    if let Some(reply) = remember(
                        h,
                        journal.as_ref(),
                        base,
                        &m.env.id,
                        &fingerprint,
                        Reply::value(result),
                    )
                    .await?
                    {
                        return Ok(reply);
                    }
                    continue 'attempt;
                }
                plan
            }
        };
        let prepared = async {
            let (mut document, mut event) = planned?;
            let expired = waiver::prune(&mut document, now);
            let superseded = if matches!(input, Input::HeadChanged)
                || matches!(input, Input::Request(_)) && event["verb"] == "revert"
            {
                false // Already normalized before authorization and comparison.
            } else {
                waiver::prune_superseded(h, &mut document).await?
            };
            if expired || superseded {
                let keys = event["keys"].as_array_mut().unwrap();
                if !keys.iter().any(|key| key == "waivers") {
                    keys.push(json!("waivers"));
                }
            }
            let mut landing_warnings = Vec::new();
            if matches!(input, Input::Initialize) && event.get("reverted_to").is_some() {
                // Restoring committed state neither enrolls accounts nor activates rules.
                validate::typed(&document)?;
            } else {
                validate::document(h, &document, &old, &event).await?;
                landing_warnings = landing_check::check(h, &document, &old).await?;
            }
            event["stamp"] = json!(stamp);
            Ok::<_, anyhow::Error>(Plan {
                base,
                document,
                event,
                fingerprint: fingerprint.clone(),
                review_checked: true,
                landing_warnings,
            })
        }
        .await;
        let mut plan = match prepared {
            Ok(plan) => plan,
            Err(err) => {
                let Input::Request(m) = input else {
                    return Err(err);
                };
                if passing(&err) {
                    return Err(err);
                }
                if let Some(reply) = remember(
                    h,
                    journal.as_ref(),
                    base,
                    &m.env.id,
                    &fingerprint,
                    crate::refusal_reply(&err),
                )
                .await?
                {
                    return Ok(reply);
                }
                continue;
            }
        };
        // Reaffirming identical legacy rows still needs a new checked revision.
        // So does recovery, even of an empty document: its current key is missing.
        if let Input::Request(m) = input
            && !legacy
            && plan.document == old
        {
            let result = answer("unchanged", base, &plan.document, &plan.event["keys"]);
            if let Some(reply) = remember(
                h,
                journal.as_ref(),
                base,
                &m.env.id,
                &fingerprint,
                Reply::value(result),
            )
            .await?
            {
                return Ok(reply);
            }
            continue;
        }
        let tail = h.events_tail().await?.seq;
        // The lander's faults take only the room that the edit leaves in the journal, and
        // the other warnings in the reply and the receipt. So they refuse no edit, and no
        // published one is left without its answer.
        let faults = std::mem::take(&mut plan.landing_warnings);
        if !faults.is_empty() {
            let used = serde_json::to_vec(&json!({"plan":plan,"tail":tail}))?.len();
            // The revision is not known yet: count its longest form.
            let told = answer(
                "changed",
                Revision(u64::MAX),
                &plan.document,
                &plan.event["keys"],
            );
            let told = serde_json::to_vec(&told)?.len() + ANSWER_SPARE;
            let room = hub::nats::MAX_MESSAGE_BYTES.saturating_sub(used.max(told));
            plan.landing_warnings = landing_check::fit(faults, room);
        }
        let entry = json!({"plan":plan,"tail":tail});
        if serde_json::to_vec(&entry)?.len() > hub::nats::MAX_MESSAGE_BYTES {
            let Input::Request(m) = input else {
                bail!("rules document too large");
            };
            if let Some(reply) = remember(
                h,
                journal.as_ref(),
                base,
                &m.env.id,
                &fingerprint,
                Reply::refused("rules document too large"),
            )
            .await?
            {
                return Ok(reply);
            }
            continue;
        }
        let Some(claim) = cas(h, JOURNAL, entry, journal.as_ref()).await? else {
            continue;
        };
        if let Some(result) = finish(h, claim, plan, Some(tail)).await? {
            return Ok(Reply::value(result));
        }
    }
    Err(Contended.into())
}

// What another attempt under the same request id can get past.
fn passing(e: &anyhow::Error) -> bool {
    matches!(
        e.downcast_ref::<HubError>(),
        Some(HubError::Unreachable { .. })
    ) || e.is::<Contended>()
}

/// Apply a request, however often the hub is away or another writer wins. The
/// kit keeps a reply for a day, so a refusal here must be final. A failed write
/// can still have landed, so the request's `until` ends no attempt either: the
/// journal and the receipt make the next one finish the same change.
pub async fn request(h: &dyn Hub, m: &Message) -> Result<Reply> {
    retry(h, Some(m)).await
}

/// Other publishers can take every reserved place in a burst. Resume the
/// journal after backoff, keeping other startup failures visible to the caller.
pub async fn initialize(h: &dyn Hub) -> Result<()> {
    retry(h, None).await.map(|_| ())
}

async fn retry(h: &dyn Hub, request: Option<&Message>) -> Result<Reply> {
    let clock = h.clock();
    let mut delay = chrono::Duration::seconds(1);
    loop {
        let input = request.map_or(Input::Initialize, Input::Request);
        match (request, apply(h, input).await) {
            (Some(m), Err(e)) if passing(&e) => {
                tracing::warn!(id = %m.env.id, %e, "rules change needs another attempt");
            }
            (None, Err(e)) if e.is::<Contended>() => {
                tracing::warn!(%e, "rules initialization needs another attempt");
            }
            (_, result) => return result,
        }
        clock.until(clock.now() + delay).await;
        delay = (delay * 2).min(chrono::Duration::minutes(1));
    }
}

pub async fn expire(h: &dyn Hub, time: Time) -> Result<()> {
    // Each removal is a revision and an event with that hold's end.
    for _ in 0..=crate::dispatch_hold::MAX_HOLDS {
        if apply(h, Input::Tick(time)).await?.value.is_none() {
            return apply(h, Input::HeadChanged).await.map(|_| ());
        }
    }
    bail!("more holds to expire")
}
