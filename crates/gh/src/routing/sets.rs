//! Review sets (hgl-ai#1769, owner ruling of 2026-12-11 on hgl-ai#1751): the round 1 Readys
//! of one repository wait together for a short window, then go to one reviewer in one turn,
//! one `review` note and one receipt for each member. The waiting set and a send in progress
//! are hub state in the routing checkpoint, written under the routing lease, never memory.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use hgl_ai_proto::{Family, ReviewSet, Seat, SetMember};
use serde::{Deserialize, Serialize};

use super::ReadyReason;

/// One Ready waiting in a set: its source note and the pull request and head it names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Member {
    pub seq: u64,
    pub pr: u64,
    pub head: String,
}

/// A repository's waiting set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Waiting {
    /// When its first Ready joined, Unix seconds: the window counts from here.
    pub opened: i64,
    pub members: Vec<Member>,
}

impl Waiting {
    /// Its window has ended or it is full.
    pub fn due(&self, now: DateTime<Utc>, window_minutes: u32, max: u32) -> bool {
        self.members.len() >= max as usize
            || now.timestamp() >= self.opened.saturating_add(i64::from(window_minutes) * 60)
    }

    /// When its window ends, Unix seconds.
    pub fn ends(&self, window_minutes: u32) -> i64 {
        self.opened.saturating_add(i64::from(window_minutes) * 60)
    }
}

/// Add `member` to `repo`'s set, opening one at `now` if none waits. A member of the same
/// pull request leaves first: its head has moved, and the new Ready is the new member (PC-1).
/// Returns the set's size after.
pub(super) fn join(
    sets: &mut BTreeMap<String, Waiting>,
    repo: &str,
    member: Member,
    now: DateTime<Utc>,
) -> usize {
    leave(sets, repo, member.pr);
    let set = sets.entry(repo.to_owned()).or_insert_with(|| Waiting {
        opened: now.timestamp(),
        members: Vec::new(),
    });
    set.members.push(member);
    set.members.len()
}

/// Take `pr` out of `repo`'s set (a new head that goes alone, or that joins again); an
/// emptied set is closed, so the next Ready opens a new window. Returns what left.
pub(super) fn leave(sets: &mut BTreeMap<String, Waiting>, repo: &str, pr: u64) -> Vec<Member> {
    let Some(set) = sets.get_mut(repo) else {
        return Vec::new();
    };
    let (gone, kept) = std::mem::take(&mut set.members)
        .into_iter()
        .partition(|m| m.pr == pr);
    set.members = kept;
    if set.members.is_empty() {
        sets.remove(repo);
    }
    gone
}

/// A member re-planned at send: still a first review, with the seats allowed to review it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Candidate {
    pub member: Member,
    pub authors: Vec<Family>,
    /// Seats of its pool and tier that may review it: never its authors' family, never one
    /// of its implementors, capable of its class.
    pub seats: Vec<Seat>,
}

/// How a due set goes out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Part {
    /// These members, by index, to one reviewer allowed for every one of them.
    Reviewer { to: Seat, members: Vec<usize> },
    /// No one reviewer is allowed for these: each goes to the controller as a single Ready.
    NoReviewer { members: Vec<usize> },
}

/// One reviewer allowed for every candidate, the least loaded (then by name). When there is
/// none, the set is split by author family and each part gets its own; a part with none is
/// handed to the controller.
pub(super) fn split(candidates: &[Candidate], load: impl Fn(&Seat) -> usize) -> Vec<Part> {
    let pick = |members: &[usize]| -> Option<Seat> {
        let (first, rest) = members.split_first()?;
        candidates[*first]
            .seats
            .iter()
            .filter(|seat| rest.iter().all(|i| candidates[*i].seats.contains(seat)))
            .min_by_key(|seat| (load(seat), (*seat).clone()))
            .cloned()
    };
    let all: Vec<usize> = (0..candidates.len()).collect();
    if all.is_empty() {
        return Vec::new();
    }
    if let Some(to) = pick(&all) {
        return vec![Part::Reviewer { to, members: all }];
    }
    let mut by_family: Vec<(&[Family], Vec<usize>)> = Vec::new();
    for (i, c) in candidates.iter().enumerate() {
        match by_family
            .iter_mut()
            .find(|(f, _)| *f == c.authors.as_slice())
        {
            Some((_, members)) => members.push(i),
            None => by_family.push((&c.authors, vec![i])),
        }
    }
    by_family
        .into_iter()
        .map(|(_, members)| match pick(&members) {
            Some(to) => Part::Reviewer { to, members },
            None => Part::NoReviewer { members },
        })
        .collect()
}

/// What a member of a set being sent gets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Plan {
    /// A `review` note to this reviewer, carrying the set (none for a part of one).
    Review {
        to: Seat,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        set: Option<ReviewSet>,
    },
    /// The controller gets it, as a single Ready would.
    Handoff(ReadyReason),
    /// No longer a first review at the head it joined with: planned again on its own.
    Single,
}

/// A set being sent: the members still to send, in order. Written before the first note
/// goes, each member removed once its note is out, so a restart sends each exactly once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Sending {
    pub repo: String,
    pub left: Vec<(Member, Plan)>,
}

/// The set a part's notes carry: the stream sequence of its first Ready and every member.
pub(super) fn review_set(members: &[&Member]) -> Option<ReviewSet> {
    (members.len() > 1).then(|| ReviewSet {
        id: members.iter().map(|m| m.seq).min().unwrap_or_default(),
        members: members
            .iter()
            .map(|m| SetMember {
                pr: m.pr,
                head: m.head.clone(),
            })
            .collect(),
    })
}

/// The send order of a due set: each part's members with their plan. A part whose reviewer
/// is already at `max_load` hands its members to the controller, as a full pool does today.
pub(super) fn plans(
    candidates: &[Candidate],
    parts: &[Part],
    load: impl Fn(&Seat) -> usize,
    max_load: usize,
) -> Vec<(Member, Plan)> {
    let mut out = Vec::new();
    for part in parts {
        match part {
            Part::Reviewer { to, members } if load(to) < max_load => {
                let listed: Vec<&Member> = members.iter().map(|i| &candidates[*i].member).collect();
                let set = review_set(&listed);
                for m in listed {
                    out.push((
                        m.clone(),
                        Plan::Review {
                            to: to.clone(),
                            set: set.clone(),
                        },
                    ));
                }
            }
            Part::Reviewer { members, .. } => out.extend(members.iter().map(|i| {
                (
                    candidates[*i].member.clone(),
                    Plan::Handoff(ReadyReason::AtCapacity),
                )
            })),
            Part::NoReviewer { members } => out.extend(members.iter().map(|i| {
                (
                    candidates[*i].member.clone(),
                    Plan::Handoff(ReadyReason::NoReviewer),
                )
            })),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seat(s: &str) -> Seat {
        Seat::new(s).unwrap()
    }

    fn at(minute: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000 + minute * 60, 0).unwrap()
    }

    fn member(seq: u64, pr: u64, h: char) -> Member {
        Member {
            seq,
            pr,
            head: h.to_string().repeat(40),
        }
    }

    fn candidate(seq: u64, pr: u64, authors: &[Family], seats: &[&str]) -> Candidate {
        Candidate {
            member: member(seq, pr, 'a'),
            authors: authors.to_vec(),
            seats: seats.iter().map(|s| seat(s)).collect(),
        }
    }

    #[test]
    fn a_set_of_one_is_due_at_its_window_end_and_not_before() {
        let mut sets = BTreeMap::new();
        assert_eq!(join(&mut sets, "alpha", member(10, 3, 'a'), at(0)), 1);
        let set = &sets["alpha"];
        assert!(!set.due(at(9), 10, 5));
        assert!(set.due(at(10), 10, 5));
        assert_eq!(set.ends(10), at(10).timestamp());
        // A later member does not move the window: it counts from the first Ready.
        join(&mut sets, "alpha", member(11, 4, 'b'), at(8));
        assert!(sets["alpha"].due(at(10), 10, 5));
        // A window of 0 is due at once.
        assert!(sets["alpha"].due(at(0), 0, 5));
    }

    #[test]
    fn a_set_that_fills_is_due_before_its_window_ends() {
        let mut sets = BTreeMap::new();
        for (i, pr) in (1..=3).enumerate() {
            join(&mut sets, "alpha", member(i as u64 + 1, pr, 'a'), at(0));
        }
        assert!(!sets["alpha"].due(at(1), 10, 4));
        join(&mut sets, "alpha", member(4, 4, 'a'), at(1));
        assert!(sets["alpha"].due(at(1), 10, 4));
        // Sets are per repository.
        join(&mut sets, "beta", member(5, 1, 'a'), at(1));
        assert_eq!(sets["beta"].members.len(), 1);
        assert!(!sets["beta"].due(at(1), 10, 4));
    }

    #[test]
    fn a_member_whose_head_moves_leaves_and_its_new_ready_joins_as_a_new_member() {
        let mut sets = BTreeMap::new();
        join(&mut sets, "alpha", member(1, 3, 'a'), at(0));
        join(&mut sets, "alpha", member(2, 4, 'a'), at(1));
        assert_eq!(join(&mut sets, "alpha", member(5, 3, 'b'), at(2)), 2);
        let set = &sets["alpha"];
        assert_eq!(set.members, [member(2, 4, 'a'), member(5, 3, 'b')]);
        assert_eq!(set.opened, at(0).timestamp(), "the window keeps its start");
        // A new head that goes alone (small, or not a first review) leaves.
        assert_eq!(leave(&mut sets, "alpha", 4), [member(2, 4, 'a')]);
        assert_eq!(leave(&mut sets, "alpha", 3), [member(5, 3, 'b')]);
        assert!(sets.is_empty(), "an emptied set closes");
        assert!(leave(&mut sets, "alpha", 3).is_empty());
    }

    #[test]
    fn one_reviewer_allowed_for_every_member_takes_the_whole_set() {
        let c = [
            candidate(1, 1, &[Family::Gpt], &["r1", "r2", "r3"]),
            candidate(2, 2, &[Family::Kimi], &["r2", "r3"]),
        ];
        let load = |s: &Seat| usize::from(s.as_str() == "r2");
        assert_eq!(
            split(&c, load),
            [Part::Reviewer {
                to: seat("r3"),
                members: vec![0, 1]
            }]
        );
    }

    #[test]
    fn mixed_author_families_split_by_family_and_a_part_with_no_reviewer_goes_to_the_controller() {
        // r1 is claude, r2 gpt: a gpt member cannot go to r2, a claude member not to r1.
        let c = [
            candidate(1, 1, &[Family::Gpt], &["r1"]),
            candidate(2, 2, &[Family::Claude], &["r2"]),
            candidate(3, 3, &[Family::Gpt], &["r1"]),
            candidate(4, 4, &[Family::Kimi], &[]),
        ];
        let parts = split(&c, |_| 0);
        assert_eq!(
            parts,
            [
                Part::Reviewer {
                    to: seat("r1"),
                    members: vec![0, 2]
                },
                Part::Reviewer {
                    to: seat("r2"),
                    members: vec![1]
                },
                Part::NoReviewer { members: vec![3] },
            ]
        );
        let plans = plans(&c, &parts, |_| 0, 2);
        let set = review_set(&[&c[0].member, &c[2].member]).unwrap();
        assert_eq!(set.id, 1);
        assert_eq!(
            plans
                .iter()
                .map(|(m, p)| (m.pr, p.clone()))
                .collect::<Vec<_>>(),
            [
                (
                    1,
                    Plan::Review {
                        to: seat("r1"),
                        set: Some(set.clone())
                    }
                ),
                (
                    3,
                    Plan::Review {
                        to: seat("r1"),
                        set: Some(set)
                    }
                ),
                // A part of one carries no set: it is an ordinary request.
                (
                    2,
                    Plan::Review {
                        to: seat("r2"),
                        set: None
                    }
                ),
                (4, Plan::Handoff(ReadyReason::NoReviewer)),
            ]
        );
        // No member is planned to a reviewer it does not allow.
        for (m, p) in &plans {
            if let Plan::Review { to, .. } = p {
                let c = c.iter().find(|c| c.member.pr == m.pr).unwrap();
                assert!(c.seats.contains(to));
            }
        }
    }

    #[test]
    fn a_full_reviewer_hands_the_set_to_the_controller() {
        let c = [
            candidate(1, 1, &[Family::Gpt], &["r1"]),
            candidate(2, 2, &[Family::Gpt], &["r1"]),
        ];
        let parts = split(&c, |_| 2);
        let plans = plans(&c, &parts, |_| 2, 2);
        assert!(
            plans
                .iter()
                .all(|(_, p)| matches!(p, Plan::Handoff(ReadyReason::AtCapacity)))
        );
        assert_eq!(plans.len(), 2);
    }

    #[test]
    fn the_send_state_survives_a_restart_as_hub_json() {
        let c = [
            candidate(7, 1, &[Family::Gpt], &["r1"]),
            candidate(9, 2, &[Family::Gpt], &["r1"]),
        ];
        let sending = Sending {
            repo: "alpha".into(),
            left: plans(&c, &split(&c, |_| 0), |_| 0, 2),
        };
        let json = serde_json::to_string(&sending).unwrap();
        assert_eq!(serde_json::from_str::<Sending>(&json).unwrap(), sending);
        let mut sets = BTreeMap::new();
        join(&mut sets, "alpha", member(1, 1, 'a'), at(0));
        let json = serde_json::to_string(&sets).unwrap();
        assert_eq!(
            serde_json::from_str::<BTreeMap<String, Waiting>>(&json).unwrap(),
            sets
        );
    }
}
