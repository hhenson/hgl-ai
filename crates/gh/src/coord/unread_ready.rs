//! hgl-ai#1905: a fleet comment that carries the stamped header for a pull request's present
//! head but is not read as Ready is reported once to the controller, with the pull request
//! and the reason. The PR table carries one `# unread-ready` line per comment reported; the
//! report is durable in the alert queue before the table that records it is written, as the
//! round's other alerts are.

use std::collections::BTreeSet;

use hgl_ai_proto::{Kind, Note};

use super::alerts::Entry;
use crate::Settings;
use crate::table::PrInfo;

const LINE: &str = "# unread-ready\t";

/// `(repo, pr, head, comment created_at)`.
type Key = (String, u64, String, String);

fn key(i: &PrInfo) -> Option<Key> {
    let u = i.unread_ready.as_ref().filter(|_| !i.row.draft)?;
    Some((
        i.row.repo.clone(),
        i.row.number,
        i.row.head.clone(),
        u.at.clone(),
    ))
}

/// The comments the previous table records as reported.
fn reported(previous_table: &str) -> BTreeSet<Key> {
    previous_table
        .lines()
        .filter_map(|line| {
            let [repo, pr, head, at] = line.strip_prefix(LINE)?.split('\t').collect::<Vec<_>>()[..]
            else {
                return None;
            };
            Some((repo.into(), pr.parse().ok()?, head.into(), at.into()))
        })
        .collect()
}

/// The table lines that record this round's unread comments as reported.
pub(super) fn lines(infos: &[PrInfo]) -> String {
    infos
        .iter()
        .filter_map(key)
        .map(|(repo, pr, head, at)| format!("{LINE}{repo}\t{pr}\t{head}\t{at}\n"))
        .collect()
}

/// A report for each unread comment the previous table does not record and `pending` (a
/// round whose queue could not be staged) does not hold.
pub(super) fn reports(
    s: &Settings,
    previous_table: &str,
    infos: &[PrInfo],
    pending: &[Entry],
) -> Vec<Entry> {
    let done = reported(previous_table);
    let held: BTreeSet<String> = pending.iter().map(|e| e.note().msg_id()).collect();
    infos
        .iter()
        .filter(|i| key(i).is_some_and(|k| !done.contains(&k)))
        .map(|i| note(s, i))
        .filter(|n| !held.contains(&n.msg_id()))
        .map(Entry::from_note)
        .collect()
}

fn note(s: &Settings, i: &PrInfo) -> Note {
    let u = i.unread_ready.as_ref().expect("an unread Ready");
    let body = format!(
        "[coord] Alert: {}#{} at {}: a fleet comment at {} carries the stamped header for this head but is not read as Ready: {}. Ask its author to post the first lines `hgl-ai note send --kind ready` prints.\n{}\n",
        i.row.repo,
        i.row.number,
        i.row.head,
        u.at,
        u.why.reason(),
        i.url
    );
    let mut n = Note::new(s.coord_seat.clone(), s.controller.clone(), Kind::Note, body);
    n.repo = Some(i.row.repo.clone());
    n.issue = i.row.number;
    n.head = Some(i.row.head.clone()).filter(|h| hgl_ai_proto::check_head(h).is_ok());
    n
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bot::{BotState, Unread};
    use crate::table::{Checks, Row, UnreadReady};

    fn info(number: u64, unread: Option<&str>) -> PrInfo {
        PrInfo {
            risk_high: false,
            labels: Vec::new(),
            row: Row {
                repo: "alpha".into(),
                number,
                head: "1".repeat(40),
                draft: false,
                bot: BotState::None,
                unresolved: 0,
                checks: Checks::Pass,
                updated: "20261212T120000Z".into(),
                detail: Default::default(),
            },
            branch: format!("codex/q{number}-x"),
            cross_repository: false,
            base: "main".into(),
            note: None,
            ready_families: Vec::new(),
            ready_at: None,
            ready_cleared: None,
            carried_ready_at: None,
            train_merge: None,
            train_ready_at: None,
            comment_gap: false,
            unread_ready: unread.map(|at| UnreadReady {
                at: at.into(),
                why: Unread::NoNoteLine,
            }),
            url: format!("https://forge.example.test/o/alpha/pulls/{number}"),
            review_url: None,
        }
    }

    /// A comment is reported in the first round that sees it; the table it writes records
    /// it, so the next round does not report it again. A new comment is reported.
    #[test]
    fn an_unread_comment_is_reported_once() {
        let s = crate::testutil::settings();
        let round = [info(7, Some("2026-12-12T10:00:00Z")), info(8, None)];
        let first = reports(&s, "", &round, &[]);
        assert_eq!(first.len(), 1);
        let body = &first[0].note().body;
        assert!(body.contains("alpha#7 at "), "{body}");
        assert!(body.contains("not a note line"), "{body}");
        assert_eq!(first[0].note().issue, 7);

        // A round whose queue was not staged keeps its reports pending: none is added twice.
        assert!(reports(&s, "", &round, &first).is_empty());
        let table = format!("alpha\t7\t...\n{}", lines(&round));
        assert!(reports(&s, &table, &round, &first).is_empty());

        let later = [info(7, Some("2026-12-12T11:00:00Z"))];
        assert_eq!(reports(&s, &table, &later, &[]).len(), 1);

        let mut draft = info(9, Some("2026-12-12T10:00:00Z"));
        draft.row.draft = true;
        assert!(reports(&s, "", &[draft], &[]).is_empty());
    }
}
