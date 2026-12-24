//! Merges that this lander did not make. It only fetches, and records each one
//! that Forge tells of as `evt.lander.landed`. On a repository that v3 follows
//! and does not serve (hgl-ai#3111) another lander moves `main`: the mark is
//! `followed`. On a served one a person merged by hand (hgl-ai#4328): `owner`.
use crate::{
    git::{GitWorkspace, full_head},
    journal::{GateUnit, landed_id},
    landing::{MAIN, Remotes},
    plan, queue, required, schema,
    standing::way_past,
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{Draft, EventStep, Hub, HubError, Message, Place, Time, hub};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;

const PULLS: &str = "evt.forge.pr";
const LANDED: &str = "evt.lander.landed";

/// How many recorded `main`s are kept, for merges that Forge tells of late.
const MAINS: usize = 32;

/// How many events one look at a served repository reads, so that the first one,
/// from the start of EVT, holds up no landing.
const STEPS: usize = 1000;

/// Whose merges are recorded.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum By {
    /// Another lander's, on a followed repository.
    Followed,
    /// A person's, on a served one.
    Owner,
}

impl By {
    fn mark(self) -> &'static str {
        match self {
            Self::Followed => "followed",
            Self::Owner => "owner",
        }
    }

    fn key(self, repo: &str) -> Result<String> {
        let name = match self {
            Self::Followed => "follow",
            Self::Owner => "byhand",
        };
        Ok(format!("doc.lander.{name}.{}", queue::token(repo)?))
    }
}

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
    /// The last merge that an operator set aside.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    aside: Option<Passed>,
}

/// A merge that is not recorded, by an operator's `drop --merge` (hgl-ai#4366).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Passed {
    /// The override's request. The kit can ask again before it has recorded the answer.
    by: String,
    event: String,
    at: u64,
    merge: String,
}

fn dispatch_key(repo: &str) -> Result<String> {
    Ok(format!("doc.lander.dispatch.{}", queue::token(repo)?))
}

/// The repository is served. What is merged from now on is no other lander's,
/// also if it is followed again later.
pub(crate) async fn end(hub: &dyn Hub, repo: &str) -> Result<()> {
    let key = By::Followed.key(repo)?;
    if let Some(doc) = hub.doc_get(&key).await? {
        hub.doc_delete(&key, doc.revision).await?;
    }
    Ok(())
}

/// Record each merge since the last look, in the order of the events. The
/// place is saved after the event, whose id is of the merge: one that was
/// recorded before an interruption is found under it. A look at a served
/// repository ends after one new merge or [STEPS] events. `true`: there is more.
pub(crate) async fn look(
    hub: &dyn Hub,
    remotes: &Remotes,
    file: &Value,
    repo: &str,
    by: By,
) -> Result<bool> {
    let evt = hub.stream_state("evt.>").await?;
    let key = by.key(repo)?;
    let (mut cursor, mut revision) = match hub.doc_get(&key).await? {
        Some(doc) => {
            let cursor =
                serde_json::from_value(doc.value).context("invalid place of the merges")?;
            (cursor, doc.revision)
        }
        None => {
            // Where this lander served the repository, the merges so far are its
            // own or the owner's. Those are read from the start of EVT.
            let served = by == By::Followed && hub.doc_get(&dispatch_key(repo)?).await?.is_some();
            let cursor = Cursor {
                made: evt.created,
                through: if served { evt.last } else { 0 },
                mains: Vec::new(),
                aside: None,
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
    let mut more = false;
    let mut steps = 0;
    loop {
        if by == By::Owner && steps == STEPS {
            more = true;
            break;
        }
        steps += 1;
        let step = hub.event_next(&pulls, &at, &tail).await?;
        let Some(place) = step.place().cloned() else {
            break;
        };
        match step {
            EventStep::Event(m) if is_merge(&m, repo) => {
                let recorded = record(hub, remotes, file, &m, &cursor.mains, by).await;
                let (main, new) = recorded.map_err(|e| match by {
                    By::Owner if !e.is::<HubError>() => waits(&m, repo, &e),
                    _ => e,
                })?;
                cursor.mains.retain(|known| *known != main);
                cursor.mains.push(main);
                let old = cursor.mains.len().saturating_sub(MAINS);
                cursor.mains.drain(..old);
                cursor.through = place.seq;
                revision = hub.doc_update(&key, json!(cursor), revision).await?;
                if by == By::Owner && new {
                    return Ok(place.seq < tail.seq);
                }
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
    Ok(more)
}

/// Why this merge is not recorded, with the operator's way past it.
fn waits(m: &Message, repo: &str, why: &anyhow::Error) -> anyhow::Error {
    let about = m.env.about.as_ref();
    let pr = about.and_then(|a| a.pr).unwrap_or_default();
    let head = about.and_then(|a| a.head.as_deref()).unwrap_or_default();
    let merge = m.body["merge"]["merge_commit"].as_str();
    let command = format!(
        "hgl-ai land override drop {repo}#{pr} {head} --at {} --event-id {} --merge {} \
         --reason TEXT",
        m.place.seq,
        m.env.id,
        merge.unwrap_or_default()
    );
    let then = ". If it stays, set this merge aside: ";
    anyhow::Error::msg(way_past(&format!("{why:#}"), then, &command))
}

/// Pass the merge event that holds up those after it, without a record. `item` names
/// it whole, and it has to be the next one: no other merge is passed with it. The
/// caller keeps [look] away from the repository meanwhile.
pub(crate) async fn set_aside(hub: &dyn Hub, repo: &str, by: &str, item: &Value) -> Result<Passed> {
    let key = By::Owner.key(repo)?;
    let doc = hub.doc_get(&key).await?;
    let doc = doc.context("no merge of this repository was looked at yet")?;
    let mut cursor: Cursor =
        serde_json::from_value(doc.value).context("invalid place of the merges")?;
    if let Some(done) = cursor.aside.as_ref().filter(|done| done.by == by) {
        return Ok(done.clone());
    }
    let evt = hub.stream_state("evt.>").await?;
    ensure!(
        cursor.made == evt.created,
        "EVT was made again, so the merges are looked at anew"
    );
    let pulls = [PULLS.to_owned()];
    let tail = Place::new(hub::EVENTS, evt.last);
    let mut at = Place::new(hub::EVENTS, cursor.through);
    let mut next = None;
    // [look] saves its place at least this often, so one that waits is within it.
    for _ in 0..STEPS {
        let step = hub.event_next(&pulls, &at, &tail).await?;
        let Some(place) = step.place().cloned() else {
            break;
        };
        if let EventStep::Event(m) = step
            && is_merge(&m, repo)
        {
            next = Some(m);
            break;
        }
        at = place;
    }
    let m = next.context("no merge waits to be recorded")?;
    let about = m.env.about.as_ref().context("missing merge target")?;
    ensure!(
        item["pr"] == json!(about.pr)
            && item["head"] == json!(about.head)
            && item["id"] == m.env.id
            && item["at"] == m.place.seq
            && item["merge"] == m.body["merge"]["merge_commit"],
        "the merge that was named is not the next one to be recorded"
    );
    let passed = Passed {
        by: by.into(),
        event: m.env.id.clone(),
        at: m.place.seq,
        merge: item["merge"].as_str().context("missing merge")?.into(),
    };
    cursor.through = passed.at;
    cursor.aside = Some(passed.clone());
    hub.doc_update(&key, json!(cursor), doc.revision).await?;
    Ok(passed)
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

/// State one merge, unless it is stated or, on a served repository, this lander's.
/// Returns the `main` that it left, and whether it was not stated before.
/// `mains`: `main` after each of the merges recorded before it.
async fn record(
    hub: &dyn Hub,
    remotes: &Remotes,
    file: &Value,
    m: &Message,
    mains: &[String],
    by: By,
) -> Result<(String, bool)> {
    let about = m.env.about.as_ref().context("missing merge target")?;
    let repo = about.repo.as_deref().context("missing repository")?;
    let pr = about.pr.context("missing pull request")?;
    let head = about.head.as_deref().context("missing head")?;
    let sha = |name: &str| m.body["merge"][name].as_str().context("missing merge");
    let (merge, main) = (sha("merge_commit")?, sha("resulting_main")?);
    let id = landed_id(repo, pr, merge);
    if stated(hub, &id, merge).await? {
        return Ok((main.into(), false));
    }
    let way = match by {
        By::Followed => ": serve the repository again until it is",
        By::Owner => "",
    };
    ensure!(
        !own_push(hub, repo, merge).await?,
        "#{pr} is on main by this lander's own push, which is not settled{way}"
    );
    let ws = &remotes.ws;
    let now = ws.fetch_ref_history(&remotes.forge, MAIN, "refs/hgl/main");
    let now = now.await?.context("main is absent")?;
    ensure!(
        ws.is_ancestor(main, &now).await?,
        "the merge of #{pr} is not on main: {main}"
    );
    // Its event is gone from EVT, an operator set the attempt aside as missed, or it
    // landed another pull request, whose commits hold this one's head (hgl-ai#4366).
    if by == By::Owner && remotes.made(merge).await? {
        tracing::warn!(
            repo,
            pr,
            merge,
            "this lander's merge has no landed event for this pull request"
        );
        return Ok((main.into(), true));
    }
    // A reader takes the last landing stated for the present `main`. This one can
    // be stated after others that came later, so it names `main` as it is now.
    let shown: &str = match by {
        By::Followed => main,
        By::Owner => &now,
    };
    let (base, previous) = before(ws, main, head, mains).await?;
    let mut units = touched(ws, file, repo, (base.as_str(), main), shown).await?;
    let mut later = BTreeSet::new();
    for GateUnit { unit, .. } in &units {
        if named_since(ws, unit, main, shown).await? {
            later.insert(unit.clone());
        }
    }
    units.retain(|unit| !later.contains(&unit.unit));
    let mut body = json!({
        "merge": {"merge_commit": merge, "resulting_main": shown},
        "units": units,
        "mark": by.mark()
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
    Ok((main.into(), true))
}

/// Whether a later step of `main` names the unit in its own landing. Two landings
/// of one version of a unit are more than deploy can tell apart. Each step is
/// read by itself: a refresh of the kit names no unit, whatever came after it.
async fn named_since(ws: &GitWorkspace, unit: &str, main: &str, now: &str) -> Result<bool> {
    let (range, dir) = (format!("{main}..{now}"), format!("units/{unit}/"));
    let args = ["rev-list", "--first-parent", &range, "--", &dir];
    let steps = ws.run_checked(&args, None, None).await?;
    for step in steps.lines() {
        let parents = ws.parents_of(step).await?;
        let Some(first) = parents.first() else {
            continue;
        };
        if plan::units(&paths(ws, first, step).await?).contains(unit) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The units that differ between `base` and `main`, each with its gate's platforms as
/// the tree of `shown` has them: `main`, or a later one.
/// No gate of this lander has judged their manifests. One that the landed event cannot
/// name does not hold up the others.
pub(crate) async fn touched(
    ws: &GitWorkspace,
    file: &Value,
    repo: &str,
    (base, main): (&str, &str),
    shown: &str,
) -> Result<Vec<GateUnit>> {
    let paths = paths(ws, base, main).await?;
    let mut units = required::touched(ws, file, repo, shown, &paths).await?;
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

/// The paths that differ, a rename by both names. No gate of ours let them in, so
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
