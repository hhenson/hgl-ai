//! hgl-ai#1905: a fleet comment that carries the stamped header for a pull request's present
//! head but is not read as Ready is reported once to the controller, with the pull request
//! and the reason. The PR table carries one `# unread-ready` line per comment reported; the
//! report is durable in the alert queue before the table that records it is written, as the
//! round's other alerts are. A report's identity is its comment's key, so an observation
//! repeated before the table is written is queued and sent once. A reported key stays in
//! the table while its pull request stands at that head, or was not read this round.

use std::collections::BTreeSet;

use hgl_ai_proto::{Kind, Note};

use super::alerts::Entry;
use crate::Settings;
use crate::forge::Round;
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

/// The message ID and queue identity of the report on `k`.
fn identity(k: &Key) -> String {
    format!(
        "coord-unread-ready/{}",
        serde_json::to_string(k).expect("an unread Ready key encodes")
    )
}

/// Whether the round read every open pull request of `repo`.
fn listed_in_full(round: &Round, repo: &str) -> bool {
    round
        .repo(repo)
        .is_some_and(|r| r.complete && r.pulls.is_some())
}

/// The table lines that record the comments reported: this round's unread ones, and each
/// earlier one whose pull request stands at the same head, or whose repository was not read
/// in full (a closed pull request's keys go once its repository is).
pub(super) fn lines(previous_table: &str, infos: &[PrInfo], round: &Round) -> String {
    let mut keep: BTreeSet<Key> = reported(previous_table)
        .into_iter()
        .filter(|(repo, pr, head, _)| {
            match infos
                .iter()
                .find(|i| &i.row.repo == repo && i.row.number == *pr)
            {
                Some(i) => &i.row.head == head,
                None => !listed_in_full(round, repo),
            }
        })
        .collect();
    keep.extend(infos.iter().filter_map(key));
    keep.into_iter()
        .map(|(repo, pr, head, at)| format!("{LINE}{repo}\t{pr}\t{head}\t{at}\n"))
        .collect()
}

/// A report for each unread comment the previous table does not record and `pending` (a
/// round whose queue could not be staged) does not hold. The durable queue keeps one entry
/// per identity as well.
pub(super) fn reports(
    s: &Settings,
    previous_table: &str,
    infos: &[PrInfo],
    pending: &[Entry],
) -> Vec<Entry> {
    let done = reported(previous_table);
    let held: BTreeSet<&str> = pending.iter().filter_map(Entry::identity).collect();
    infos
        .iter()
        .filter_map(|i| Some((i, key(i)?)))
        .filter(|(_, k)| !done.contains(k) && !held.contains(identity(k).as_str()))
        .map(|(i, k)| Entry::from_note(note(s, i), identity(&k)))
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
            ready_gpt_seats: Vec::new(),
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

    /// A round that read alpha's open pull requests in full, or not at all.
    fn read(full: bool) -> Round {
        Round {
            repos: full
                .then(|| crate::forge::RepoRound {
                    repo: "alpha".into(),
                    pulls: Some(Vec::new()),
                    complete: true,
                    ..Default::default()
                })
                .into_iter()
                .collect(),
            missing: if full {
                Vec::new()
            } else {
                vec!["alpha".into()]
            },
            allowance: crate::forge::RateLimit::unmetered(),
        }
    }

    /// The comment times `table` records as reported for alpha#7.
    fn recorded(table: &str) -> Vec<String> {
        reported(table)
            .into_iter()
            .filter(|k| k.1 == 7)
            .map(|k| k.3)
            .collect()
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
        let table = format!("alpha\t7\t...\n{}", lines("", &round, &read(true)));
        assert!(reports(&s, &table, &round, &first).is_empty());

        let later = [info(7, Some("2026-12-12T11:00:00Z"))];
        assert_eq!(reports(&s, &table, &later, &[]).len(), 1);

        let mut draft = info(9, Some("2026-12-12T10:00:00Z"));
        draft.row.draft = true;
        assert!(reports(&s, "", &[draft], &[]).is_empty());
    }

    /// Review 9035 (1): an observation repeated in a later second, before the table that
    /// records the first is written, has the same identity: neither `pending` nor the
    /// durable queue (`alerts`' own test) holds it twice, and its message ID is the same.
    #[test]
    fn a_repeated_observation_keeps_one_identity() {
        let s = crate::testutil::settings();
        let round = [info(7, Some("2026-12-12T10:00:00Z"))];
        let first = reports(&s, "", &round, &[]);
        let mut later = reports(&s, "", &round, &[]);
        later[0].note_mut().created_at = "20261212T100059Z".into();
        assert_ne!(first[0].note(), later[0].note());
        assert_eq!(first[0].identity(), later[0].identity());
        assert!(reports(&s, "", &round, &later).is_empty());
    }

    /// Review 9035 (2): a reported comment stays recorded while its pull request stands at
    /// that head, whatever comment this round selects, and while its repository is not read
    /// in full; it goes with a new head, or once a full read no longer lists the PR.
    #[test]
    fn reported_comments_are_kept_until_their_head_or_pull_request_goes() {
        let s = crate::testutil::settings();
        let (a, b) = ("2026-12-12T10:00:00Z", "2026-12-12T11:00:00Z");
        let full = read(true);
        let t1 = lines("", &[info(7, Some(a))], &full);
        let t2 = lines(&t1, &[info(7, Some(b))], &full);
        assert_eq!(recorded(&t2), [a, b]);
        // B is edited into a valid note: nothing is selected, and A is not reported again.
        let none = [info(7, None)];
        let t3 = lines(&t2, &none, &full);
        assert_eq!(recorded(&t3), [a, b]);
        assert!(reports(&s, &t3, &[info(7, Some(a))], &[]).is_empty());
        // A round that did not read the repository keeps them; a full read without the PR
        // (closed) drops them, as does a new head.
        assert_eq!(recorded(&lines(&t3, &[], &read(false))), [a, b]);
        assert!(recorded(&lines(&t3, &[], &full)).is_empty());
        let mut moved = info(7, None);
        moved.row.head = "2".repeat(40);
        assert!(recorded(&lines(&t3, &[moved], &full)).is_empty());
    }
}
