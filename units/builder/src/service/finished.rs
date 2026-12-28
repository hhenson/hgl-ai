//! The places of finished tasks that no event has ended here: this host's builder did not
//! hear of the end, heard one half of a landing, or the task was opened again after its
//! place had gone (hgl-ai#6569). Beside a bridge its closing turn removes them. A build home
//! of its own has only this.
use super::*;
use hgl_ai_kit::{
    EventStep, Time,
    hub::{EVENTS, Place, key_token},
};

const CLOSURE: &str = "evt.forge.issue";

fn look() -> chrono::Duration {
    chrono::Duration::minutes(10)
}

/// How long ago a task was closed before a look ends it: its own events come first. Also
/// how far the clocks of the forge and the hub can differ.
fn grace() -> chrono::Duration {
    chrono::Duration::hours(1)
}

/// A task's place that nobody uses, by tree's list.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct TaskPlace {
    pub repo: String,
    pub issue: u64,
    pub life: u64,
}

/// The state unit's document of a task, `doc.state.task.v1`.
fn task_doc(repo: &str, issue: u64) -> Result<String> {
    let repo = key_token(repo).map_err(anyhow::Error::msg)?;
    Ok(format!("doc.state.task.{repo}.{issue}"))
}

/// The task whose landing `m` tells.
fn landed_task(m: &Message) -> Option<(&str, u64)> {
    let about = m
        .env
        .about
        .as_ref()
        .filter(|_| m.env.kind == "evt.lander.landed")?;
    Some((about.repo.as_deref()?, about.issue.or(about.pr)?))
}

fn closes(m: &Message, repo: &str, issue: u64) -> bool {
    m.env.kind == CLOSURE
        && m.body["kind"] == "issue-closed"
        && m.body["number"] == issue
        && m.env.about.as_ref().and_then(|a| a.repo.as_deref()) == Some(repo)
}

fn ids(m: &Message) -> Result<Value> {
    Ok(landing::artifacts(m)?.into_iter().map(|a| a.id).collect())
}

/// The event at `seq`. `None` also where this unit does not read its kind.
async fn event(h: &dyn Hub, seq: u64) -> Result<Option<Message>> {
    match h.read_at(&Place::new(EVENTS, seq)).await {
        Err(HubError::Denied { .. }) => Ok(None),
        found => Ok(found?),
    }
}

/// When the hub made its EVT: a place is one of that EVT only.
pub(super) async fn made(h: &dyn Hub) -> Result<Time> {
    Ok(h.stream_state("evt.coordinator.decision").await?.created)
}

/// What the decision `m` that the task ended adds to its landing. `end` is the place in EVT
/// up to which it ends lives. The decision has only the number of that place, which can be
/// one of an earlier EVT: only the event itself, of this task and in this EVT, shows it.
pub(super) async fn ended(h: &dyn Hub, m: &Message, repo: &str, issue: u64) -> Result<Value> {
    let mut part = json!({"ended":true});
    let closed = m.body["action"] == "closed";
    if closed {
        part["builds"] = json!([]);
    }
    // First, so that an EVT made meanwhile is another one than the row names.
    let made = made(h).await?;
    // The operator's word, with 0, names no event.
    let cause = match m.body["trigger"].as_u64().filter(|seq| *seq > 0) {
        Some(seq) => event(h, seq).await?,
        None => None,
    };
    let landing = |c: &&Message| landed_task(c) == Some((repo, issue));
    let shown = if closed {
        cause.filter(|c| closes(c, repo, issue))
    } else if let Some(landing) = cause.as_ref().filter(landing) {
        part["builds"] = ids(landing)?;
        cause
    } else {
        None
    };
    match shown {
        Some(cause) => part["end"] = json!({"place":cause.place.seq,"evt":made}),
        None => {
            tracing::warn!(repo, issue, id = %m.env.id, "nothing shows which event this end is by")
        }
    }
    Ok(part)
}

/// Looks through EVT for the closure that State's document of a task tells of, and for the
/// decision on it. The next look goes on where this one stopped.
#[derive(Clone)]
pub(super) struct Search {
    closed_at: String,
    made: Time,
    after: Place,
    /// The closure and copies of it.
    closures: Vec<u64>,
    /// The operator ended the task without a landing, and nobody has opened it since.
    word: bool,
    builds: Option<Value>,
    over: bool,
}

/// How long after a closure its event and the decision on it are looked for.
fn window() -> chrono::Duration {
    chrono::Duration::days(1)
}

const READS: [&str; 3] = [CLOSURE, "evt.lander.landed", "evt.coordinator.decision"];

/// The next event of those kinds after `at`, which moves on to it.
async fn next(h: &dyn Hub, at: &mut Place, through: &Place) -> Result<Option<Message>> {
    let filters = READS.map(str::to_owned);
    loop {
        let step = h.event_next(&filters, at, through).await?;
        let Some(place) = step.place() else {
            return Ok(None);
        };
        *at = place.clone();
        if let EventStep::Event(m) = step {
            return Ok(Some(*m));
        }
    }
}

/// A place before which each event is from before `time`.
async fn before(h: &dyn Hub, time: Time, through: &Place) -> Result<Place> {
    let (mut low, mut high) = (0, through.seq);
    while high - low > 32 {
        let middle = low + (high - low) / 2;
        let mut at = Place::new(EVENTS, middle);
        let found = next(h, &mut at, &Place::new(EVENTS, high)).await?;
        match found.filter(|m| m.accepted_at().is_some_and(|at| at < time)) {
            Some(m) => low = m.place.seq,
            None => high = middle,
        }
    }
    Ok(Place::new(EVENTS, low))
}

impl Search {
    async fn new(h: &dyn Hub, closed_at: &str, at: Time, made: Time) -> Result<Self> {
        let through = h.events_tail().await?;
        Ok(Self {
            closed_at: closed_at.to_owned(),
            made,
            // The clocks of the forge and the hub can differ.
            after: before(h, at - grace(), &through).await?,
            closures: Vec::new(),
            word: false,
            builds: None,
            over: false,
        })
    }

    fn found(&self) -> Option<(u64, &Value)> {
        Some((*self.closures.first()?, self.builds.as_ref()?))
    }

    async fn go_on(&mut self, h: &dyn Hub, repo: &str, issue: u64, until: Time) -> Result<()> {
        let through = h.events_tail().await?;
        while !self.over && self.found().is_none() {
            let Some(m) = next(h, &mut self.after, &through).await? else {
                break;
            };
            self.over = m.accepted_at().is_some_and(|at| at > until);
            self.read(&m, repo, issue)?;
        }
        Ok(())
    }

    fn read(&mut self, m: &Message, repo: &str, issue: u64) -> Result<()> {
        let about = m.env.about.as_ref();
        if about.and_then(|a| a.repo.as_deref()) != Some(repo) {
            return Ok(());
        }
        if m.env.kind == CLOSURE && m.body["number"] == issue {
            if m.body["kind"] == "issue-opened" {
                self.word = false;
                // State has not folded this opening, or the closure is of before it.
                self.over |= !self.closures.is_empty();
            } else if closes(m, repo, issue) && m.body["closed_at"] == self.closed_at.as_str() {
                self.closures.push(m.place.seq);
            }
        }
        if m.env.kind == "evt.coordinator.decision"
            && m.body["state"] == "applied"
            && m.body["action"] == "closed"
            && about.and_then(|a| a.issue) == Some(issue)
        {
            let trigger = m.body["trigger"].as_u64().unwrap_or(0);
            self.word |= trigger == 0;
            if self.closures.contains(&trigger) {
                self.builds = Some(json!([]));
            }
        }
        if self.word && !self.closures.is_empty() {
            self.builds = Some(json!([]));
        }
        Ok(())
    }
}

impl Worker {
    pub(super) async fn follow_finished(&self, h: &dyn Hub) {
        let clock = h.clock();
        loop {
            clock.until(clock.now() + look()).await;
            if self.handed_over() || self.shutdown.is_cancelled() {
                continue;
            }
            if let Err(error) = self.end_finished(h).await {
                tracing::warn!(%error, "cannot look for the places of finished tasks");
            }
        }
    }

    /// Start the cleanup of each such place, by the rules of a task's end.
    pub(super) async fn end_finished(&self, h: &dyn Hub) -> Result<()> {
        let lane = self.lane.clone();
        let places = tokio::task::spawn_blocking(move || lane.task_places()).await??;
        for TaskPlace { repo, issue, life } in places {
            let row = h.doc_get(&landing::landing(h, &repo, issue)).await?;
            if row.is_some_and(|d| landing::under_way(&d.value)) {
                continue;
            }
            let Some(task) = h.doc_get(&task_doc(&repo, issue)?).await? else {
                continue;
            };
            // Without its builds the place stays: one of them can still need it.
            let Some(end) = self.end_of(h, &task.value, &repo, issue).await? else {
                continue;
            };
            if end["end"]["place"].as_u64() >= Some(life) {
                self.save_end(h, &repo, issue, end, true).await?;
            }
        }
        Ok(())
    }

    /// The end that the document `task` tells of, where EVT has the closure itself, and the
    /// landing or the decision that there was none.
    async fn end_of(
        &self,
        h: &dyn Hub,
        task: &Value,
        repo: &str,
        issue: u64,
    ) -> Result<Option<Value>> {
        let Some(closed_at) = task["closed_at"].as_str() else {
            return Ok(None);
        };
        let at = chrono::DateTime::parse_from_rfc3339(closed_at)?.to_utc();
        // Its own events come first.
        if h.clock().now() - at < grace() {
            return Ok(None);
        }
        let made = made(h).await?;
        let of = (repo.to_owned(), issue);
        let kept = self.searches.lock().unwrap().get(&of).cloned();
        let mut search = match kept {
            Some(s) if s.closed_at == closed_at && s.made == made => s,
            _ => Search::new(h, closed_at, at, made).await?,
        };
        if let Some(seq) = task["landed"]["place"].as_u64() {
            let landing = event(h, seq).await?;
            let landing = landing.filter(|m| landed_task(m) == Some((repo, issue)));
            // Never by the decision that there was none.
            let Some(landing) = landing else {
                return Ok(None);
            };
            search.builds = Some(ids(&landing)?);
        }
        search.go_on(h, repo, issue, at + window()).await?;
        let end = search.found().map(|(place, builds)| {
            json!({"ended":true,"builds":builds,"end":{"place":place,"evt":made}})
        });
        self.searches.lock().unwrap().insert(of, search);
        Ok(end)
    }
}
