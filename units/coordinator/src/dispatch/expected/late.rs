//! The one rule for expected work (#6093): it is late while its newest pass
//! is older than a period and the grace. No I/O and no history of slots.
use super::*;

/// A pass that counts, by the slot of its automatic tick.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct Pass {
    pub due: i64,
    pub started_at: String,
    pub ended_at: String,
    pub count: u64,
}

pub(super) struct Settings {
    pub first: i64,
    pub period: i64,
    pub grace: i64,
    /// Neither disabled nor paused.
    pub on: bool,
}

/// What one successful read found.
#[derive(Clone, Default)]
pub(super) struct Seen {
    pub newest: Option<Pass>,
    pub tick: Option<i64>,
    pub started: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct State {
    /// The producer that the passes are from: the source and its unit.
    source: String,
    pub newest: Option<Pass>,
    /// Any pass ever began, also one that failed.
    pub started: bool,
    /// As last decided. A read that fails leaves both.
    pub late: bool,
    pub tick_late: bool,
    off: bool,
    /// The end of the last pause.
    since: Option<i64>,
    /// The first of the reads that fail now.
    pub unread: Option<i64>,
    /// They have failed for longer than the grace.
    pub blind: bool,
    /// The alert that stands for this row. Rows of one schedule can share it.
    pub open: Option<alerts::Alert>,
}

#[derive(Debug, PartialEq)]
pub(super) enum Action {
    Open,
    Close,
}

impl Settings {
    /// When a pass, or a clock that starts, at `from` is no longer enough.
    fn end(&self, from: i64) -> i64 {
        from.saturating_add(self.period).saturating_add(self.grace)
    }
}

impl State {
    fn overdue(&self, newest: Option<i64>, now: i64, set: &Settings) -> bool {
        let from = newest
            .max(self.since)
            .unwrap_or(i64::MIN)
            .max(set.first.saturating_sub(set.period));
        set.on && now >= set.end(from)
    }

    /// The newest pass, unless only a pause keeps the row from being late.
    pub(super) fn current(&self, now: i64, set: &Settings) -> Option<&Pass> {
        self.newest.as_ref().filter(|p| now < set.end(p.due))
    }

    /// The passes of another producer are no evidence for this one.
    pub(super) fn from(mut self, source: &str) -> Self {
        if self.source != source {
            source.clone_into(&mut self.source);
            (self.newest, self.started) = (None, false);
        }
        self
    }
}

/// `Err`: the read failed. The caller names the alert of an `Open`.
pub(super) fn decide(
    mut s: State,
    read: Result<Seen, ()>,
    now: i64,
    set: &Settings,
) -> (State, Option<Action>) {
    if set.on && s.off {
        (s.since, s.unread) = (Some(now), None);
    }
    s.off = !set.on;
    if s.off {
        (s.late, s.tick_late) = (false, false);
    }
    let Ok(seen) = read else {
        if set.on {
            s.blind |= now - *s.unread.get_or_insert(now) > set.grace;
        }
        return (s, None);
    };
    (s.unread, s.blind) = (None, false);
    s.started |= seen.started;
    s.tick_late = s.overdue(seen.tick, now, set);
    let due = |p: &Option<Pass>| p.as_ref().map(|p| p.due);
    let newer = due(&seen.newest) > due(&s.newest);
    if newer {
        s.newest = seen.newest;
    }
    s.late = s.overdue(due(&s.newest), now, set);
    let action = if s.late && s.open.is_none() {
        Some(Action::Open)
    } else if newer && !s.late && s.open.take().is_some() {
        Some(Action::Close)
    } else {
        None
    };
    (s, action)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Slots at 0, 100, 200... with a grace of 10.
    #[test]
    fn one_alert_while_the_newest_pass_is_too_old() {
        const DENIED: Result<Option<i64>, ()> = Err(());
        let (none, at) = (Ok(None), |due| Ok(Some(due)));
        let (open, close) = (Some(Action::Open), Some(Action::Close));
        // Each step: now, on, the newest pass, then the action and whether
        // failing reads are reported.
        let table = [
            (
                "never started, then one pass",
                vec![
                    (9, true, none, None, false),
                    (10, true, none, open, false),
                    (400, true, none, None, false),
                    (401, true, at(400), close, false),
                    (509, true, at(400), None, false),
                    (510, true, at(400), Some(Action::Open), false),
                ],
            ),
            (
                "a miss that is over is not reported",
                vec![
                    (5, true, at(0), None, false),
                    (305, true, at(300), None, false),
                ],
            ),
            (
                "a newer pass that is itself too old closes nothing",
                vec![
                    (110, true, none, Some(Action::Open), false),
                    (350, true, at(200), None, false),
                    (351, true, at(300), Some(Action::Close), false),
                ],
            ),
            (
                "a pause restarts the clock and closes nothing",
                vec![
                    (5, true, at(0), None, false),
                    (50, false, at(0), None, false),
                    (500, false, at(0), None, false),
                    (550, true, at(0), None, false),
                    (659, true, at(0), None, false),
                    (660, true, at(0), Some(Action::Open), false),
                    (670, false, at(0), None, false),
                    (680, true, at(0), None, false),
                    (701, true, at(700), Some(Action::Close), false),
                ],
            ),
            (
                "a failed read decides nothing and is reported after the grace",
                vec![
                    (5, true, at(0), None, false),
                    (109, true, DENIED, None, false),
                    (119, true, DENIED, None, false),
                    (120, true, DENIED, None, true),
                    (121, true, at(0), Some(Action::Open), false),
                    (122, true, DENIED, None, false),
                    (133, true, DENIED, None, true),
                    (134, true, at(100), Some(Action::Close), false),
                ],
            ),
            (
                "a pause does not count towards failing reads",
                vec![
                    (5, true, DENIED, None, false),
                    (8, false, DENIED, None, false),
                    (60, true, DENIED, None, false),
                    (70, true, DENIED, None, false),
                    (71, true, DENIED, None, true),
                ],
            ),
        ];
        for (name, steps) in table {
            let mut state = State::default();
            for (now, on, newest, action, blind) in steps {
                let set = Settings {
                    first: 0,
                    period: 100,
                    grace: 10,
                    on,
                };
                let seen = newest.map(|due| Seen {
                    newest: due.map(|due| Pass {
                        due,
                        started_at: String::new(),
                        ended_at: String::new(),
                        count: 0,
                    }),
                    ..Seen::default()
                });
                let (next, did) = decide(state, seen, now, &set);
                assert_eq!((&did, next.blind), (&action, blind), "{name} at {now}");
                state = next;
                if did == Some(Action::Open) {
                    state.open = Some(alerts::Alert::Pause);
                }
            }
        }
    }
}
