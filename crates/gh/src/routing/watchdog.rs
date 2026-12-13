//! Check standing Readys against retained requests, independently of the routing cursor.
use std::time::Duration;

use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};

use super::*;

pub(super) const READY_ALERT_AFTER: Duration = Duration::from_secs(15 * 60);

struct Waiting<'a> {
    pr: &'a PrInfo,
    issue: u64,
    authors: Vec<Seat>,
    comment: Option<DateTime<Utc>>,
    source: Option<(u64, DateTime<Utc>)>,
    handoff: Option<ReadyHandoff>,
    sent_back: Option<DateTime<Utc>>,
}

impl<'a> Waiting<'a> {
    fn new(pr: &'a PrInfo, trees: &[TreeRecord]) -> Option<Self> {
        let row = &pr.row;
        if row.draft || pr.base != "main"
            || matches!(pr.note, Some(NoteState::Approved | NoteState::Landed))
            // The coordinator's unread-ready queue already reports malformed headers.
            || pr.unread_ready.is_some()
            || hgl_ai_proto::build::check_repo(&row.repo).is_err()
            || hgl_ai_proto::check_head(&row.head).is_err()
        {
            return None;
        }
        let issue = state::pr_task(trees, &row.repo, &pr.branch, row.number);
        let authors = Pull { pr, issue }.current_seats(trees);
        let comment = pr
            .ready_at
            .as_deref()
            .and_then(crate::table::parse_time)
            .filter(|_| pr.note == Some(NoteState::Ready));
        (comment.is_some() || !authors.is_empty()).then_some(Self {
            pr,
            issue,
            authors,
            comment,
            source: None,
            handoff: None,
            sent_back: None,
        })
    }

    fn since(&self) -> Option<DateTime<Utc>> {
        self.source
            .map(|(_, at)| at)
            .into_iter()
            .chain(self.comment)
            .min()
    }

    fn alert_id(&self, since: DateTime<Utc>) -> String {
        let row = &self.pr.row;
        let key = format!("{}#{} {} {since}", row.repo, row.number, row.head);
        format!("coord-ready-stalled-{}", hex::encode(Sha256::digest(key)))
    }

    fn reason(&self, s: &Settings, c: &Checkpoint) -> String {
        let repo = &self.pr.row.repo;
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
        if let Some((seq, _)) = self.source {
            if c.waiting.contains_key(&seq) {
                return "pre-check pending".into();
            }
            if c.merge_wait.contains_key(&seq) {
                return "merge review pending".into();
            }
            if c.sets
                .get(repo)
                .is_some_and(|set| set.members.iter().any(|m| m.seq == seq))
            {
                return "review set pending".into();
            }
        }
        "not read as Ready".into()
    }

    fn resolved_by(&mut self, item: &StreamNote, id: Option<&str>, s: &Settings) -> bool {
        let row = &self.pr.row;
        let n = &item.note;
        let by_router = n.sender == s.controller || n.sender == s.coord_seat;
        match n.kind {
            Kind::Ready if n.recipient == s.controller || n.recipient == s.coord_seat => {
                if forwarded_from(id).is_some() {
                    if let Some(h) = ReadyHandoff::from_header(n, row.number) {
                        self.handoff = Some(h);
                    }
                } else if [row.number, self.issue].contains(&n.issue)
                    && self.authors.contains(&n.sender)
                    && let Some(at) = hgl_ai_proto::parse_stamp(&n.created_at)
                    && self
                        .pr
                        .ready_cleared
                        .as_deref()
                        .and_then(crate::table::parse_time)
                        .is_none_or(|cleared| cleared < at)
                {
                    self.source = Some((item.seq, at));
                    self.handoff = None;
                }
            }
            Kind::Note
                if n.sender == s.coord_seat
                    && n.recipient == s.controller
                    && n.issue == row.number =>
            {
                return self
                    .since()
                    .into_iter()
                    .chain(self.comment)
                    .any(|at| id == Some(&self.alert_id(at)));
            }
            Kind::Review if by_router && n.issue == row.number => return true,
            Kind::Sendback if by_router && [row.number, self.issue].contains(&n.issue) => {
                self.sent_back = hgl_ai_proto::parse_stamp(&n.created_at);
            }
            _ => {}
        }
        false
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
    if infos.is_empty() {
        return Ok(());
    }
    let trees = bus.trees().await?;
    let mut waiting = BTreeMap::<_, BTreeMap<_, Vec<_>>>::new();
    for w in infos.iter().filter_map(|pr| Waiting::new(pr, &trees)) {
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
        let Some(since) = w.since() else { continue };
        // A comment alone older than note retention can no longer be checked
        // for a request or a previous report. Do not re-alert it on every expiry.
        if now < since + READY_ALERT_AFTER
            || (w.source.is_none() && now >= since + hgl_ai_bus::NOTES_MAX_AGE)
            || w.sent_back.is_some_and(|at| at >= since)
            || w.source
                .is_some_and(|(seq, _)| c.merge_carried.contains(&seq))
        {
            continue;
        }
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
        let sent = bus.send_with_id(&note, &w.alert_id(since)).await?;
        if !sent.duplicate {
            tracing::warn!(%repo, pr, %head, "Ready has no review request");
        }
    }
    error.map_or(Ok(()), Err)
}
