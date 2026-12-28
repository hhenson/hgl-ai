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

/// When the issue was opened, where the event at `life` in this EVT is that opening.
pub(super) async fn opened(h: &dyn Hub, life: u64, repo: &str, issue: u64) -> Result<Option<Time>> {
    let found = event(h, life).await?.filter(|m| {
        m.env.kind == CLOSURE
            && m.body["kind"] == "issue-opened"
            && m.body["number"] == issue
            && m.env.about.as_ref().and_then(|a| a.repo.as_deref()) == Some(repo)
    });
    Ok(found.and_then(|m| m.accepted_at()))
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

/// What EVT says of the last closure of a task, as State's document names it.
struct Search {
    closed_at: String,
    at: Time,
    /// How far EVT is read for it; `None` until its start is found.
    after: Option<u64>,
    /// The closure and copies of it.
    closures: Vec<u64>,
    /// The builds of the landing that the document names.
    landed: Option<Value>,
    /// The coordinator decided on this closure that there was no landing.
    unlanded: bool,
    over: bool,
}

/// How long after a closure its event and the decision on it are looked for.
fn window() -> chrono::Duration {
    chrono::Duration::days(1)
}

const READS: [&str; 3] = [CLOSURE, "evt.lander.landed", "evt.coordinator.decision"];

/// How many events one look reads. Each costs a request to the hub, also one of another kind.
pub(super) const LOOK_READS: usize = 4096;
/// How many of them may go by before one that tells the time.
const PROBE_READS: usize = 256;

/// One reading of EVT for all the finished tasks. The next look goes on where this one
/// stopped.
#[derive(Default)]
pub(super) struct Scan {
    made: Option<Time>,
    /// Places in EVT, each with a time: no event up to it came later, and none after it
    /// earlier.
    times: BTreeMap<u64, Time>,
    /// Places after which many events go by before one that tells the time.
    vague: BTreeSet<u64>,
    searches: BTreeMap<(String, u64), Search>,
}

impl Search {
    fn new(closed_at: &str, at: Time) -> Self {
        Self {
            closed_at: closed_at.to_owned(),
            at,
            after: None,
            closures: Vec::new(),
            landed: None,
            unlanded: false,
            over: false,
        }
    }

    /// The place of the closure, and the builds to wait for.
    fn found(&self) -> Option<(u64, Value)> {
        let none = self.unlanded.then(|| json!([]));
        Some((*self.closures.first()?, self.landed.clone().or(none)?))
    }

    fn open(&self) -> bool {
        !self.over && self.found().is_none()
    }

    fn read(&mut self, m: &Message, repo: &str, issue: u64) {
        if m.accepted_at().is_some_and(|at| at > self.at + window()) {
            self.over = true;
            return;
        }
        let about = m.env.about.as_ref();
        if about.and_then(|a| a.repo.as_deref()) != Some(repo) {
            return;
        }
        if closes(m, repo, issue) && m.body["closed_at"] == self.closed_at.as_str() {
            self.closures.push(m.place.seq);
        }
        // State has not folded this opening, or the closure is of before it.
        self.over |= m.env.kind == CLOSURE
            && m.body["kind"] == "issue-opened"
            && m.body["number"] == issue
            && !self.closures.is_empty();
        // The operator's word, with 0, names no closure: it can be of an earlier life.
        self.unlanded |= m.env.kind == "evt.coordinator.decision"
            && m.body["state"] == "applied"
            && m.body["action"] == "closed"
            && about.and_then(|a| a.issue) == Some(issue)
            && m.body["trigger"]
                .as_u64()
                .is_some_and(|seq| self.closures.contains(&seq));
    }
}

impl Scan {
    /// A place before which each event is from before `time`.
    async fn before(
        &mut self,
        h: &dyn Hub,
        time: Time,
        through: &Place,
        left: &mut usize,
    ) -> Result<Option<u64>> {
        let filters = READS.map(str::to_owned);
        // What an earlier search asked is not asked again.
        let known = self.times.iter();
        let earlier = known.clone().rev().find(|(_, at)| **at < time);
        let later = known.clone().find(|(_, at)| **at >= time);
        let mut low = earlier.map_or(0, |(seq, _)| *seq);
        let now = h.clock().now();
        let (mut high, mut then) = later.map_or((through.seq, now), |(seq, at)| (*seq, *at));
        while high.saturating_sub(low) > 32 {
            let middle = low + (high - low) / 2;
            // An earlier start than the exact one is as good.
            if self.vague.contains(&middle) {
                return Ok(Some(low));
            }
            let mut at = Place::new(EVENTS, middle);
            let mut probes = PROBE_READS;
            let found = loop {
                if *left == 0 {
                    return Ok(None);
                }
                if probes == 0 {
                    self.vague.insert(middle);
                    return Ok(Some(low));
                }
                (*left, probes) = (*left - 1, probes - 1);
                let step = h
                    .event_next(&filters, &at, &Place::new(EVENTS, high))
                    .await?;
                let Some(place) = step.place() else {
                    break None;
                };
                at = place.clone();
                if let EventStep::Event(m) = step
                    && let Some(time) = m.accepted_at()
                {
                    break Some((m.place.seq, time));
                }
            };
            match found {
                Some((seq, at)) if at < time => {
                    low = seq;
                    self.times.insert(low, at);
                }
                // With none, the next one is that after `high`.
                found => {
                    (high, then) = (middle, found.map_or(then, |(_, at)| at));
                    self.times.insert(high, then);
                }
            }
        }
        Ok(Some(low))
    }

    /// Read on, at most `left` events. One that lies in the time of several tasks is read once.
    async fn go_on(&mut self, h: &dyn Hub, mut left: usize) -> Result<()> {
        let through = h.events_tail().await?;
        let new = self.searches.iter().filter(|(_, s)| s.after.is_none());
        let new: Vec<_> = new.map(|(of, s)| (of.clone(), s.at)).collect();
        for (of, at) in new {
            // The clocks of the forge and the hub can differ.
            let start = self.before(h, at - grace(), &through, &mut left).await?;
            if let Some(search) = self.searches.get_mut(&of) {
                search.after = start;
            }
        }
        let filters = READS.map(str::to_owned);
        while left > 0 {
            left -= 1;
            let open = self.searches.values().filter(|s| s.open());
            let Some(first) = open.filter_map(|s| s.after).min() else {
                break;
            };
            let step = h
                .event_next(&filters, &Place::new(EVENTS, first), &through)
                .await?;
            let Some(place) = step.place() else {
                break;
            };
            for ((repo, issue), search) in &mut self.searches {
                if !search.open() || search.after.is_none_or(|after| after >= place.seq) {
                    continue;
                }
                search.after = Some(place.seq);
                if let EventStep::Event(m) = &step {
                    search.read(m, repo, *issue);
                }
            }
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
        let mut scan = self.scan.lock().await;
        let made = made(h).await?;
        if scan.made != Some(made) {
            *scan = Scan {
                made: Some(made),
                ..Default::default()
            };
        }
        let mut earlier = std::mem::take(&mut scan.searches);
        let mut lives = Vec::new();
        for TaskPlace { repo, issue, life } in places {
            let of = (repo, issue);
            let kept = earlier.remove(&of);
            if let Some(search) = self.search(h, &of.0, issue, kept).await? {
                scan.searches.insert(of.clone(), search);
                lives.push((of, life));
            }
        }
        scan.go_on(h, LOOK_READS).await?;
        for ((repo, issue), life) in lives {
            let found = scan.searches.get(&(repo.clone(), issue));
            // Without its builds the place stays: one of them can still need it.
            if let Some((place, builds)) = found.and_then(Search::found)
                && place >= life
            {
                let end = json!({"ended":true,"builds":builds,"end":{"place":place,"evt":made}});
                self.save_end(h, &repo, issue, end, true).await?;
            }
        }
        Ok(())
    }

    /// The search for the end of a task that State has as closed. It goes on with `kept`
    /// where that is of the same closure.
    async fn search(
        &self,
        h: &dyn Hub,
        repo: &str,
        issue: u64,
        kept: Option<Search>,
    ) -> Result<Option<Search>> {
        let row = h.doc_get(&landing::landing(h, repo, issue)).await?;
        if row.is_some_and(|d| landing::under_way(&d.value)) {
            return Ok(None);
        }
        let Some(task) = h.doc_get(&task_doc(repo, issue)?).await? else {
            return Ok(None);
        };
        let Some(closed_at) = task.value["closed_at"].as_str() else {
            return Ok(None);
        };
        let at = chrono::DateTime::parse_from_rfc3339(closed_at)?.to_utc();
        // Its own events come first.
        if h.clock().now() - at < grace() {
            return Ok(None);
        }
        let kept = kept.filter(|s| s.closed_at == closed_at);
        let mut search = kept.unwrap_or_else(|| Search::new(closed_at, at));
        search.landed = None;
        if let Some(seq) = task.value["landed"]["place"].as_u64() {
            let landing = event(h, seq).await?;
            let landing = landing.filter(|m| landed_task(m) == Some((repo, issue)));
            // Never by the decision that there was none.
            let Some(landing) = landing else {
                return Ok(None);
            };
            search.landed = Some(ids(&landing)?);
        }
        Ok(Some(search))
    }
}
