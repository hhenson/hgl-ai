//! One `wait.v1` record for each open task the coordinator holds.

pub(crate) mod due;

use anyhow::Result;
use chrono::{Duration, SubsecRound};
use hgl_ai_kit::{
    Hub, HubError, Time,
    wait::{self, Debtor, Item, Limits, Then, Wait},
};

use crate::{
    For,
    again::{Retry, RetryKind},
    dispatch::{DeadEnd, Reading, Row},
    redact::single_line,
    waits_for::{self, Entry, Waiting},
};

const UNIT: &str = "coordinator";
const MAX_SAYS: usize = 400;

/// External coordinator lists read alongside a task's row.
#[derive(Clone, Debug, Default)]
pub(crate) struct Lists {
    pub retry: Option<Retry>,
    pub declared: Option<Waiting>,
    /// An implementor is bound, so the change is its own whoever wrote it.
    pub implementor: bool,
}

fn unit(name: &str, host: Option<String>) -> Debtor {
    let host = host.filter(|h| !h.is_empty() && h.chars().count() <= 64);
    Debtor::Unit {
        name: name.to_owned(),
        host,
    }
}

fn bounded(text: &str, fallback: &str) -> String {
    let line = single_line(text, MAX_SAYS);
    if line.is_empty() {
        fallback.to_owned()
    } else {
        line
    }
}

/// Pure derivation of the single `wait.v1` record for a task, or `None` when
/// the task has ended. The first match wins:
/// 1. an entry in a retry list (`until` is its `at`, `Then::Retry` unless a fault alarmed);
/// 2. an open land step (owed by `lander`, `Then::Retry`);
/// 3. `awaits` or `awaits_timeline` (`state`, `Then::Retry`);
/// 4. an open question (`Owner`, `Then::Alarm`);
/// 5. a merged PR that the lander has no record of (`landing-record`, `lander`, `Then::Alarm`);
/// 6. a repository that the settings only follow (`followed`, `Owner`, `Then::Alarm`);
/// 7. the `parked` word (`room`, `allowance`, `family` are `Then::Retry`; the rest `Then::Alarm`);
/// 8. an order sent and not answered (that seat, `Then::Alarm`);
/// 9. an escalation with no one controller to take it (`controller-seat`, `Operator`, `Then::Alarm`);
/// 10. a land step that only a new head or a person moves on (`new-head`, the author, `Then::Alarm`);
/// 11. an escalation (`escalate`, the controller, `Then::Alarm`);
/// 12. a parked review/sendback order (`room`, `allowance`, `Then::Retry`);
/// 13. a refused land step waiting for `main` to move (`lander`, `Then::Retry`);
/// 14. a `doc.coordinator.waiting` document (`on: "declared"`, `Then::Alarm`);
/// 15. else `on: "unnamed"` (`Then::Alarm`).
///
/// `Then::Retry` waits outside retry lists set `until = now + look`.
/// `Then::Alarm` waits set `until = limits.until(on, now)`, but for `controller-seat`,
/// which is due after `limits.grace`.
/// `way` is the command of the README's "Ways out", where that has one.
pub(crate) fn of(
    row: &Row,
    lists: &Lists,
    limits: &Limits,
    look: Duration,
    now: Time,
) -> Option<Wait> {
    if row.work.ended {
        return None;
    }
    let item = Item::Task {
        repo: row.task.repo.clone(),
        issue: row.task.issue,
    };
    if let Some(retry) = lists.retry.as_ref().filter(|r| r.at.trunc_subsecs(0) > now) {
        let (on, owed_by, default_says, then) = match retry.kind {
            RetryKind::Land => {
                let default_says = if retry.not_run {
                    "The gate was not run; retrying the land ask."
                } else if retry.unanswered {
                    "No answer from the lander; retrying the land ask."
                } else if retry.failing {
                    "The lander could not take the land ask; retrying."
                } else {
                    "Retrying the land ask."
                };
                ("landing", unit("lander", None), default_says, Then::Retry)
            }
            RetryKind::Step => {
                let owed = if retry.unanswered || retry.host.is_some() {
                    unit("bridge", retry.host.clone())
                } else {
                    unit(UNIT, None)
                };
                ("step", owed, "Retrying an open step.", Then::Retry)
            }
            RetryKind::Bind if retry.fault => (
                "fault",
                Debtor::Operator,
                "A route of the task failed.",
                if retry.alarm {
                    Then::Alarm
                } else {
                    Then::Retry
                },
            ),
            RetryKind::Bind => {
                let (owed, default_says) = if retry.unread {
                    (
                        Debtor::Operator,
                        "A seat document of the task cannot be read.",
                    )
                } else {
                    (
                        unit("bridge", retry.host.clone()),
                        "Retrying an unanswered bind.",
                    )
                };
                ("bind", owed, default_says, Then::Retry)
            }
            RetryKind::Run => (
                "run",
                unit(UNIT, None),
                "Retrying a worker build, test run, or turn that was not run.",
                Then::Retry,
            ),
        };
        let says = retry
            .reason
            .as_deref()
            .map(|r| bounded(r, default_says))
            .unwrap_or_else(|| default_says.to_owned());
        return Some(Wait {
            item,
            on: on.into(),
            says,
            owed_by,
            since: retry.since,
            until: retry.at,
            then,
            tries: 0,
            way: None,
        });
    }

    let look = look.max(Duration::seconds(1));
    let retry_look = |on: &str, says: String, owed_by: Debtor| Wait {
        item: item.clone(),
        on: on.into(),
        says: bounded(&says, "Waiting."),
        owed_by,
        since: now,
        until: now + look,
        then: Then::Retry,
        tries: 0,
        way: None,
    };
    let alarm = |on: &str, says: String, owed_by: Debtor| Wait {
        item: item.clone(),
        on: on.into(),
        says: bounded(&says, "Waiting."),
        owed_by,
        since: now,
        until: limits.until(on, now),
        then: Then::Alarm,
        tries: 0,
        way: None,
    };

    if let Some(pr) = row.open_land() {
        return Some(retry_look(
            "landing",
            format!("Waiting for the lander on PR #{pr}."),
            unit("lander", None),
        ));
    }

    if let Some(through) = row.awaits {
        return Some(retry_look(
            "state-document",
            format!("Waiting for state to fold the task document through EVT {through}."),
            unit("state", None),
        ));
    }
    if let Some(through) = row.awaits_timeline() {
        return Some(retry_look(
            "state-document",
            format!("Waiting for state to fold the task timeline through EVT {through}."),
            unit("state", None),
        ));
    }

    if !row.questions.is_empty() {
        return Some(alarm(
            "owner-question",
            format!("The task {}.", crate::question::waits(&row.questions)),
            Debtor::Owner,
        ));
    }

    let step = |word: &str| {
        let task = &row.task;
        format!(
            "hgl-ai coordinator override step {}#{} {word} --reason TEXT",
            task.repo, task.issue
        )
    };

    if let Some(pr) = row.unrecorded_merge() {
        return Some(Wait {
            way: Some(step("closed")),
            ..alarm(
                "landing-record",
                format!(
                    "PR #{pr} merged and the lander has no record of it. \
                     If none comes, close the issue and then the task."
                ),
                unit("lander", None),
            )
        });
    }

    if row.followed() {
        return Some(alarm(
            "followed",
            format!(
                "The landing settings only follow {}: nothing starts or lands there \
                 until they serve it.",
                row.task.repo
            ),
            Debtor::Owner,
        ));
    }

    if let Some(word) = row.parked {
        let (on, owed_by, says, retries) = match word {
            For::Room => (
                "room",
                unit(UNIT, None),
                if row.repo_full {
                    "Waiting for room under the repository pull request limit."
                } else {
                    "Waiting for a task slot to come free."
                },
                true,
            ),
            For::Allowance => (
                "allowance",
                unit(UNIT, None),
                "Waiting for an account allowance to reset.",
                true,
            ),
            For::Hold => (
                "hold",
                Debtor::Operator,
                "Parked under a dispatch hold.",
                false,
            ),
            For::Pause => (
                "pause",
                Debtor::Operator,
                "Parked while fleet dispatch is paused.",
                false,
            ),
            For::Family => (
                "family",
                Debtor::Operator,
                "Waiting for an independent review family account.",
                true,
            ),
            For::Owner => (
                "owner",
                Debtor::Owner,
                "Parked until the owner resolves a configuration or account block.",
                false,
            ),
        };
        return Some(if retries {
            retry_look(on, says.into(), owed_by)
        } else {
            alarm(on, says.into(), owed_by)
        });
    }

    if let Some((on, says, seat)) = row.unanswered_order() {
        return Some(alarm(on, says, Debtor::Seat(seat)));
    }

    let escalated = row.escalated();
    if escalated.is_none() && row.unheard_escalation() {
        return Some(Wait {
            until: now + limits.grace.max(Duration::seconds(1)),
            way: Some("hgl-ai rules set seat JSON --reason TEXT".into()),
            ..alarm(
                "controller-seat",
                "An escalation reaches nobody: the rules do not name exactly one controller seat."
                    .into(),
                Debtor::Operator,
            )
        });
    }

    // The controller was told once. What gets past it is the command or a new head.
    if let Some((pr, head, end)) = row.land_dead_end() {
        let (says, way) = match end {
            DeadEnd::Dropped => (
                format!("The operator dropped this head of PR #{pr}: it waits for a new one."),
                format!(
                    "hgl-ai land override merge {}#{pr} {head} --reason TEXT",
                    row.task.repo
                ),
            ),
            DeadEnd::NotRun => (
                format!(
                    "The gate of PR #{pr} was not run and no try is left: it waits for a new head."
                ),
                step("land"),
            ),
        };
        return Some(Wait {
            way: Some(way),
            ..alarm(
                "new-head",
                says,
                Debtor::Seat(if lists.implementor {
                    row.task.worker("impl").seat()
                } else {
                    row.author(&head)
                }),
            )
        });
    }

    if let Some((says, seat)) = escalated {
        return Some(alarm("escalate", says, Debtor::Seat(seat)));
    }

    if let Some((on, says)) = row.parked_order() {
        return Some(retry_look(on, says, unit(UNIT, None)));
    }

    if let Some((pr, renewable)) = row.main_wait() {
        return Some(Wait {
            way: renewable.then(|| step("land")),
            ..retry_look(
                "main",
                format!("Waiting for main to move before retrying PR #{pr}."),
                unit("lander", None),
            )
        });
    }

    if let Some(declared) = &lists.declared {
        let entries = declared.entries();
        let owed_by = if entries.iter().any(|e| matches!(e, Entry::Operator(_))) {
            Debtor::Operator
        } else if entries.iter().any(|e| matches!(e, Entry::Thread(_))) {
            Debtor::Owner
        } else {
            unit(UNIT, None)
        };
        return Some(alarm("declared", declared.shown(), owed_by));
    }

    Some(alarm(
        "unnamed",
        "Open task with no named wait.".into(),
        unit(UNIT, None),
    ))
}

/// Write or clear `doc.coordinator.wait.task.<task>` for `row`.
pub(crate) async fn sync(hub: &dyn Hub, reading: &Reading, row: &Row) -> Result<()> {
    let now = hub.clock().now();
    if row.work.ended {
        if reading.wait_cleared(&row.task) {
            return Ok(());
        }
        let item = Item::Task {
            repo: row.task.repo.clone(),
            issue: row.task.issue,
        };
        clear_retry(hub, &item).await?;
        reading.mark_wait_cleared(&row.task);
        return Ok(());
    }
    reading.unmark_wait_cleared(&row.task);
    let limits = match reading.rules_for_wait(hub).await {
        Some(rules) => Limits::of(&rules.doc.value),
        None => Limits::default(),
    };
    let retry = reading.retry_for(hub, &row.task, now).await?;
    let look = Duration::seconds(reading.wait_look_seconds() as i64);
    let mut lists = Lists {
        retry,
        ..Lists::default()
    };
    let mut wait = of(row, &lists, &limits, look, now);
    // `declared` is right before `unnamed`, so only read
    // `doc.coordinator.waiting.<task>` when earlier branches did not match.
    if wait.as_ref().is_some_and(|w| w.on == "unnamed") {
        lists.declared = match waits_for::of(hub, &row.task).await? {
            Some(Ok(waiting)) => Some(waiting),
            Some(Err(_)) | None => None,
        };
        if lists.declared.is_some() {
            wait = of(row, &lists, &limits, look, now);
        }
    }
    // Only the debtor of `new-head` rests on who is bound now.
    if wait.as_ref().is_some_and(|w| w.on == "new-head") && row.implementor_bound(hub).await? {
        lists.implementor = true;
        wait = of(row, &lists, &limits, look, now);
    }
    match wait {
        Some(wait) => put_retry(hub, &wait).await,
        None => {
            let item = Item::Task {
                repo: row.task.repo.clone(),
                issue: row.task.issue,
            };
            clear_retry(hub, &item).await
        }
    }
}

async fn put_retry(hub: &dyn Hub, wait: &Wait) -> Result<()> {
    loop {
        match wait::put(hub, UNIT, wait).await {
            Ok(()) => return Ok(()),
            Err(HubError::Conflict { .. }) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

async fn clear_retry(hub: &dyn Hub, item: &Item) -> Result<()> {
    loop {
        match wait::clear(hub, UNIT, item).await {
            Ok(()) => return Ok(()),
            Err(HubError::Conflict { .. }) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Task;
    use chrono::Duration;
    use hgl_ai_kit::{Clock, ScriptedClock, Seat};
    use serde_json::json;

    fn task() -> Task {
        Task {
            repo: "demo".into(),
            issue: 12,
        }
    }

    fn now() -> Time {
        ScriptedClock::at_epoch().now()
    }

    fn look() -> Duration {
        Duration::seconds(crate::Tuning::default().wait_look_seconds as i64)
    }

    #[test]
    fn ended_task_has_no_wait_record() {
        let mut row = Row::new(&task());
        row.work.ended = true;
        row.awaits = Some(5);
        assert_eq!(
            of(&row, &Lists::default(), &Limits::default(), look(), now()),
            None
        );
    }

    #[test]
    fn unnamed_when_nothing_matches() {
        let row = Row::new(&task());
        let limits = Limits::default();
        let t = now();
        let wait = of(&row, &Lists::default(), &limits, look(), t).unwrap();
        assert_eq!(wait.on, "unnamed");
        assert_eq!(wait.then, Then::Alarm);
        assert_eq!(wait.until, limits.until("unnamed", t));
        assert_eq!(
            wait.owed_by,
            Debtor::Unit {
                name: "coordinator".into(),
                host: None
            }
        );
    }

    #[test]
    fn priority_order_matches_specification() {
        let t = now();
        let l = look();
        let limits = Limits::default();
        let mut row = Row::new(&task());

        // declared waiting doc
        let declared = Waiting {
            task: task(),
            since: "20261218T000000Z".into(),
            waits_for: vec![json!({"operator": "sign in"})],
            said: json!({"sender": "worker", "role": "impl"}),
        };
        let mut lists = Lists {
            retry: None,
            declared: Some(declared),
            ..Lists::default()
        };
        let w = of(&row, &lists, &limits, l, t).unwrap();
        assert_eq!(w.on, "declared");
        assert_eq!(w.owed_by, Debtor::Operator);
        assert_eq!(w.then, Then::Alarm);

        // parked beats declared; room is Retry with until = now + look
        row.parked = Some(For::Room);
        let w = of(&row, &lists, &limits, l, t).unwrap();
        assert_eq!(w.on, "room");
        assert_eq!(w.then, Then::Retry);
        assert_eq!(w.until, t + l);

        // open question beats parked
        row.questions.push(crate::question::Question {
            id: "q-0123abcd".into(),
            text: false,
        });
        let w = of(&row, &lists, &limits, l, t).unwrap();
        assert_eq!(w.on, "owner-question");
        assert_eq!(w.owed_by, Debtor::Owner);
        assert_eq!(w.then, Then::Alarm);

        // awaits beats open question; state-document is Retry with until = now + look
        row.awaits = Some(42);
        let w = of(&row, &lists, &limits, l, t).unwrap();
        assert_eq!(w.on, "state-document");
        assert_eq!(
            w.owed_by,
            Debtor::Unit {
                name: "state".into(),
                host: None
            }
        );
        assert_eq!(w.then, Then::Retry);
        assert_eq!(w.until, t + l);

        // retry list beats everything else
        let retry_at = t + Duration::seconds(120);
        lists.retry = Some(Retry {
            kind: RetryKind::Bind,
            since: t - Duration::seconds(30),
            at: retry_at,
            reason: Some("bridge silent".into()),
            host: Some("host-a".into()),
            unread: false,
            fault: false,
            alarm: false,
            not_run: false,
            unanswered: true,
            failing: false,
        });
        let w = of(&row, &lists, &limits, l, t).unwrap();
        assert_eq!(w.on, "bind");
        assert_eq!(w.then, Then::Retry);
        assert_eq!(w.until, retry_at);
        assert_eq!(w.since, t - Duration::seconds(30));
        assert_eq!(
            w.owed_by,
            Debtor::Unit {
                name: "bridge".into(),
                host: Some("host-a".into())
            }
        );
    }

    #[test]
    fn past_retry_entry_falls_through_to_alarm() {
        let t = now();
        let limits = Limits::default();
        let mut row = Row::new(&task());
        row.parked = Some(For::Hold);
        let lists = Lists {
            retry: Some(Retry {
                kind: RetryKind::Land,
                since: t - Duration::seconds(60),
                at: t,
                reason: None,
                host: None,
                unread: false,
                fault: false,
                alarm: false,
                not_run: false,
                unanswered: true,
                failing: false,
            }),
            ..Lists::default()
        };
        let w = of(&row, &lists, &limits, look(), t).unwrap();
        assert_eq!(w.on, "hold");
        assert_eq!(w.owed_by, Debtor::Operator);
        assert_eq!(w.then, Then::Alarm);
        assert!(w.until > t);
    }

    #[test]
    fn declared_debtor_follows_entry_kinds() {
        let t = now();
        let limits = Limits::default();
        let row = Row::new(&task());
        for (entries, want) in [
            (
                vec![json!({"issue": {"repo": "demo", "issue": 1}})],
                Debtor::Unit {
                    name: "coordinator".into(),
                    host: None,
                },
            ),
            (vec![json!({"thread": "q-0123abcd"})], Debtor::Owner),
            (
                vec![json!({"thread": "q-0123abcd"}), json!({"operator": "fix"})],
                Debtor::Operator,
            ),
        ] {
            let lists = Lists {
                retry: None,
                declared: Some(Waiting {
                    task: task(),
                    since: "20261218T000000Z".into(),
                    waits_for: entries,
                    said: json!({"sender": "worker"}),
                }),
                ..Lists::default()
            };
            let w = of(&row, &lists, &limits, look(), t).unwrap();
            assert_eq!(w.on, "declared");
            assert_eq!(w.owed_by, want);
        }
    }

    #[test]
    fn all_parked_words_map_to_valid_wait_records() {
        let t = now();
        let l = look();
        let limits = Limits::default();
        for (word, want_then) in [
            (For::Room, Then::Retry),
            (For::Allowance, Then::Retry),
            (For::Family, Then::Retry),
            (For::Hold, Then::Alarm),
            (For::Pause, Then::Alarm),
            (For::Owner, Then::Alarm),
        ] {
            let mut row = Row::new(&task());
            row.parked = Some(word);
            let w = of(&row, &Lists::default(), &limits, l, t).unwrap();
            assert_eq!(w.then, want_then, "{word:?}");
            if want_then == Then::Retry {
                assert_eq!(w.until, t + l, "{word:?}");
            } else {
                assert_eq!(w.until, limits.until(&w.on, t), "{word:?}");
            }
            let value = serde_json::to_value(&w).unwrap();
            hgl_ai_kit::contract::read::<Wait>(&value).unwrap();
        }
    }

    #[test]
    fn main_wait_is_retry_with_look_deadline() {
        let t = now();
        let l = Duration::seconds(90);
        let limits = Limits::default();
        let head = "a".repeat(40);
        let main = "b".repeat(40);
        let mut raw = serde_json::to_value(Row::new(&task())).unwrap();
        raw["review"]["step"] = json!({
            "task": {"repo": "demo", "issue": 12},
            "trigger": 1,
            "head": head,
            "pr": 40,
            "choice": {"Err": "waiting"}
        });
        raw["review"]["pull"] = json!({
            "number": 40,
            "closed": false,
            "seen": [],
            "timeline": {
                "1": {
                    "head": head,
                    "issue": 12,
                    "change": {"Open": {"compared": true, "push": null}}
                }
            },
            "files": {},
            "risk_high": false
        });
        raw["routing"]["land"] = json!({
            "id": "land-1", "trigger": 1, "visit": 1, "pr": 40, "head": head,
            "revision": 1, "reason": "ok", "supersedes": null, "request": "req-1",
            "entry": null, "prior": null, "denied_at": 0, "wrote": [],
            "status": [0, null],
            "state": {"Refused": {
                "repo": "demo", "pr": 40, "issue": 12, "head": head, "seq": 5,
                "request": "req-1", "failure": "blocked", "kind": "WAIT",
                "retry": false, "main": main, "line": "main must move", "ids": []
            }}
        });
        let row: Row = serde_json::from_value(raw).unwrap();
        let w = of(&row, &Lists::default(), &limits, l, t).unwrap();
        assert_eq!(w.on, "main");
        assert_eq!(w.then, Then::Retry);
        assert_eq!(w.until, t + l);
        assert_eq!(
            w.owed_by,
            Debtor::Unit {
                name: "lander".into(),
                host: None,
            }
        );
        let value = serde_json::to_value(&w).unwrap();
        hgl_ai_kit::contract::read::<Wait>(&value).unwrap();
    }

    /// Each dead end, as the row has it, with the debtor and the way past it.
    #[test]
    fn each_dead_end_names_its_debtor_and_its_way() {
        let t = now();
        let limits = Limits::default();
        let head = "a".repeat(40);
        let pull = json!({
            "number": 40, "closed": false, "seen": [],
            "timeline": {"1": {"head": head, "issue": 12,
                "change": {"Open": {"compared": true, "push": null}}}},
            "files": {}, "risk_high": false
        });
        let land = |state: serde_json::Value, unrun: serde_json::Value| {
            json!({
                "id": "land-1", "trigger": 1, "visit": 1, "pr": 40, "head": head,
                "revision": 1, "reason": "ok", "supersedes": null, "request": "req-1",
                "entry": null, "prior": null, "denied_at": 0, "wrote": [],
                "status": [0, null], "state": state, "unrun": unrun
            })
        };
        let refused = |failure: &str, kind: &str| {
            json!({"Refused": {
                "repo": "demo", "pr": 40, "issue": 12, "head": head, "seq": 5,
                "request": "req-1", "failure": failure, "kind": kind, "retry": false,
                "main": "b".repeat(40), "line": "no", "ids": []
            }})
        };
        let escalation = |recipient: serde_json::Value| {
            json!({
                "id": "ord-1", "trigger": 1, "visit": 1, "revision": 1, "supersedes": null,
                "bind": false, "sent": true,
                "intent": {
                    "pr": 40, "head": head, "action": "escalate", "rule": null,
                    "recipient": recipient, "reason": "no reviewer", "waits": null,
                    "reviewer": null, "stamp": null, "answered": null
                }
            })
        };
        let lander = || unit("lander", None);
        let author = || {
            Debtor::Seat(Seat::Worker {
                role: "impl".into(),
                repo: "demo".into(),
                issue: 12,
            })
        };
        let control = json!({"kind": "control", "name": "controller"});
        let step =
            |word: &str| format!("hgl-ai coordinator override step demo#12 {word} --reason TEXT");
        let merge = format!("hgl-ai land override merge demo#40 {head} --reason TEXT");
        let day = |on: &str| limits.until(on, t);
        let none = json!({});
        let stood = json!({"done": 3, "told": true});
        let known = json!({"done": 3, "known": true});
        let again = json!({"done": 3, "known": true, "due": t + Duration::seconds(60)});

        // What the row has, then `on`, the debtor, `until`, `then` and the way.
        #[rustfmt::skip]
        let cases = [
            ("nobody hears", json!({"routing": {"review": escalation(json!(null))}}),
                "controller-seat", Debtor::Operator, t + limits.grace, Then::Alarm,
                Some("hgl-ai rules set seat JSON --reason TEXT".to_owned())),
            ("the controller hears", json!({"routing": {"review": escalation(control.clone())}}),
                "escalate", Debtor::Seat(Seat::Control { name: "controller".into() }),
                day("escalate"), Then::Alarm, None),
            ("an alert to nobody", json!({"routing": {"alert": escalation(json!(null))}}),
                "controller-seat", Debtor::Operator, t + limits.grace, Then::Alarm,
                Some("hgl-ai rules set seat JSON --reason TEXT".to_owned())),
            ("dropped", json!({"routing": {"land": land(json!("Dropped"), none.clone())}}),
                "new-head", author(), day("new-head"), Then::Alarm, Some(merge)),
            ("told by this step",
                json!({"routing": {"land": land(refused("build_not_run", "WAIT"), stood.clone()),
                    "alert": escalation(control.clone())}}),
                "new-head", author(), day("new-head"), Then::Alarm, Some(step("land"))),
            ("told to nobody",
                json!({"routing": {"land": land(refused("build_not_run", "BLOCKED"), stood),
                    "alert": escalation(json!(null))}}),
                "controller-seat", Debtor::Operator, t + limits.grace, Then::Alarm,
                Some("hgl-ai rules set seat JSON --reason TEXT".to_owned())),
            ("told once", json!({"routing": {"land": land(refused("build_not_run", "BLOCKED"), known)}}),
                "new-head", author(), day("new-head"), Then::Alarm, Some(step("land"))),
            ("one more try is due",
                json!({"routing": {"land": land(refused("build_not_run", "BLOCKED"), again)}}),
                "unnamed", unit(UNIT, None), day("unnamed"), Then::Alarm, None),
            ("stacked", json!({"routing": {"land": land(refused("stacked", "BLOCKED"), none.clone())}}),
                "main", lander(), t + look(), Then::Retry, Some(step("land"))),
            ("WAIT", json!({"routing": {"land": land(refused("blocked", "WAIT"), none.clone())}}),
                "main", lander(), t + look(), Then::Retry, Some(step("land"))),
            ("BEHIND", json!({"routing": {"land": land(refused("blocked", "BEHIND"), none)}}),
                "main", lander(), t + look(), Then::Retry, Some(step("land"))),
            ("merged", json!({"review": {"pull": {"closed": true, "merged": head}}}),
                "landing-record", lander(), day("landing-record"), Then::Alarm,
                Some(step("closed"))),
            ("followed", json!({"followed": true, "parked": "room"}),
                "followed", Debtor::Owner, day("followed"), Then::Alarm, None),
        ];
        for (case, has, on, owed_by, until, then, way) in cases {
            let mut raw = serde_json::to_value(Row::new(&task())).unwrap();
            raw["review"]["step"] = json!({
                "task": {"repo": "demo", "issue": 12}, "trigger": 1, "head": head,
                "pr": 40, "choice": {"Err": "waiting"}
            });
            raw["review"]["pull"] = pull.clone();
            over(&mut raw, has);
            let row: Row = serde_json::from_value(raw).unwrap();
            let w = of(&row, &Lists::default(), &limits, look(), t).unwrap();
            assert_eq!(
                (w.on.as_str(), &w.owed_by, w.until, w.then, &w.way),
                (on, &owed_by, until, then, &way),
                "{case}"
            );
            assert!(w.until > t, "{case}");
            let value = serde_json::to_value(&w).unwrap();
            hgl_ai_kit::contract::read::<Wait>(&value).unwrap();
        }
    }

    /// Put `part` over `whole`, field by field.
    fn over(whole: &mut serde_json::Value, part: serde_json::Value) {
        match (whole, part) {
            (serde_json::Value::Object(whole), serde_json::Value::Object(part)) => {
                for (key, value) in part {
                    over(whole.entry(key).or_insert(serde_json::Value::Null), value);
                }
            }
            (whole, part) => *whole = part,
        }
    }

    #[test]
    fn parked_sendback_and_review_orders_format_distinct_says() {
        let t = now();
        let l = Duration::seconds(90);
        let limits = Limits::default();
        let head = "a".repeat(40);

        let make_row = |slot: &str, pr: u64, rule: &str, waits: &str| {
            let mut raw = serde_json::to_value(Row::new(&task())).unwrap();
            if pr > 0 {
                raw["review"]["step"] = json!({
                    "task": {"repo": "demo", "issue": 12},
                    "trigger": 1,
                    "head": head,
                    "pr": pr,
                    "choice": {"Err": "waiting"}
                });
                raw["review"]["pull"] = json!({
                    "number": pr,
                    "closed": false,
                    "seen": [],
                    "timeline": {
                        "1": {
                            "head": head,
                            "issue": 12,
                            "change": {"Open": {"compared": true, "push": null}}
                        }
                    },
                    "files": {},
                    "risk_high": false
                });
            }
            if rule == "pin-ready-blocked" {
                raw["routing"]["pin"] = json!({
                    "at": {"seq": 1},
                    "head": head,
                    "text": "blocked",
                    "branch": "pin/demo",
                    "turn": "20261220T090000Z-pin",
                    "binding": 1,
                    "host": "host-a"
                });
            }
            raw["routing"][slot] = json!({
                "id": "ord-1",
                "trigger": 1,
                "visit": 1,
                "revision": 1,
                "supersedes": null,
                "bind": false,
                "sent": true,
                "intent": {
                    "pr": pr,
                    "head": head,
                    "action": "park",
                    "rule": rule,
                    "recipient": null,
                    "reason": "no room",
                    "waits": waits,
                    "reviewer": null,
                    "stamp": null,
                    "answered": null
                }
            });
            serde_json::from_value::<Row>(raw).unwrap()
        };

        // Pin-update sendback parked before a PR exists (pr == 0).
        let pin_room = make_row("sendback", 0, "pin-ready-blocked", "room");
        let w = of(&pin_room, &Lists::default(), &limits, l, t).unwrap();
        assert_eq!(w.on, "room");
        assert_eq!(w.then, Then::Retry);
        assert_eq!(w.until, t + l);
        assert_eq!(w.says, "Waiting for a slot for the author.");

        // Pin-update sendback parked with a PR on allowance.
        let pin_allowance = make_row("sendback", 40, "pin-ready-blocked", "allowance");
        let w = of(&pin_allowance, &Lists::default(), &limits, l, t).unwrap();
        assert_eq!(w.on, "allowance");
        assert_eq!(w.then, Then::Retry);
        assert_eq!(
            w.says,
            "Waiting for an account allowance for the author on PR #40."
        );

        // Review parked on room.
        let rev_room = make_row("review", 40, "ready-review", "room");
        let w = of(&rev_room, &Lists::default(), &limits, l, t).unwrap();
        assert_eq!(w.on, "room");
        assert_eq!(w.then, Then::Retry);
        assert_eq!(w.says, "Waiting for a slot to review PR #40.");
    }

    #[test]
    fn seat_debtor_serializes_cleanly() {
        let seat = Seat::Worker {
            role: "review".into(),
            repo: "demo".into(),
            issue: 12,
        };
        let wait = Wait {
            item: Item::Task {
                repo: "demo".into(),
                issue: 12,
            },
            on: "review".into(),
            says: "Waiting for review of PR #40.".into(),
            owed_by: Debtor::Seat(seat),
            since: now(),
            until: now() + Duration::hours(1),
            then: Then::Alarm,
            tries: 0,
            way: None,
        };
        let value = serde_json::to_value(&wait).unwrap();
        hgl_ai_kit::contract::read::<Wait>(&value).unwrap();
    }

    #[test]
    fn route_fault_wait_is_operator_owned_and_switches_to_alarm() {
        let t = now();
        let limits = Limits::default();
        let row = Row::new(&task());
        for (alarm, want) in [(false, Then::Retry), (true, Then::Alarm)] {
            let lists = Lists {
                retry: Some(Retry {
                    kind: RetryKind::Bind,
                    since: t - Duration::seconds(60),
                    at: t + Duration::seconds(300),
                    reason: Some("land reply id mismatch\nextra line".into()),
                    host: None,
                    unread: false,
                    fault: true,
                    alarm,
                    not_run: false,
                    unanswered: false,
                    failing: false,
                }),
                ..Lists::default()
            };
            let w = of(&row, &lists, &limits, look(), t).unwrap();
            assert_eq!(w.on, "fault");
            assert_eq!(w.owed_by, Debtor::Operator);
            assert_eq!(w.then, want);
            assert_eq!(w.since, t - Duration::seconds(60));
            assert_eq!(w.until, t + Duration::seconds(300));
            assert!(!w.says.contains('\n'));
            assert!(w.says.contains("land reply id mismatch"));
            let value = serde_json::to_value(&w).unwrap();
            hgl_ai_kit::contract::read::<Wait>(&value).unwrap();
        }
    }
}
