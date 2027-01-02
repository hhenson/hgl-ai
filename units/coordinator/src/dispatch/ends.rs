//! One look at what waits, for all that ended since the last look (#8273). A group of
//! changes lands at once, and each of its items is an event here. Each is folded as it
//! comes. What they free is offered by the last of them.
//!
//! What is owed is kept in memory alone: a fresh process begins with the regular round
//! (`expected.rs`), which looks at every open task.
use super::*;
use hgl_ai_kit::EventStep;

/// The look comes this many places of EVT after the first end at the latest, also while
/// more ends wait.
const GROUP: u64 = 100;

/// What can end a task.
const KINDS: [&str; 3] = ["evt.forge.issue", "evt.forge.pr", "evt.lander.landed"];

fn ends(m: &Message) -> bool {
    match m.env.kind.as_str() {
        "evt.forge.issue" => m.body["kind"] == "issue-closed",
        "evt.forge.pr" => matches!(
            m.body["kind"].as_str(),
            Some("pull-request-closed" | "pull-request-merged")
        ),
        _ => true,
    }
}

/// Whose reviews an event has routed. Only the regular round, and what can change any
/// review, look at each of them.
#[derive(Clone, Default)]
pub(super) struct Look {
    all: bool,
    /// Those that wait for a place, which an end or a rule can give.
    pub(super) waiting: bool,
    /// Those too that a hold can keep from an account, whatever else they wait for.
    holds: bool,
    /// Those parked by the pause, a hold or a limit of zero, which a rule alone ends.
    rules: bool,
    /// Each of these repositories.
    repos: BTreeSet<String>,
    /// What the event touches, for the comparison with the waiters index.
    keys: BTreeSet<super::touch::Key>,
}

impl Look {
    pub(super) fn all() -> Self {
        Self {
            all: true,
            keys: [super::touch::Key::any_rule()].into(),
            ..Self::default()
        }
    }

    pub(super) fn waiting() -> Self {
        Self {
            waiting: true,
            keys: [super::touch::Key::Hand].into(),
            ..Self::default()
        }
    }

    pub(super) fn repo(repo: &str) -> Self {
        Self {
            repos: [repo.to_owned()].into(),
            keys: [super::touch::Key::Main(repo.into())].into(),
            ..Self::default()
        }
    }

    pub(super) fn and(mut self, other: Self) -> Self {
        self.all |= other.all;
        self.waiting |= other.waiting;
        self.holds |= other.holds;
        self.rules |= other.rules;
        self.repos.extend(other.repos);
        self.keys.extend(other.keys);
        self
    }

    pub(super) fn touched(mut self, keys: BTreeSet<super::touch::Key>) -> Self {
        self.keys.extend(keys);
        self
    }

    pub(super) fn keys(&self) -> &BTreeSet<super::touch::Key> {
        &self.keys
    }

    /// Whether it is for each open review.
    pub(super) fn each(&self) -> bool {
        self.all
    }

    pub(super) fn covers(&self, row: &Row) -> bool {
        self.all
            || self.repos.contains(&row.task.repo)
            || (self.waiting && row.routing.waits_for_place())
            || (self.holds && row.routing.waits_beside_a_hold())
            || (self.rules && row.routing.waits_for_a_rule())
    }

    /// What a change of these rules can move. Places and holds decide who can be
    /// picked, and no review that is out. Any other rule can change each review.
    pub(super) fn of_rules(m: &Message) -> Self {
        let of = |key: &Value, section: &str| {
            let rest = key.as_str().and_then(|key| key.strip_prefix(section));
            rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
        };
        let holds = |key: &Value| of(key, "dispatch_hold");
        let places =
            |key: &Value| holds(key) || of(key, "tasks_in_hand") || of(key, "fleet.open_prs");
        match m.body["keys"].as_array() {
            Some(keys) if !keys.is_empty() && keys.iter().all(places) => {
                let changed = keys
                    .iter()
                    .filter_map(|key| key.as_str().map(str::to_owned))
                    .collect::<Vec<_>>();
                Self {
                    holds: keys.iter().any(holds),
                    rules: true,
                    keys: super::touch::rule_keys(&changed),
                    ..Self::waiting()
                }
            }
            _ => Self::all(),
        }
    }
}

#[derive(Default)]
pub(super) struct Ends {
    /// The look that is owed, and the place of the first end that it is for.
    owed: Option<(Look, u64)>,
    /// The EVT of these places, how far it was read ahead, and the last end there.
    created: Option<Time>,
    through: u64,
    last: u64,
}

impl Handling<'_> {
    /// What this event freed is offered by the last end that waits behind it.
    pub(super) async fn owe(&self, at: u64, look: Look) {
        let mut ends = self.kept.ends.lock().await;
        ends.owed = Some(match ends.owed.take() {
            Some((owed, since)) => (owed.and(look), since),
            None => (look, at),
        });
    }

    /// The look that is owed, for an event that looks by itself.
    pub(super) async fn owed(&self) -> Look {
        let ends = self.kept.ends.lock().await;
        let owed = ends.owed.as_ref();
        owed.map(|(look, _)| look.clone()).unwrap_or_default()
    }

    /// The look that was owed is done.
    pub(super) async fn looked(&self) {
        self.kept.ends.lock().await.owed = None;
    }

    /// The regular round has looked at each review. What it offers leaves out some tasks,
    /// so the room is still owed.
    pub(super) async fn reviews_looked(&self) {
        if let Some((look, _)) = &mut self.kept.ends.lock().await.owed {
            *look = Look::default();
        }
    }

    /// Look once for all that ended, unless another end of the group waits. After an
    /// error it is still owed.
    pub(super) async fn look_for_ends(&self, hub: &dyn Hub, delivered: u64, at: u64) -> Result<()> {
        if self.kept.ends.lock().await.owed.is_none() || self.more_ends(hub, delivered).await? {
            return Ok(());
        }
        let look = self.owed().await;
        boxed(|| self.route_reviews(hub, at, look, None, None)).await?;
        boxed(|| self.fill_room(hub, at, false)).await?;
        self.looked().await;
        Ok(())
    }

    /// Whether another end waits behind this place. Each place is read once, however
    /// many ends there are.
    async fn more_ends(&self, hub: &dyn Hub, at: u64) -> Result<bool> {
        let state = hub.stream_state(KINDS[0]).await?;
        let mut ends = self.kept.ends.lock().await;
        if ends.created != Some(state.created) {
            (ends.through, ends.last) = (0, 0);
            ends.created = Some(state.created);
        }
        let Some((_, since)) = &ends.owed else {
            return Ok(false);
        };
        let until = state.last.min(since.saturating_add(GROUP));
        let kinds = KINDS.map(str::to_owned);
        let kinds = &kinds;
        let mut steps = futures::stream::iter(ends.through.max(at)..until)
            .map(|before| async move {
                let [after, through] = [before, before + 1].map(|n| Place::new(EVENTS, n));
                hub.event_next(kinds, &after, &through).await
            })
            .buffered(self.tuning.get().history_reads);
        let mut last = ends.last;
        while let Some(step) = steps.next().await {
            if let EventStep::Event(m) = step?
                && self::ends(&m)
            {
                last = last.max(m.place.seq);
            }
        }
        drop(steps);
        ends.last = last;
        ends.through = ends.through.max(until);
        Ok(at < last && last <= until)
    }
}
