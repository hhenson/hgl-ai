//! One round of the interim build-watch timer. Only a clean failure on main or
//! a standing Ready head warrants a triage turn; a request naming a step the recipe
//! does not define is the requester's error, not the builder's.

use std::collections::BTreeSet;
use std::time::Duration;

use chrono::Utc;
use hgl_ai_bus::{Bus, BusError};
use hgl_ai_proto::build::{BuildStatus, NotRunCause, Summary, check_build_id, check_repo};
use hgl_ai_proto::{Kind, Note, Seat, check_head};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::bot::{Comment, is_note_author, ready_mark};
use crate::exec::{self, Gh};
use crate::lock::{self, LandLock};
use crate::table::{hold_active, parse_time};
use crate::{Error, Result, Settings, invalid, state};

const KEY: &str = "buildwatch";
const API_BYTES: usize = 8 << 20;

#[derive(Default, Deserialize, Serialize)]
struct Cursor {
    // Only terminal builds, pruned with HGL_BUILD retention.
    seen: BTreeSet<String>,
    // One stable batch across retries, including a crash after publishing.
    pending: Vec<String>,
}

async fn list(gh: &impl Gh, path: &str) -> Result<Vec<Value>> {
    let text = gh.read_bounded(path, true, API_BYTES).await?;
    let pages = exec::parse_stream("build watch", &text)?;
    if pages.is_empty() || pages.iter().any(|p| !p.is_array()) {
        return Err(invalid("expected a GitHub list for build watch"));
    }
    Ok(exec::flatten(pages))
}

async fn object(gh: &impl Gh, path: &str) -> Result<Value> {
    let text = gh.read_bounded(path, false, API_BYTES).await?;
    serde_json::from_str(&text).map_err(|_| invalid("invalid GitHub object for build watch"))
}

fn candidate(s: &Settings, id: &str, b: &Summary) -> bool {
    // A step the requester named but the recipe does not define is their error, not a
    // builder fault. A valid step blocked by a missing need stays a `NotRun` candidate.
    matches!(b.status, BuildStatus::Fail | BuildStatus::NotRun)
        && b.not_run_cause != Some(NotRunCause::InvalidRequest)
        && !b.dirty
        && b.id == id
        && check_repo(&b.repo).is_ok()
        && s.repos.contains(&b.repo)
}

async fn on_watched_head(
    gh: &impl Gh,
    settings: &Settings,
    build: &Summary,
    head: &str,
) -> Result<bool> {
    let repo = format!("repos/{}", settings.full(&build.repo));
    let main = object(gh, &format!("{repo}/git/ref/heads/main")).await?;
    let main = main
        .pointer("/object/sha")
        .and_then(Value::as_str)
        .filter(|h| check_head(h).is_ok())
        .ok_or_else(|| invalid("missing main SHA for build watch"))?;
    if build.base.is_some() && build.base_sha.as_deref().or(build.base.as_deref()) != Some(main) {
        return Ok(false);
    }
    if head == main {
        return Ok(true);
    }
    let Some(start) = parse_time(&build.started_at) else {
        return Ok(false);
    };
    for pr in list(gh, &format!("{repo}/pulls?state=open&per_page=100")).await? {
        if pr["draft"].as_bool() != Some(false)
            || pr.pointer("/head/sha").and_then(Value::as_str) != Some(head)
        {
            continue;
        }
        let number = pr["number"]
            .as_u64()
            .ok_or_else(|| invalid("missing pull request number"))?;
        let comments = list(gh, &format!("{repo}/issues/{number}/comments?per_page=100")).await?;
        let allowed: Vec<_> = comments
            .iter()
            .map(Comment::from_rest)
            .filter(|c| is_note_author(&c.author, &settings.note_authors))
            .collect();
        let ready = ready_mark(&allowed, head);
        let Some(at) = ready.at.as_deref().and_then(parse_time) else {
            continue;
        };
        let Some(sha) = ready.declared else { continue };
        if at > start {
            continue;
        }
        // Resolve a protocol-allowed abbreviation to the full build commit.
        if !sha.eq_ignore_ascii_case(head) {
            let commit = object(gh, &format!("{repo}/commits/{sha}")).await?;
            if commit["sha"].as_str() != Some(head) {
                continue;
            }
        }
        // A push or close while reading the Ready comments voids this match.
        let current = object(gh, &format!("{repo}/pulls/{number}")).await?;
        if current["state"] == "open"
            && current["draft"].as_bool() == Some(false)
            && current.pointer("/head/sha").and_then(Value::as_str) == Some(head)
        {
            if build.base.is_some() {
                let current_main = object(gh, &format!("{repo}/git/ref/heads/main")).await?;
                if current_main.pointer("/object/sha").and_then(Value::as_str) != Some(main) {
                    return Ok(false);
                }
            }
            return Ok(true);
        }
    }
    Ok(false)
}

async fn summary(bus: &Bus, id: &str) -> Result<Option<Summary>> {
    hgl_ai_build_client::store::run_get(bus, id)
        .await
        .map_err(|e| match e {
            hgl_ai_build_client::store::StoreError::Bus(e @ BusError::Unreachable { .. }) => {
                e.into()
            }
            _ => invalid("could not read build summary"),
        })
}

async fn save(bus: &Bus, cursor: &Cursor, revision: u64) -> Result<Option<u64>> {
    let text = serde_json::to_string(cursor).expect("build watch cursor encodes");
    match bus.state_update(KEY, &text, revision).await {
        Ok(next) => Ok(Some(next)),
        Err(BusError::Conflict { .. }) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

async fn report_line(gh: &impl Gh, s: &Settings, id: &str, b: &Summary) -> Result<Option<String>> {
    let Some(head) = b.head.as_deref().filter(|h| check_head(h).is_ok()) else {
        return Ok(None);
    };
    if candidate(s, id, b) && on_watched_head(gh, s, b, head).await? {
        Ok(Some(format!(
            "{id} {} {head} {} {}\n",
            b.repo,
            b.platform,
            b.status.as_str()
        )))
    } else {
        Ok(None)
    }
}

async fn deliver(
    bus: &Bus,
    s: &Settings,
    cursor: &mut Cursor,
    revision: u64,
    lines: &str,
) -> Result<()> {
    let note = Note::new(
        s.controller.clone(),
        Seat::new("triage")?,
        Kind::Note,
        format!(
            "[controller-timer] Build watch: inspect these failures with `hgl-ai build status ID`. File or link code, environment and recipe defects and send done.\n{lines}"
        ),
    );
    bus.send_with_id(&note, &format!("buildwatch/{revision}"))
        .await?;
    cursor.pending.clear();
    save(bus, cursor, revision).await?;
    Ok(())
}

pub async fn run(gh: &impl Gh, s: &Settings, bus: &Bus, after: Option<&str>) -> Result<()> {
    // Recovery can restage a subset of a batch under a new revision. Serialize
    // that decision with the original publisher until its acknowledgement.
    let lock = match LandLock::acquire_named(
        bus,
        "lock.buildwatch",
        &lock::holder(s, KEY),
        Duration::ZERO,
    )
    .await
    {
        Ok(lock) => lock,
        Err(Error::Locked(_)) => return Ok(()),
        Err(e) => return Err(e),
    };
    let result = scan(gh, s, bus, after, &lock).await;
    lock.release().await;
    result
}

async fn scan(
    gh: &impl Gh,
    s: &Settings,
    bus: &Bus,
    after: Option<&str>,
    lock: &LandLock,
) -> Result<()> {
    let (mut cursor, revision) = match bus.state_get(KEY).await? {
        Some(e) => (
            serde_json::from_str::<Cursor>(&e.value)
                .map_err(|_| invalid("invalid build watch cursor"))?,
            e.revision,
        ),
        None => (Cursor::default(), 0),
    };
    let hold = bus
        .state_get(state::KEY_HOLD)
        .await?
        .is_some_and(|e| hold_active(&e.value, Utc::now()));
    let recovering = !cursor.pending.is_empty();
    if recovering {
        // A crash after the publish must not send again, even outside the
        // duplicate window. Before the publish, recheck the current heads.
        let sent = bus
            .retained_note(
                Some(&Seat::new("triage")?),
                1,
                &format!("buildwatch/{revision}"),
            )
            .await?;
        if sent.is_none() {
            // Rescan unsent IDs with new arrivals. Per-build read failures stay
            // unseen, so the next tick can retry them after the healthy batch.
            for id in &cursor.pending {
                cursor.seen.remove(id);
            }
        }
        cursor.pending.clear();
    }

    let keys = bus.build_keys("run.").await?;
    let retained: BTreeSet<_> = keys
        .iter()
        .filter_map(|k| k.strip_prefix("run."))
        .filter(|id| check_build_id(id).is_ok())
        .collect();
    let before = cursor.seen.clone();
    cursor.seen.retain(|id| retained.contains(id.as_str()));
    let mut lines = String::new();
    let mut failure = None;
    for id in retained {
        if cursor.seen.contains(id) {
            continue;
        }
        let b = match summary(bus, id).await {
            Ok(Some(b)) if b.status.is_final() => b,
            Ok(_) => continue,
            Err(e @ Error::Bus(_)) => return Err(e),
            Err(e) => {
                failure = Some(e);
                continue;
            }
        };
        if (revision != 0 || after.is_some_and(|last| id > last)) && candidate(s, id, &b) {
            if hold {
                continue;
            }
            match report_line(gh, s, id, &b).await {
                Ok(Some(line)) => {
                    lines.push_str(&line);
                    cursor.pending.push(id.to_owned());
                }
                Ok(None) => (),
                // Leave this build for another tick and deliver independent failures.
                Err(e) => {
                    failure = Some(e);
                    continue;
                }
            }
        }
        cursor.seen.insert(id.to_owned());
    }
    if (recovering || revision == 0 || before != cursor.seen)
        && let Some(next) = save(bus, &cursor, revision).await?
        && !cursor.pending.is_empty()
    {
        lock.confirm("publishing build watch").await?;
        deliver(bus, s, &mut cursor, next, &lines).await?;
    }
    failure.map_or(Ok(()), Err)
}
