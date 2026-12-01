//! Check standing GitHub Readys for a retained review request, independently of the cursor.
use std::time::Duration;

use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};

use super::*;

const READY_ALERT_AFTER: Duration = Duration::from_secs(30 * 60);

struct Waiting<'a> {
    pr: &'a PrInfo,
    since: DateTime<Utc>,
    issue: u64,
    alert_id: String,
}

impl<'a> Waiting<'a> {
    fn new(pr: &'a PrInfo, now: DateTime<Utc>, age: Duration, s: &Settings) -> Option<Self> {
        let row = &pr.row;
        if row.draft
            || pr.base != "main"
            || pr.note != Some(NoteState::Ready)
            || !automatic(s, &row.repo)
            || hgl_ai_proto::build::check_repo(&row.repo).is_err()
            || hgl_ai_proto::check_head(&row.head).is_err()
        {
            return None;
        }
        let since = crate::table::parse_time(pr.ready_at.as_deref()?)?;
        if (now - since).to_std().ok()? < age {
            return None;
        }
        let key = format!("{}#{} {} {since}", row.repo, row.number, row.head);
        let alert_id = format!("coord-ready-stalled-{}", hex::encode(Sha256::digest(key)));
        Some(Self {
            pr,
            since,
            issue: row.number,
            alert_id,
        })
    }

    fn resolved_by(&self, item: &Note, id: Option<&str>, s: &Settings) -> bool {
        let row = &self.pr.row;
        match item.kind {
            Kind::Note => {
                id == Some(&self.alert_id)
                    && item.sender == s.coord_seat
                    && item.recipient == s.controller
                    && item.issue == row.number
            }
            Kind::Review => {
                (item.sender == s.controller || item.sender == s.coord_seat)
                    && item.issue == row.number
            }
            Kind::Sendback => {
                (item.sender == s.controller || item.sender == s.coord_seat)
                    && [row.number, self.issue].contains(&item.issue)
                    && hgl_ai_proto::parse_stamp(&item.created_at)
                        .is_some_and(|at| at >= self.since)
            }
            _ => false,
        }
    }
}

pub(super) async fn alert(
    gh: &impl Gh,
    s: &Settings,
    bus: &Bus,
    infos: &[PrInfo],
    lease: &LandLock,
    now: DateTime<Utc>,
) -> Result<()> {
    let age = READY_ALERT_AFTER.max(s.precheck_bot_wait);
    let mut waiting = BTreeMap::<_, BTreeMap<_, Vec<_>>>::new();
    for w in infos.iter().filter_map(|pr| Waiting::new(pr, now, age, s)) {
        let row = &w.pr.row;
        waiting
            .entry(row.repo.as_str())
            .or_default()
            .entry(row.head.as_str())
            .or_default()
            .push(w);
    }
    if waiting.is_empty() {
        return Ok(());
    }
    let parked = bus
        .state_get(CHECKPOINT)
        .await?
        .and_then(|entry| serde_json::from_str::<Checkpoint>(&entry.value).ok())
        .map_or_else(BTreeMap::new, |checkpoint| checkpoint.waiting);
    let trees = bus.trees().await?;
    for w in waiting
        .values_mut()
        .flat_map(BTreeMap::values_mut)
        .flatten()
    {
        let pr = w.pr;
        w.issue = state::pr_task(&trees, &pr.row.repo, &pr.branch, pr.row.number);
    }
    let mut from = 1;
    while let (notes, Some(last)) = bus
        .read_note_history_page_with_ids(from, HISTORY_PAGE)
        .await?
    {
        for (item, id) in notes {
            let n = &item.note;
            if let (Some(repo), Some(head)) = (n.repo.as_deref(), n.head.as_deref())
                && let Some(matches) = waiting.get_mut(repo).and_then(|prs| prs.get_mut(head))
            {
                matches.retain(|w| {
                    let awaiting_bot = !s.review_bot.is_empty()
                        && n.kind == Kind::Ready
                        && n.recipient == s.coord_seat
                        && parked.get(&item.seq) == Some(&w.pr.row.number)
                        && !checks::bot_expired(n, s.precheck_bot_wait, now);
                    !awaiting_bot && !w.resolved_by(n, id.as_deref(), s)
                });
            }
        }
        if waiting
            .values()
            .flat_map(BTreeMap::values)
            .all(Vec::is_empty)
        {
            return Ok(());
        }
        from = last + 1;
    }
    let mut error = None;
    for w in waiting.values().flat_map(BTreeMap::values).flatten() {
        let (repo, pr, head) = (&w.pr.row.repo, w.pr.row.number, &w.pr.row.head);
        lease.confirm("rechecking stalled Ready PR").await?;
        let current =
            match crate::gate::fetch_pr(gh, s, repo, pr)
                .await
                .map_err(crate::redacted_gh_error(
                    "could not recheck stalled Ready PR",
                )) {
                Ok(current) => current,
                Err(e) => {
                    lease
                        .confirm("handling stalled Ready PR recheck failure")
                        .await?;
                    if stop_round(&e) {
                        return Err(e);
                    }
                    error.get_or_insert(e);
                    continue;
                }
            };
        if current.head != *head
            || current.state != "open"
            || current.merged
            || current.draft
            || current.base != "main"
        {
            continue;
        }
        let minutes = age.as_secs() / 60;
        let mut note = Note::new(
            s.coord_seat.clone(),
            s.controller.clone(),
            Kind::Note,
            format!(
                "[coord] Alert: {repo}#{pr} at {head} has been Ready for at least {minutes} minutes without a review request."
            ),
        );
        note.repo = Some(repo.clone());
        note.issue = pr;
        note.head = Some(head.clone());
        lease.confirm("alerting on stalled Ready").await?;
        let sent = bus.send_with_id(&note, &w.alert_id).await?;
        if !sent.duplicate {
            tracing::warn!(%repo, pr, %head, "Ready has no review request");
        }
    }
    error.map_or(Ok(()), Err)
}
