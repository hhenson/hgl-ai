use std::collections::{BTreeMap, BTreeSet};

use crate::fact::exact_commit;
use axum::http::StatusCode;
use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::super::{ForgejoForge, MAX_JSON};
use super::normalize::id;

mod creation;
pub(super) use creation::{activity_position, local_head, opening_head, reopen_boundary};

const BAD: StatusCode = StatusCode::BAD_REQUEST;
const UPSTREAM: StatusCode = StatusCode::BAD_GATEWAY;
/// The activity feed was read to its end, or back to the start of the task, and
/// has no push of the branch. Forgejo
/// leaves out those of an account whose activity the reader may not see, with no
/// error (#3657). They can also just be late.
pub(super) const NO_PUSH: StatusCode = StatusCode::FAILED_DEPENDENCY;

/// The activity feed has no push of the branch to `missing`, though the pushes
/// on both sides of it are there (#4545).
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Hole {
    /// The head that the last push before it left.
    pub before: String,
    pub missing: String,
    /// The head that the next push made from `missing`.
    pub after: String,
}

/// Why the current push has no proved position.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Unplaced {
    Status(StatusCode),
    Hole(Hole),
    /// Both histories were read, and they do not show how the branch came to its head.
    Unproved,
}

impl From<StatusCode> for Unplaced {
    fn from(status: StatusCode) -> Self {
        Self::Status(status)
    }
}

/// Where nobody reads the hole, it is history that proves nothing.
impl From<Unplaced> for StatusCode {
    fn from(why: Unplaced) -> Self {
        match why {
            Unplaced::Status(status) => status,
            Unplaced::Hole(_) | Unplaced::Unproved => UPSTREAM,
        }
    }
}

#[derive(Deserialize)]
struct Push {
    is_force_push: bool,
    commit_ids: Vec<String>,
}

async fn timeline(repo: &ForgejoForge, api: &str, pr: u64) -> Result<Value, StatusCode> {
    timeline_seen(repo, api, pr, &mut BTreeSet::new()).await
}

// `seen` gets each id that an answer had, also where the read fails.
async fn timeline_seen(
    repo: &ForgejoForge,
    api: &str,
    pr: u64,
    seen: &mut BTreeSet<u64>,
) -> Result<Value, StatusCode> {
    let issue = format!("{api}/issues/{pr}");
    let rows = repo.timeline_seen(&issue, seen).await;
    let rows = rows.and_then(|rows| rows.ok_or_else(|| crate::not_found(crate::TIMELINE)));
    rows.map(Value::Array).map_err(super::read::provider_error)
}

/// The last push of these records and the head that it names, if it names one.
/// None: there is no such record.
pub(super) fn latest_push(rows: &Value) -> Result<Option<(u64, Option<String>)>, StatusCode> {
    let mut latest = None;
    for row in rows.as_array().ok_or(UPSTREAM)? {
        if row["type"] != "pull_push" {
            continue;
        }
        let id = id(&row["id"]).map_err(|_| UPSTREAM)?;
        let body = row["body"].as_str().ok_or(UPSTREAM)?;
        let push: Push = serde_json::from_str(body).map_err(|_| UPSTREAM)?;
        if latest.as_ref().is_none_or(|(last, _)| id > *last) {
            latest = Some((id, push.commit_ids.last().cloned()));
        }
    }
    Ok(latest)
}

/// A branch tip can move after closure and several status changes can
/// share a second. The latest status row identifies the current closure.
pub(super) async fn close_id(
    repo: &ForgejoForge,
    pr: u64,
    pull: &Value,
) -> Result<u64, StatusCode> {
    let api = repo.repo_api(&repo.repo).map_err(|_| UPSTREAM)?;
    let rows = timeline(repo, &api, pr).await?;
    let closed = date(&pull["closed_at"]).ok_or(UPSTREAM)?;
    let mut latest = None;
    let mut ids = BTreeSet::new();
    let mut same_second_reopen = false;
    for row in rows.as_array().ok_or(UPSTREAM)? {
        if !matches!(
            row["type"].as_str(),
            Some("close" | "reopen" | "merge_pull")
        ) {
            continue;
        }
        let row_id = id(&row["id"]).map_err(|_| UPSTREAM)?;
        if !ids.insert(row_id) {
            return Err(UPSTREAM);
        }
        if row["type"] == "reopen" && date(&row["created_at"]).ok_or(UPSTREAM)? >= closed {
            same_second_reopen = true;
        }
        if latest.is_none_or(|(last, _)| row_id > last) {
            latest = Some((row_id, row));
        }
    }
    let (id, row) = latest.ok_or(UPSTREAM)?;
    // Forgejo sets closed_at before inserting the timeline row. The
    // insert can cross a second boundary, but an older row cannot prove it.
    let created = date(&row["created_at"]).ok_or(UPSTREAM)?;
    if row["type"] != "close" || created < closed {
        // The PR and timeline reads disagree. Never guess an identity.
        return Err(UPSTREAM);
    }
    // A reclose may have occurred *between* reading the PR and reading
    // the timeline. Check the lifecycle only. The REST branch tip can
    // advance even while the pull ref and closure are unchanged.
    if same_second_reopen || created > closed {
        let current = repo
            .pr_value(&repo.repo, pr, MAX_JSON)
            .await
            .map_err(super::read::provider_error)?;
        if current["number"] != pr
            || current["state"] != "closed"
            || current["merged"] == true
            || date(&current["closed_at"]) != Some(closed)
        {
            return Err(UPSTREAM);
        }
    }
    Ok(id)
}

pub(super) async fn observe(
    repo: &ForgejoForge,
    pr: u64,
    payload: &Value,
    origin: &Origin,
) -> Result<Vec<(u64, String)>, StatusCode> {
    let sender = actor(&payload["sender"]).ok_or(BAD)?;
    pushes(
        repo,
        pr,
        &payload["pull_request"],
        Source::Hook(sender),
        // Hook lookup finds the signed row first. Stage publication
        // separately against the full cursor, including any gap.
        &Progress {
            empty_opening: origin.empty.clone(),
            opening: origin.opening.clone(),
            anchor: origin.anchor.clone(),
            ..Progress::default()
        },
        &mut BTreeSet::new(),
    )
    .await
    .map(|rows| rows.exact)
    .map_err(StatusCode::from)
}

/// Forgejo orders activities by whole creation second, then by ID.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
pub(super) struct Activity {
    created: Option<i64>,
    activity: u64,
}

/// A verified place in the repository's activity feed. A later read stops
/// here, so its cost depends on what has happened since and not on the age
/// of the PR.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct Anchor {
    #[serde(flatten)]
    place: Activity,
    /// The branch tip, the number of its updates since the opening and the
    /// last timeline push that they explain, all at that place.
    head: String,
    updates: u64,
    push: u64,
    /// Close and reopen comment IDs with their reopen activity. The feed
    /// can pass a reopen before the timeline prefix includes its next push.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    reopens: Vec<((u64, u64), Activity)>,
}

/// What is known of the opening apart from the feed, and where to stop.
#[derive(Clone, Default)]
pub(super) struct Origin {
    /// Head equal to base in the 201.
    pub empty: Option<String>,
    pub opening: Option<String>,
    pub anchor: Option<Anchor>,
}

/// The current push, if any, and the branch updates at the live head.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Position {
    pub push: Option<u64>,
    pub updates: u64,
    pub anchor: Option<Anchor>,
}

// A snapshot can expose a head before the push webhook or even its
// timeline row. Require each such move in order before accepting the
// next Ready transition. The initial opening does not require a row.
#[derive(Default, Deserialize, Serialize)]
pub(super) struct Progress {
    pub through: u64,
    /// Head equal to base in the 201, even after later base movement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub empty_opening: Option<String>,
    /// The opening head that the create claim established. It is needed
    /// only where the feed has no row before the PR to show it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opening: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<Anchor>,
    pub moves: Vec<String>,
    /// A disagreeing PR index can lag or lead a ref read. Require
    /// evidence of these heads without guessing their order.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub indexed: BTreeSet<String>,
    /// A newer revision of the published head may be a metadata edit
    /// before the next push. Keep its time to check against that push.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub revisions: BTreeMap<String, DateTime<FixedOffset>>,
    /// Number of pre-discovery branch observations already applied.
    #[serde(default)]
    pub claimed: usize,
    /// Lower bound on post-opening ref updates at the published head.
    #[serde(default)]
    pub updates: u64,
    /// Last push ID and exact activity count proved together. Later
    /// reads can raise the lower bound without moving this pair.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_position: Option<(u64, u64)>,
    /// Timeline comment and matching reopen action in the activity feed.
    /// Legacy reopen_boundary stored an unproved tip and is ignored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reopen_action: Option<(u64, Activity)>,
    /// Feed length at the last live read, possibly ahead of that head.
    #[serde(default)]
    pub activity_length: u64,
    /// First target counted by the feed that raised the update minimum.
    /// Live moves alone do not count a delayed opening action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updates_first: Option<String>,
    /// The latest feed can be shorter than the one that set the minimum.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub length_first: Option<String>,
    /// A live read has no signed push identity. If another observed move
    /// overtakes it before either history advances, their eventual common
    /// prefix cannot identify the visit. Wait for a signed synchronization.
    #[serde(default)]
    pub live: bool,
    #[serde(default)]
    pub needs_sync: bool,
    /// Head immediately before the first pending move, including an
    /// opening with no pull_push. It is not itself a missing move.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap_start: Option<String>,
}

impl Progress {
    pub fn origin(&self) -> Origin {
        Origin {
            empty: self.empty_opening.clone(),
            opening: self.opening.clone(),
            anchor: self.anchor.clone(),
        }
    }

    pub fn has_gap(&self) -> bool {
        !self.moves.is_empty() || !self.indexed.is_empty()
    }

    // Forgejo exposes a live SHA but no ref generation. If that SHA
    // already occurs in the unresolved moves, a hook and both histories
    // can agree on the wrong visit, however many times we read them.
    // The last entry is the current observation, including when a
    // Ready or hook has observed it ahead of snapshot publication.
    fn identifies_visit(&self, head: &str, visits: usize) -> bool {
        let Some((last, earlier)) = self.moves.split_last() else {
            return self.indexed.is_empty() || visits == 1;
        };
        visits == 1
            && last == head
            && self.gap_start.as_deref() != Some(head)
            && !earlier.iter().any(|h| h == head)
    }
}

struct Target {
    id: u64,
    before: Option<String>,
    head: Option<String>,
    created: DateTime<FixedOffset>,
    /// Timeline close and reopen comments preceding the first push.
    reopen: Option<(u64, u64)>,
}

enum Source {
    Hook(i64),
    Snapshot,
    Current {
        moved: bool,
        signed: Option<u64>,
        preserve_visits: bool,
    },
}

#[derive(Default)]
struct PushRows {
    exact: Vec<(u64, String)>,
    updates: u64,
    anchor: Option<Anchor>,
}

// An ordinary scan may retire earlier deliveries only before a gap.
// After a missing move, leave the full sequence for current_position.
pub(super) async fn visible_push(
    repo: &ForgejoForge,
    pr: u64,
    pull: &Value,
    progress: &Progress,
) -> Option<u64> {
    pushes(
        repo,
        pr,
        pull,
        Source::Snapshot,
        progress,
        &mut BTreeSet::new(),
    )
    .await
    .ok()?
    .exact
    .pop()
    .map(|(id, _)| id)
}

// Ready and the hook resolving a gap need the same ordering evidence.
// A move requires an unused push and a strictly newer branch position.
pub(super) async fn current_position(
    repo: &ForgejoForge,
    pr: u64,
    pull: &Value,
    progress: &Progress,
    moved: bool,
    signed: Option<u64>,
) -> Result<Position, Unplaced> {
    let seen = &mut BTreeSet::new();
    current_position_seen(repo, pr, pull, progress, moved, signed, seen).await
}

/// As [`current_position`]. `seen` gets each id that the timeline showed.
pub(super) async fn current_position_seen(
    repo: &ForgejoForge,
    pr: u64,
    pull: &Value,
    progress: &Progress,
    moved: bool,
    signed: Option<u64>,
    seen: &mut BTreeSet<u64>,
) -> Result<Position, Unplaced> {
    let mut rows = pushes(
        repo,
        pr,
        pull,
        Source::Current {
            moved,
            signed,
            preserve_visits: false,
        },
        progress,
        seen,
    )
    .await?;
    // Both histories can still lack a return, so only a signed push ends this.
    if signed.is_none() && progress.needs_sync {
        return Err(Unplaced::Unproved);
    }
    Ok(Position {
        push: rows.exact.pop().map(|(id, _)| id),
        updates: rows.updates,
        anchor: rows.anchor,
    })
}

// A background read publishes nothing. Keep all pending visits available
// to the Ready or signed hook that will have to prove them again.
pub(super) async fn background_anchor(
    repo: &ForgejoForge,
    pr: u64,
    pull: &Value,
    progress: &Progress,
    moved: bool,
    observed: bool,
) -> Result<Option<Anchor>, Unplaced> {
    let source = Source::Current {
        moved,
        signed: None,
        preserve_visits: moved || observed || progress.has_gap() || progress.needs_sync,
    };
    let rows = pushes(repo, pr, pull, source, progress, &mut BTreeSet::new()).await?;
    Ok(rows.anchor)
}

async fn pushes(
    repo: &ForgejoForge,
    pr: u64,
    pull: &Value,
    source: Source,
    progress: &Progress,
    seen: &mut BTreeSet<u64>,
) -> Result<PushRows, Unplaced> {
    let revision = date(&pull["updated_at"]).ok_or(BAD)?;
    let head = sha(&pull["head"]["sha"]).ok_or(BAD)?;
    let opener = actor(&pull["user"]).ok_or(BAD)?;
    let api = repo.repo_api(&repo.repo).map_err(|_| UPSTREAM)?;
    // Forgejo writes the push row before notifying the synchronized hook.
    let timeline = timeline_seen(repo, &api, pr, seen).await?;

    let mut ids = BTreeSet::new();
    let mut exact = Vec::new();
    let mut targets = Vec::new();
    let mut close = None;
    let mut reopen = None;
    let mut first_by_opener = None;
    let mut latest = None;
    let mut latest_exact = None;
    let mut latest_omitted = None;
    for row in timeline.as_array().ok_or(UPSTREAM)? {
        if row["type"] != "pull_push" {
            // Only a complete close/reopen pair between push rows can
            // explain branch activity with no PR timeline counterpart.
            if matches!(row["type"].as_str(), Some("close" | "reopen")) {
                let status = id(&row["id"]).map_err(|_| UPSTREAM)?;
                let at = date(&row["created_at"]).ok_or(UPSTREAM)?;
                if row["type"] == "close" {
                    reopen = None;
                    close =
                        (status > ids.last().copied().unwrap_or_default()).then_some((status, at));
                } else if let Some((prior, closed_at)) = close.take()
                    && status > prior
                    && at >= closed_at
                {
                    reopen = Some(((prior, status), at));
                }
            }
            continue;
        }
        let row_id = id(&row["id"]).map_err(|_| UPSTREAM)?;
        let first = ids.is_empty();
        if !ids.insert(row_id) {
            return Err(UPSTREAM.into());
        }
        let author = actor(&row["user"]).ok_or(UPSTREAM)?;
        let created = date(&row["created_at"]).ok_or(UPSTREAM)?;
        close = None;
        let preceding_reopen = reopen
            .take()
            .filter(|&((_, status), at)| status < row_id && at <= created)
            .map(|(pair, _)| pair);
        // Forgejo inserts the comment and updates the issue in separate
        // writes. The signed revision bounds the read. The record itself
        // supplies the durable identity and exact target.
        if let Source::Hook(sender) = source {
            if author != sender || created > revision {
                continue;
            }
        } else if ids.last() != Some(&row_id) {
            // Another push does not put an older row in its place.
            return Err(UPSTREAM.into());
        } else if created > revision {
            // Ready needs the latest push. Retry on a newer timeline
            // than the live read.
            return Err(Unplaced::Unproved);
        }
        let body = row["body"].as_str().ok_or(UPSTREAM)?;
        let push: Push = serde_json::from_str(body).map_err(|_| UPSTREAM)?;
        if push.is_force_push && push.commit_ids.len() != 2 {
            return Err(UPSTREAM.into());
        }
        if matches!(source, Source::Current { .. }) {
            targets.push(Target {
                id: row_id,
                before: push.is_force_push.then(|| push.commit_ids[0].clone()),
                head: push.commit_ids.last().cloned(),
                created,
                reopen: preceding_reopen,
            });
        }
        latest = Some((
            row_id,
            push.commit_ids.last().is_some_and(|commit| commit == head),
        ));
        match push.commit_ids.last() {
            Some(commit) if commit == head => {
                latest_exact = latest_exact.max(Some(created));
                if matches!(source, Source::Hook(_))
                    && first
                    && author == opener
                    && !push.is_force_push
                {
                    first_by_opener = Some((row_id, preceding_reopen.is_some()));
                } else {
                    exact.push((row_id, commit.clone()));
                }
            }
            Some(commit) if exact_commit(commit) => {}
            Some(_) => return Err(UPSTREAM.into()),
            None => latest_omitted = latest_omitted.max(Some(created)),
        }
    }

    if let Source::Current {
        moved,
        signed,
        preserve_visits,
    } = source
    {
        // The timeline may have regressed since webhook normalization.
        // Retry without spending the signed push if it disappeared.
        if let Some(push) = signed
            && !exact.iter().any(|(id, _)| *id == push)
        {
            return Err(Unplaced::Unproved);
        }
        let mut feed = creation::Feed::new(repo, pr, pull)?;
        let proof = feed
            .prove_current(&timeline, &targets, progress, preserve_visits)
            .await?;
        let Some(proof) = proof.filter(|proof| {
            proof.updates > progress.updates || (!moved && proof.updates == progress.updates)
        }) else {
            if signed.is_some() {
                // Incomplete or ambiguous evidence cannot resolve the gap.
                return Ok(PushRows::default());
            }
            return Err(Unplaced::Unproved);
        };
        match latest {
            None if proof.updates == 0 && progress.through == 0 => {}
            Some((id, true)) if id > progress.through || (!moved && id == progress.through) => {}
            _ => return Err(Unplaced::Unproved),
        }
        return Ok(PushRows {
            exact,
            updates: proof.updates,
            anchor: Some(proof.anchor),
        });
    }
    let Some((last, true)) = latest else {
        return Err(UPSTREAM.into());
    };
    if last <= progress.through || progress.has_gap() {
        return Err(UPSTREAM.into());
    }
    // An empty range carries no target. A signed hook uses a live branch
    // lookup and could refer to another push in the same second.
    if matches!(source, Source::Hook(_)) && latest_omitted >= latest_exact {
        return Err(UPSTREAM.into());
    }
    if let Some((id, after_reopen)) = first_by_opener
        && id == last
    {
        // Opening snapshots and genuine first pushes have the same timeline
        // shape. Corroborate a real ref update using the repository feed.
        let mut feed = creation::Feed::new(repo, pr, pull)?;
        feed.prove_first_push(&timeline, progress.origin(), after_reopen)
            .await?;
        exact.push((last, head.to_owned()));
    }
    Ok(PushRows {
        exact,
        ..PushRows::default()
    })
}

fn actor(value: &Value) -> Option<i64> {
    value["id"].as_i64().filter(|id| *id != 0)
}

pub(super) fn date(value: &Value) -> Option<DateTime<FixedOffset>> {
    DateTime::parse_from_rfc3339(value.as_str()?).ok()
}

fn sha(value: &Value) -> Option<&str> {
    value.as_str().filter(|commit| exact_commit(commit))
}
