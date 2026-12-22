//! Check standing Ready comments for a retained review request, independently of the cursor.
use std::time::Duration;

use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};

use super::*;

const READY_ALERT_AFTER: Duration = Duration::from_secs(15 * 60);

struct Waiting<'a> {
    pr: &'a PrInfo,
    since: DateTime<Utc>,
    issue: u64,
    alert_id: String,
    source: Option<u64>,
    /// A Ready note at this head reached a review inbox, whatever task it names.
    noted: bool,
    handoff: Option<ReadyHandoff>,
}

impl<'a> Waiting<'a> {
    fn new(pr: &'a PrInfo, now: DateTime<Utc>) -> Option<Self> {
        let row = &pr.row;
        if row.draft
            || pr.base != "main"
            || pr.note != Some(NoteState::Ready)
            || hgl_ai_proto::build::check_repo(&row.repo).is_err()
            || hgl_ai_proto::check_head(&row.head).is_err()
        {
            return None;
        }
        let since = crate::table::parse_time(pr.ready_at.as_deref()?)?;
        // Older comments outlive both requests and previous alerts.
        let age = (now - since).to_std().ok()?;
        if !(READY_ALERT_AFTER..hgl_ai_bus::NOTES_MAX_AGE).contains(&age) {
            return None;
        }
        let key = format!("{}#{} {}", row.repo, row.number, row.head);
        let alert_id = format!("coord-ready-stalled-{}", hex::encode(Sha256::digest(key)));
        Some(Self {
            pr,
            since,
            issue: row.number,
            alert_id,
            source: None,
            noted: false,
            handoff: None,
        })
    }

    fn reason(&self, s: &Settings, c: &Checkpoint) -> String {
        let repo = &self.pr.row.repo;
        if hgl_ai_config::ReviewPool::hand_routed(repo, &s.spec_repos)
            || s.coord_seat == s.controller
        {
            return format!("manual review by {}", s.controller);
        }
        if !automatic(s, repo) {
            return if s
                .review_pools
                .get(repo)
                .is_none_or(|p| !p.manual && p.all_seats().next().is_none())
            {
                "no review pool".into()
            } else {
                format!("manual review by {}", s.controller)
            };
        }
        if let Some(route) = &self.handoff {
            return route.detail();
        }
        // The Ready comment was read (it started the clock): say where its note stopped.
        let Some(seq) = self.source else {
            return if self.noted {
                "its Ready note names another task"
            } else {
                "no Ready note for this head on the hub (a pull request comment alone is not routed)"
            }
            .into();
        };
        if c.waiting.contains_key(&seq) {
            "pre-check pending".into()
        } else if c.merge_wait.contains_key(&seq) {
            "merge review pending".into()
        } else if c
            .sets
            .get(repo)
            .is_some_and(|set| set.members.iter().any(|m| m.seq == seq))
        {
            "review set pending".into()
        } else if seq > c.after {
            format!("routing has not reached its Ready note {seq}")
        } else {
            format!("its Ready note {seq} led to no review request")
        }
    }

    fn resolved_by(&mut self, note: &StreamNote, id: Option<&str>, s: &Settings) -> bool {
        let row = &self.pr.row;
        let item = &note.note;
        match item.kind {
            Kind::Ready if s.is_review_inbox(&item.recipient) => {
                // Typed notes explain a delay, but only the standing comment starts the clock.
                if forwarded_from(id).is_some() {
                    if let Some(route) = ReadyHandoff::from_header(item, row.number) {
                        self.handoff = Some(route);
                    }
                } else {
                    self.noted = true;
                    if [row.number, self.issue].contains(&item.issue) {
                        self.source = Some(note.seq);
                        self.handoff = None;
                    }
                }
                false
            }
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
    let mut waiting = BTreeMap::<_, BTreeMap<_, Vec<_>>>::new();
    for w in infos.iter().filter_map(|pr| Waiting::new(pr, now)) {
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
    let trees = bus.trees().await?;
    for w in waiting
        .values_mut()
        .flat_map(BTreeMap::values_mut)
        .flatten()
    {
        let pr = w.pr;
        w.issue = state::pr_task(
            &trees,
            &pr.row.repo,
            &pr.branch,
            pr.row.number,
            &s.branch_prefix,
        );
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
                matches.retain_mut(|w| !w.resolved_by(&item, id.as_deref(), s));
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
    let (c, _) = Checkpoint::load(bus).await?;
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
        let minutes = READY_ALERT_AFTER.as_secs() / 60;
        let mut note = Note::new(
            s.coord_seat.clone(),
            s.controller.clone(),
            Kind::Note,
            format!(
                "[coord] Alert: {repo}#{pr} at {head} has been Ready for at least {minutes} minutes without a review request. Reason: {}.",
                w.reason(s, &c)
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
