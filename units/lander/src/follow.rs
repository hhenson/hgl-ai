//! A repository that v3 follows and does not serve (hgl-ai#3111): another
//! lander moves its `main`. This one only fetches from it, and records each
//! merge that Forge tells of as `evt.lander.landed` with the mark `followed`.
use crate::{
    git::{GitWorkspace, full_head},
    journal::{GateUnit, landed_id},
    landing::{MAIN, Remotes},
    queue, required, schema,
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{Draft, EventStep, Hub, Message, Place, Time, hub};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;

const PULLS: &str = "evt.forge.pr";
const LANDED: &str = "evt.lander.landed";

/// How many recorded `main`s are kept, for merges that Forge tells of late.
const MAINS: usize = 32;

/// The answer to a land ask and to an override.
pub(crate) const REFUSED: &str = "another lander lands this repository: the landing settings say \
                                  that it is followed";

/// The owner's line in the landing settings.
pub(crate) fn is_followed(file: &Value, repo: &str) -> bool {
    file["github"]["gate"][repo]["followed"] == true
}

/// How far the merges of a repository are recorded.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Cursor {
    /// When the hub made the EVT of `through`.
    made: Time,
    through: u64,
    /// `main` after each of the last merges recorded, the newest event last.
    mains: Vec<String>,
}

fn key(repo: &str) -> Result<String> {
    Ok(format!("doc.lander.follow.{}", queue::token(repo)?))
}

fn dispatch_key(repo: &str) -> Result<String> {
    Ok(format!("doc.lander.dispatch.{}", queue::token(repo)?))
}

/// The repository is served. What is merged from now on is no other lander's,
/// also if it is followed again later.
pub(crate) async fn end(hub: &dyn Hub, repo: &str) -> Result<()> {
    let key = key(repo)?;
    if let Some(doc) = hub.doc_get(&key).await? {
        hub.doc_delete(&key, doc.revision).await?;
    }
    Ok(())
}

/// Record each merge since the last look, in the order of the events. The
/// place is saved after the event, whose id is of the merge: one that was
/// recorded before an interruption is found under it.
pub(crate) async fn look(hub: &dyn Hub, remotes: &Remotes, file: &Value, repo: &str) -> Result<()> {
    let evt = hub.stream_state("evt.>").await?;
    let key = key(repo)?;
    let (mut cursor, mut revision) = match hub.doc_get(&key).await? {
        Some(doc) => {
            let cursor =
                serde_json::from_value(doc.value).context("invalid place of the merges")?;
            (cursor, doc.revision)
        }
        None => {
            // Where this lander served the repository, the merges so far are its
            // own or the owner's.
            let served = hub.doc_get(&dispatch_key(repo)?).await?.is_some();
            let cursor = Cursor {
                made: evt.created,
                through: if served { evt.last } else { 0 },
                mains: Vec::new(),
            };
            let revision = hub.doc_create(&key, json!(cursor)).await?;
            (cursor, revision)
        }
    };
    if cursor.made != evt.created {
        (cursor.made, cursor.through) = (evt.created, 0);
    }
    let pulls = [PULLS.to_owned()];
    let tail = Place::new(hub::EVENTS, evt.last);
    let mut at = Place::new(hub::EVENTS, cursor.through);
    loop {
        let step = hub.event_next(&pulls, &at, &tail).await?;
        let Some(place) = step.place().cloned() else {
            break;
        };
        match step {
            EventStep::Event(m) if is_merge(&m, repo) => {
                let main = record(hub, remotes, file, &m, &cursor.mains).await?;
                cursor.mains.retain(|known| *known != main);
                cursor.mains.push(main);
                let old = cursor.mains.len().saturating_sub(MAINS);
                cursor.mains.drain(..old);
                cursor.through = place.seq;
                revision = hub.doc_update(&key, json!(cursor), revision).await?;
            }
            EventStep::Gap { first, last } => {
                let (first, last) = (first.seq, last.seq);
                tracing::warn!(repo, first, last, "lost events can have held a merge");
            }
            EventStep::Unread(m) => {
                tracing::warn!(
                    repo,
                    seq = m.place.seq,
                    "an unreadable event can be a merge"
                );
            }
            _ => {}
        }
        at = place;
    }
    if cursor.through < at.seq {
        cursor.through = at.seq;
        hub.doc_update(&key, json!(cursor), revision).await?;
    }
    Ok(())
}

/// Forge tells only of merges into `main` this way.
fn is_merge(m: &Message, repo: &str) -> bool {
    let of = m.env.about.as_ref().and_then(|a| a.repo.as_deref());
    if m.env.sender != "forge" || m.body["kind"] != "pull-request-merged" || of != Some(repo) {
        return false;
    }
    let about = m.env.about.as_ref();
    let whole = about
        .is_some_and(|a| a.pr.is_some_and(|pr| pr > 0) && a.head.as_deref().is_some_and(full_head))
        && schema::accepts("evt.forge.pr.v1", &m.body);
    if !whole {
        tracing::warn!(
            repo,
            seq = m.place.seq,
            "an invalid merge event is not recorded"
        );
    }
    whole
}

/// State one merge, unless it is stated. Returns the `main` that it left.
/// `mains`: `main` after each of the merges recorded before it.
async fn record(
    hub: &dyn Hub,
    remotes: &Remotes,
    file: &Value,
    m: &Message,
    mains: &[String],
) -> Result<String> {
    let about = m.env.about.as_ref().context("missing merge target")?;
    let repo = about.repo.as_deref().context("missing repository")?;
    let pr = about.pr.context("missing pull request")?;
    let head = about.head.as_deref().context("missing head")?;
    let sha = |name: &str| m.body["merge"][name].as_str().context("missing merge");
    let (merge, main) = (sha("merge_commit")?, sha("resulting_main")?);
    let id = landed_id(repo, pr, merge);
    if stated(hub, &id, merge).await? {
        return Ok(main.into());
    }
    ensure!(
        !own_push(hub, repo, merge).await?,
        "#{pr} is on main by this lander's own push, which is not settled: serve the repository \
         again until it is"
    );
    let ws = &remotes.ws;
    let now = ws.fetch_ref_history(&remotes.forge, MAIN, "refs/hgl/main");
    let now = now.await?.context("main is absent")?;
    ensure!(
        ws.is_ancestor(main, &now).await?,
        "the merge of #{pr} is not on main: {main}"
    );
    let (base, previous) = before(ws, main, head, mains).await?;
    let units = touched(ws, file, repo, &base, main).await?;
    let mut body = json!({
        "merge": {"merge_commit": merge, "resulting_main": main},
        "units": units,
        "mark": "followed"
    });
    if previous {
        body["merge"]["previous_main"] = json!(base);
    }
    ensure!(
        schema::accepts("evt.lander.landed.v1", &body),
        "invalid landed event"
    );
    let event = Draft::new(LANDED, body)
        .id(id.clone())
        .about(hgl_ai_kit::About {
            repo: Some(repo.into()),
            pr: Some(pr),
            issue: about.issue,
            head: Some(head.into()),
            ..Default::default()
        });
    if hub.publish(event).await?.duplicate {
        ensure!(stated(hub, &id, merge).await?, "lost event {id}");
    }
    Ok(main.into())
}

/// The units that differ between `base` and `main`, each with its gate's platforms.
/// No gate of this lander has judged their manifests. One that the landed event cannot
/// name does not hold up the others.
pub(crate) async fn touched(
    ws: &GitWorkspace,
    file: &Value,
    repo: &str,
    base: &str,
    main: &str,
) -> Result<Vec<GateUnit>> {
    let paths = paths(ws, base, main).await?;
    let mut units = required::touched(ws, file, repo, main, &paths).await?;
    units.retain(|unit| {
        let body = json!({
            "merge": {"merge_commit": main, "resulting_main": main},
            "units": [unit],
            "mark": "followed"
        });
        let named = schema::accepts("evt.lander.landed.v1", &body);
        if !named {
            tracing::warn!(repo, main, unit = %unit.unit, "a unit of a merge cannot be named");
        }
        named
    });
    Ok(units)
}

/// Whether the merge is recorded, with whatever mark: a landing of this lander
/// keeps its own. The settings can have changed since, so the units are not
/// compared.
async fn stated(hub: &dyn Hub, id: &str, merge: &str) -> Result<bool> {
    let Some(m) = hub.fetch(id).await? else {
        return Ok(false);
    };
    ensure!(
        m.env.sender == "lander"
            && m.env.kind == LANDED
            && m.body["merge"]["merge_commit"] == merge,
        "conflicting event {id}"
    );
    Ok(true)
}

/// Whether this lander pushed the merge while it served the repository, and
/// has not stated it. The landing is stated from the saved attempt then.
async fn own_push(hub: &dyn Hub, repo: &str, merge: &str) -> Result<bool> {
    let doc = hub.doc_get(&dispatch_key(repo)?).await?;
    Ok(doc.is_some_and(|doc| {
        let attempt = &doc.value["attempt"];
        attempt["staged"]["merge"] == merge
            && (attempt["state"] == "Dispatched" || attempt["state"] == "Landed")
    }))
}

/// The commit that the merge is compared with, and whether it is known to be
/// `main` before it: Forge does not say. A merge commit of the head shows it.
/// Of a squash, a rebase or a fast-forward it is not known. Then it is the
/// newest recorded `main` below the merge, so what is named covers all since,
/// also where Forge told of a later merge first. Without one there is only the
/// first parent, which can name too few units: that is logged.
async fn before(
    ws: &GitWorkspace,
    main: &str,
    head: &str,
    mains: &[String],
) -> Result<(String, bool)> {
    let parents = ws.parents_of(main).await?;
    let first = parents.first().context("the merge has no parent")?;
    if parents[1..].iter().any(|p| p == head) {
        return Ok((first.clone(), true));
    }
    for known in mains.iter().rev().filter(|known| *known != main) {
        if ws.is_ancestor(known, main).await? {
            return Ok((known.clone(), false));
        }
    }
    tracing::warn!(
        main,
        "no recorded main is below this merge: only its last commit is read for its units"
    );
    Ok((first.clone(), false))
}

/// The paths that differ, a rename by both names. Another lander let them in, so
/// one that is not UTF-8 is read as far as it can be: its unit still shows.
async fn paths(ws: &GitWorkspace, base: &str, main: &str) -> Result<BTreeSet<String>> {
    let args = [
        "diff",
        "-z",
        "--name-only",
        "--no-renames",
        "--ignore-submodules=none",
        "--no-ext-diff",
        base,
        main,
        "--",
    ];
    let out = ws.run_raw(&args, None, None).await?;
    ensure!(out.status.success(), "git diff failed");
    let list = String::from_utf8_lossy(&out.stdout);
    Ok(list.split_terminator('\0').map(String::from).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_line_of_the_repository_itself_makes_it_followed() {
        let example = include_str!(
            "../../../contracts/lander/file.lander.landing.v1.examples/ok/followed-beside-served.json"
        );
        let mut file: Value = serde_json::from_str(example).unwrap();
        assert!(is_followed(&file, "hgl-ai"));
        assert!(!is_followed(&file, "hgl_std"));
        assert!(!is_followed(&file, "unknown"));
        file["github"]["gate"]["hgl-ai"]["followed"] = json!(false);
        assert!(!is_followed(&file, "hgl-ai"));
    }
}
