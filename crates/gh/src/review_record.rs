//! Review activity recorded with a confirmed landing. These facts are for reporting.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use hgl_ai_bus::Bus;
use hgl_ai_proto::{ReviewReceipt, check_head, utc_stamp};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::bot::{self, Comment, NoteState};
use crate::exec::{self, Gh};
use crate::forge::{Forge, ReviewEvent};
use crate::landing::LandedMerge;
use crate::table::parse_time;
use crate::{Result, Settings, invalid, routing, state};

pub(crate) mod precheck;
mod report;
pub use precheck::{index_judgement, report as precheck_report};
pub use report::post_status;

#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReviewRecord {
    pub tier: Option<u8>,
    pub batch: Option<u64>,
    pub rounds: usize,
    pub reviewer_turns: usize,
    pub bot_rounds: usize,
    /// Seconds from the first Ready to the confirmed merge, when a Ready is available.
    pub ready_to_landed: Option<u64>,
    pub dropped: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub precheck: Option<PrecheckSummary>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PrecheckSummary {
    rounds: usize,
    tokens: u64,
}

impl ReviewRecord {
    pub(crate) fn line(&self, stamp: &str, repo: &str, pr: u64, merge: &str) -> String {
        let line = state::landed_line(stamp, repo, pr, merge);
        let record = serde_json::to_string(self).expect("review counts encode");
        format!("{line}\t{record}")
    }
}

pub(crate) fn label_tier(pr: &Value) -> Option<u8> {
    pr.get("labels")?
        .as_array()?
        .iter()
        .filter_map(|label| {
            let name = label.get("name")?.as_str()?;
            (1..=3).find(|tier| name.eq_ignore_ascii_case(&format!("tier-{tier}")))
        })
        .max()
}

// Pagination captures only bounded stdout. Discard external diagnostics and JSON errors
// here so no title, branch, body, or API response is copied into a landing or status error.
pub(crate) async fn list<G: Gh>(gh: &G, path: &str, what: &str) -> Result<Vec<Value>> {
    const MAX_BYTES: usize = 16 << 20;
    let fail = || invalid(format!("could not read {what} for the review record"));
    let raw = gh.read_bounded(path, true, MAX_BYTES).await.map_err(|e| {
        if crate::guard::not_github(&e) {
            e
        } else {
            fail()
        }
    })?;
    let pages = exec::parse_stream(what, &raw).map_err(|_| fail())?;
    if pages.is_empty() || pages.iter().any(|page| !page.is_array()) {
        return Err(fail());
    }
    Ok(exec::flatten(pages))
}

fn before(value: &str, cutoff: DateTime<Utc>) -> Option<DateTime<Utc>> {
    parse_time(value).filter(|at| *at <= cutoff)
}

fn comment_metrics(
    s: &Settings,
    comments: &[Comment],
    reviews: &[ReviewEvent],
    merged_at: DateTime<Utc>,
    record: &mut ReviewRecord,
) {
    let mut ready_at = None;
    let mut reviewed = HashSet::new();
    for review in reviews {
        if bot::is_bot(&review.author, &s.review_bot)
            && review
                .submitted_at
                .as_deref()
                .and_then(|at| before(at, merged_at))
                .is_some()
            && let Some(head) = review.commit.as_deref()
            && check_head(head).is_ok()
        {
            reviewed.insert(head.to_owned());
            record.bot_rounds += 1;
        }
    }

    let mut summaries = HashSet::new();
    for comment in comments {
        let Some(at) = before(&comment.created_at, merged_at) else {
            continue;
        };
        if bot::is_note_author(&comment.author, &s.note_authors)
            && let Some(header) = comment
                .body
                .lines()
                .next()
                .map(str::trim)
                .and_then(bot::note_header)
        {
            match header {
                (NoteState::Ready, Some(_)) => {
                    ready_at = Some(ready_at.map_or(at, |first: DateTime<Utc>| first.min(at)))
                }
                (NoteState::Sendback, _) => record.rounds += 1,
                _ => {}
            }
        }
        if !bot::is_bot(&comment.author, &s.review_bot) {
            continue;
        }
        if let Some(head) = comment.clean_receipt_head() {
            reviewed.insert(head.to_owned());
            record.bot_rounds += 1;
        }
        if before(&comment.updated_at, merged_at).is_some() {
            summaries.extend(
                bot::state_records(&comment.body)
                    .into_iter()
                    .filter_map(|round| {
                        let head = round.commit_sha?;
                        (round.status.as_deref() == Some("completed") && check_head(&head).is_ok())
                            .then_some(head)
                    }),
            );
        }
    }
    // The bot edits its summary. Count a completed head visible only in that summary once.
    record.bot_rounds += summaries
        .iter()
        .filter(|head| !reviewed.iter().any(|observed| head.starts_with(observed)))
        .count();
    record.ready_to_landed = ready_at.map(|ready| (merged_at - ready).num_seconds() as u64);
}

async fn review_notes(
    bus: &Bus,
    s: &Settings,
    repo: &str,
    pr: u64,
    tier: Option<u8>,
    merged_at: DateTime<Utc>,
) -> Result<(usize, Vec<(u64, ReviewReceipt)>)> {
    let hosts = bus.hosts().await?;
    let mut seats = vec![s.controller.clone()];
    if s.coord_seat != s.controller && !s.coord_seat.is_reserved() {
        seats.push(s.coord_seat.clone());
    }
    let mut turns = HashSet::new();
    let mut receipts = Vec::new();
    let mut seen = HashSet::new();
    let mut from = 1;
    while let (notes, Some(last)) = bus.read_page(&seats, from, 1000).await? {
        for item in notes {
            let note = &item.note;
            if before(&note.created_at, merged_at).is_some()
                && let Some(receipt) = state::routed_receipt(&s.owner, note)
                && receipt.pr == pr
                && receipt.repo == repo
            {
                let controller = note.sender == s.controller;
                let family = state::reviewer_family_matches(&hosts, &receipt);
                let original = routing::original(note);
                // A forwarded receipt has the same identity apart from its recipient.
                if !controller && family != Some(false) {
                    turns.insert(original);
                }
                if ((!controller && family == Some(true)) || (controller && tier == Some(1)))
                    && !(receipt.findings.is_empty() && receipt.disputes.is_empty())
                    && seen.insert(original)
                {
                    receipts.push((item.seq, receipt));
                }
            }
        }
        from = last + 1;
    }
    Ok((turns.len(), receipts))
}

struct LandingReview<'a> {
    repo: &'a str,
    pr: u64,
    merge: &'a LandedMerge,
    at: DateTime<Utc>,
    receipts: &'a [(u64, ReviewReceipt)],
}

/// The `landed.log` line of a confirmed merge, with its review record. The pull request's
/// comments and reviews are read through the repository's forge (FORGE-2).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn landed_line<G: Gh, F: Forge>(
    gh: &G,
    forge: &F,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    pr: u64,
    merge: &LandedMerge,
    lock: &crate::lock::LandLock,
) -> Result<String> {
    let mut record = ReviewRecord {
        tier: merge.review_tier,
        ..ReviewRecord::default()
    };
    let Some(at) = merge.merged_at else {
        return Ok(record.line(&hgl_ai_proto::utc_now_stamp(), repo, pr, merge.merge()));
    };
    let (activity, (turns, receipts)) = tokio::try_join!(
        forge.review_activity(repo, pr, !s.review_bot.is_empty()),
        review_notes(bus, s, repo, pr, merge.review_tier, at),
    )?;
    comment_metrics(s, &activity.comments, &activity.reviews, at, &mut record);
    record.reviewer_turns = turns;
    let evidence = LandingReview {
        repo,
        pr,
        merge,
        at,
        receipts: &receipts,
    };
    record.precheck = precheck::landed(gh, s, bus, lock, &evidence)
        .await?
        .map(|ledger| PrecheckSummary {
            rounds: ledger.rounds,
            tokens: ledger.tokens,
        });
    Ok(record.line(&utc_stamp(at), repo, pr, merge.merge()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn review_metrics_ignore_foreign_and_post_merge_text() {
        let s = crate::testutil::settings();
        let comment =
            |login, at, body| json!({"user":{"login": login}, "created_at": at, "body": body});
        let comments = [
            comment(
                "foreign",
                "2026-01-01T03:00:00Z",
                "[codex] Ready at 12345678",
            ),
            comment(
                "foreign",
                "2026-01-01T03:10:00Z",
                "[claude] Sent back: foreign findings",
            ),
            comment(
                "octo",
                "2026-01-01T03:30:00Z",
                "[codex] Ready: awaiting review",
            ),
            comment(
                "octo",
                "2026-01-01T04:00:00Z",
                "  [codex] Ready at 12345678  ",
            ),
            comment(
                "octo",
                "2026-01-01T04:30:00Z",
                "\t[claude] Sent back at 12345678 ",
            ),
            comment(
                "octo",
                "2026-01-01T04:45:00Z",
                "[claude] Sent back: two findings",
            ),
            comment(
                "octo",
                "2026-01-01T05:10:00Z",
                "[claude] Sent back: after merge",
            ),
            comment(
                "foreign",
                "2026-01-01T04:30:00Z",
                "Didn't find any major issues.\n**Reviewed commit:** `12345678`",
            ),
        ];
        let labels =
            json!({"labels": [{"name": "tier-1"}, {"name": "TIER-3"}, {"name": "tier-99"}]});
        let mut record = ReviewRecord {
            tier: label_tier(&labels),
            ..ReviewRecord::default()
        };
        let reviews: Vec<Value> =
            serde_json::from_str(&crate::testutil::fixture("reviews-findings.json")).unwrap();
        let text = |v: &Value, p: &str| v.pointer(p).and_then(Value::as_str).map(str::to_owned);
        let reviews: Vec<ReviewEvent> = reviews
            .iter()
            .map(|r| ReviewEvent {
                author: text(r, "/user/login").unwrap_or_default(),
                commit: text(r, "/commit_id"),
                submitted_at: text(r, "/submitted_at"),
            })
            .collect();
        let comments: Vec<Comment> = comments.iter().map(Comment::from_rest).collect();
        comment_metrics(
            &s,
            &comments,
            &reviews,
            parse_time("2026-01-01T05:00:00Z").unwrap(),
            &mut record,
        );
        assert_eq!(
            record,
            ReviewRecord {
                tier: Some(3),
                rounds: 2,
                ready_to_landed: Some(3600),
                bot_rounds: 2,
                ..ReviewRecord::default()
            }
        );
    }
}
