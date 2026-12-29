//! Watch notifications only schedule a look. The live offer under the
//! exclusive tree lock authorizes roles. The settled row is also an outbox.
use super::*;
use bindings::list;
use kit::hub::{Seat, key_token};
use sha2::{Digest, Sha256};
use tokio::sync::OnceCell;

const OFFERS: &str = "doc.coordinator.follow.";
const JOURNAL: &str = "doc.bridge.follow.";
const FLIGHT: &str = "doc.bridge.following.";

async fn closed() -> kit::hub::Result<Doc> {
    Err(kit::HubError::Invalid("follow watch closed".into()))
}

fn pending(row: &Value) -> bool {
    row.get("pending").is_some() || (row["conflict"] == true && row["sent"].is_null())
}

/// Called with the same reservation that will be carried into the turn.
/// The note's durable end releases the barrier. Publication alone does not.
pub(super) async fn blocked(bus: &Bus, seat: &Seat, taking: Option<&str>) -> Result<bool> {
    let Seat::Worker { role, repo, issue } = seat else {
        return Ok(false);
    };
    if role != "impl" {
        return Ok(false);
    }
    let token = key_token(repo).map_err(anyhow::Error::msg)?;
    let prefix = format!("{JOURNAL}{token}.");
    let direct = bus.direct();
    let hold = || direct.hub.doc_hold(JOURNAL);
    let mut rows = Vec::new();
    match bus.bound.conflicts.get_or_try_init(hold).await {
        Ok(held) => {
            let docs = held.newest().await?;
            for (name, doc) in docs.range(prefix.clone()..) {
                if !name.starts_with(&prefix) {
                    break;
                }
                if doc.value["issue"] == *issue && doc.value["conflict"] == true {
                    rows.push(doc.clone());
                }
            }
        }
        Err(kit::HubError::Invalid(_)) => {
            for name in bus.hub.doc_keys(&prefix).await? {
                if let Some(doc) = bus.hub.doc_get(&name).await?
                    && doc.value["issue"] == *issue
                    && doc.value["conflict"] == true
                {
                    rows.push(Arc::new(doc));
                }
            }
        }
        Err(error) => return Err(error.into()),
    }
    let mut waiting = false;
    for doc in rows {
        let input = Input::saved(&doc).context("invalid follow conflict")?;
        let id = input.id(true);
        if taking == Some(id.as_str()) {
            return Ok(false);
        }
        let note = bus.hub.doc_get(&dispatch::note_key(&id)).await?;
        if let Some(note) = note
            && (!note.value["end"].is_null() || note.value["seat"] != json!(seat))
        {
            continue;
        }
        if pending(&doc.value) || bus.hub.fetch(&id).await?.is_some() {
            waiting = true;
        }
    }
    Ok(waiting)
}

#[derive(Default)]
pub(super) struct Watch {
    stream: Option<kit::Revisions>,
    failed: bool,
    docs: BTreeMap<String, Doc>,
    due: std::collections::BTreeSet<String>,
    jobs: tokio::task::JoinSet<()>,
    activity: Arc<ActivityDocs>,
    cursors: BTreeMap<String, Arc<tokio::sync::Mutex<Cursor>>>,
}

impl Watch {
    pub fn beat(&mut self) {
        self.failed = false;
        self.due.extend(self.docs.keys().cloned());
    }

    async fn changed(&mut self, bus: &Bus) -> Result<()> {
        if self.failed {
            return std::future::pending().await;
        }
        if self.stream.is_none() {
            let bus = bus.direct();
            let offers = bus.hub.doc_watch_all(OFFERS).await?;
            let saved = bus.hub.doc_watch_all(JOURNAL).await?;
            // select by itself would silently keep watching just one prefix.
            let offers = offers.chain(futures::stream::once(closed()));
            let saved = saved.chain(futures::stream::once(closed()));
            let flights = bus.hub.doc_watch_all(FLIGHT).await?;
            let flights = flights.chain(futures::stream::once(closed()));
            let outcomes = futures::stream::select(flights, saved);
            self.stream = Some(Box::pin(futures::stream::select(offers, outcomes)));
        }
        let stream = self.stream.as_mut().unwrap();
        let doc = stream.next().await.context("follow watch ended")??;
        let key = doc.name.clone();
        if doc.is_deleted() || (key.starts_with(JOURNAL) && !pending(&doc.value)) {
            self.docs.remove(&key);
        } else {
            self.due.insert(key.clone());
            self.docs.insert(key, doc);
        }
        Ok(())
    }

    pub async fn next(&mut self, bus: &Bus) {
        if let Err(error) = self.changed(bus).await {
            tracing::warn!("follow watch will reopen next beat: {error:#}");
            self.stream = None;
            self.failed = true;
        }
    }

    pub async fn dispatch(&mut self, bridge: &mut Bridge) {
        while let Some(done) = self.jobs.try_join_next() {
            if let Err(error) = done {
                tracing::warn!("follow interrupted: {error}");
            }
        }
        if self.due.is_empty() || bridge.state.stopped || bridge.bus.stopping() {
            return;
        }
        let bus = bridge.bus.direct();
        let mut work = Vec::new();
        for key in std::mem::take(&mut self.due) {
            let Some(doc) = self.docs.get(&key) else {
                continue;
            };
            if key.starts_with(JOURNAL) || key.starts_with(FLIGHT) {
                if let Some(input) = Input::saved(doc) {
                    let recovery = key.starts_with(FLIGHT) && doc.value["host"] == bridge.opts.host;
                    work.push((input, true, recovery));
                }
            } else if !bridge.state.invalid {
                for input in offers(&bus, doc) {
                    work.push((input, false, false));
                }
            }
        }
        if work.is_empty() {
            return;
        }
        let trees = bridge.trees().await;
        let opts = &bridge.opts;
        for (input, replay, recovery) in work {
            let author = ["impl", "pin"].into_iter().find_map(|role| {
                let worker = input.worker(role);
                let name = seat::key(&worker).ok()?;
                let bound = bridge.bound.get(&name)?;
                if !bound.serves(&opts.host) || ways::over(&bound.seen) {
                    return None;
                }
                if !replay {
                    let rules = &bridge.state.rules;
                    let cfg = work::config(&name, &bound.seen, rules, None).ok()?;
                    if !bound.idle_for_follow(bus.hub.clock().now())
                        || bridge.state.holding(&cfg, &seat::task(&worker)).is_some()
                    {
                        return None;
                    }
                }
                Some(worker)
            });
            // The original host can still check its recorded push after a
            // rebind. Only the new binding can deliver an author conflict.
            if author.is_none() && !recovery {
                continue;
            }
            let tree = seat::task_tree(&json!(input), &opts.host).unwrap();
            if trees.others(&tree, &[]) != bound::Tree::Free {
                continue;
            }
            let cursor = self.cursors.entry(tree.clone()).or_default().clone();
            let bus = bus.clone();
            let roles = opts.roles.clone();
            let data = opts.data_dir.clone();
            let activity = self.activity.clone();
            self.jobs.spawn(async move {
                let run = async {
                    let snapshot = if replay {
                        None
                    } else {
                        let Ok(mut cursor) = cursor.try_lock() else {
                            return Ok(());
                        };
                        let seat = author.as_ref().context("missing author")?;
                        let page = input.ready(&bus, seat, &mut cursor).await?;
                        let Some(snapshot) = page else {
                            return Ok(());
                        };
                        Some(snapshot)
                    };
                    // Admission::hold shares this file for the whole turn.
                    let Some(_lock) = lock::alone(&data, &tree)? else {
                        return Ok(());
                    };
                    input.apply(&bus, author, roles, &activity, snapshot).await
                };
                if let Err(error) = run.await {
                    tracing::warn!("follow of {tree} remains unsettled: {error:#}");
                }
            });
        }
    }
}

#[derive(Clone, Debug, serde::Serialize, PartialEq, Eq)]
struct Input {
    repo: String,
    issue: u64,
    pr: u64,
    head: String,
    main: String,
}

fn offers(bus: &Bus, doc: &Doc) -> Vec<Input> {
    let value = &doc.value;
    let Some(repo) = value["repo"].as_str() else {
        return Vec::new();
    };
    let Some(latest) = list(value, "landings").last() else {
        return Vec::new();
    };
    if value["enabled"] != true
        || bus.check("doc.coordinator.follow.v1", value).is_err()
        || !key_token(repo).is_ok_and(|token| doc.name == format!("{OFFERS}{token}"))
    {
        return Vec::new();
    }
    let mut inputs = Vec::new();
    for (number, row) in value["branches"].as_object().unwrap() {
        let Ok(pr) = number.parse::<u64>() else {
            continue;
        };
        if pr > 0
            && pr.to_string() == *number
            && row["reason"] == "offer"
            && !list(latest, "members").contains(&json!(pr))
        {
            inputs.push(Input {
                repo: repo.into(),
                issue: row["issue"].as_u64().unwrap(),
                pr,
                head: row["head"].as_str().unwrap().into(),
                main: latest["main"].as_str().unwrap().into(),
            });
        }
    }
    inputs
}

// One cursor per task tree. An interrupted read resumes after the last
// complete page. The original message is checked against each new input.
#[derive(Default)]
struct Cursor {
    through: u64,
    latest: Option<Message>,
    folded: u64,
}

struct Snapshot {
    through: u64,
    ready: Option<Value>,
}

#[derive(Default)]
struct ActivityDocs {
    builds: OnceCell<kit::Held>,
    tests: OnceCell<kit::Held>,
}

impl ActivityDocs {
    async fn busy(&self, hub: &dyn Hub, input: &Input) -> Result<bool> {
        for (held, prefix) in [
            (&self.builds, "doc.builder.build."),
            (&self.tests, "doc.tester.run."),
        ] {
            let held = held.get_or_try_init(|| hub.doc_hold(prefix)).await?;
            let docs = held.newest().await?;
            if docs.values().any(|doc| input.active(&doc.value)) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl Input {
    fn active(&self, row: &Value) -> bool {
        row["repo"] == self.repo
            && (row["head"] == self.head
                || row["notify_parts"]["issue"] == self.issue
                || row["pr"] == self.pr)
            && matches!(
                row["status"].as_str(),
                Some("queued" | "paused" | "running")
            )
    }

    fn saved(doc: &Doc) -> Option<Self> {
        let name = &doc.name;
        let key = name
            .strip_prefix(JOURNAL)
            .or_else(|| name.strip_prefix(FLIGHT))?;
        let (token, number) = key.split_once('.')?;
        Some(Self {
            repo: kit::hub::read_key_token(token).ok()?,
            issue: doc.value["issue"].as_u64()?,
            pr: number.parse().ok()?,
            head: doc.value["head"].as_str()?.into(),
            main: doc.value["main"].as_str()?.into(),
        })
    }

    fn worker(&self, role: &str) -> Seat {
        Seat::Worker {
            role: role.into(),
            repo: self.repo.clone(),
            issue: self.issue,
        }
    }

    fn about(&self, head: &str) -> kit::About {
        kit::About {
            repo: Some(self.repo.clone()),
            issue: Some(self.issue),
            pr: Some(self.pr),
            head: Some(head.into()),
            ..Default::default()
        }
    }

    fn open(&self, task: &Value, pr: &Value) -> bool {
        task["repo"] == self.repo
            && task["issue"] == self.issue
            && task["closed_at"].is_null()
            && task["landed"].is_null()
            && task["pr"]["number"] == self.pr
            && (task["pr"]["head"].is_null() || task["pr"]["head"] == self.head)
            && matches!(
                task["state"]["name"].as_str(),
                None | Some("WAITING" | "QUEUED" | "LANDING")
            )
            && pr["repo"] == self.repo
            && pr["number"] == self.pr
            && pr["task"]["repo"] == self.repo
            && pr["task"]["issue"] == self.issue
            && pr["closed"] != true
            && pr["landed"].is_null()
            && pr["head"] == self.head
    }

    // The final offer read below excludes "train". Also fence a landing
    // that began since that scan. A queued ask alone is not a train.
    fn landing(&self, queue: &Value) -> bool {
        list(queue, "asks").iter().any(|ask| {
            ask["pr"] == self.pr
                && (ask["under_way"] == true
                    || ask["head"] != self.head
                    || ask["issue"].as_u64().is_some_and(|n| n != self.issue))
        })
    }

    async fn authorized(
        &self,
        bus: &Bus,
        author: &Seat,
        token: &str,
        activity: &ActivityDocs,
    ) -> Result<Option<(Revision, Option<u64>)>> {
        let hub = &bus.hub;
        if activity.busy(hub.as_ref(), self).await? {
            return Ok(None);
        }
        let task = format!("doc.state.task.{token}.{}", self.issue);
        let pr = format!("doc.state.pr.{token}.{}", self.pr);
        let Some(task) = hub.doc_get(&task).await? else {
            return Ok(None);
        };
        let Some(pr) = hub.doc_get(&pr).await? else {
            return Ok(None);
        };
        if !self.open(&task.value, &pr.value) {
            return Ok(None);
        }
        let Some(worker) = bound::readable(bus, &seat::key(author)?).await? else {
            return Ok(None);
        };
        let value = &worker.value;
        if bindings::host(value) != Some(bus.host()?)
            || bindings::in_force(value).is_none_or(|b| b["released"] == true)
            || ways::over(value)
            || value.get("turn").is_some()
            || list(value, "asks").iter().any(dispatch::waiting)
            || bindings::owing(value, bus.host()?).next().is_some()
            || bindings::unstated(value, bus.host()?)
            || !bindings::published(value)
        {
            return Ok(None);
        }
        let queue = format!("doc.lander.queue.{token}");
        if let Some(queue) = hub.doc_get(&queue).await? {
            bus.check("doc.lander.queue.v1", &queue.value)?;
            if queue.value["repo"] != self.repo || self.landing(&queue.value) {
                return Ok(None);
            }
        }
        let Some(live) = hub.doc_get(&format!("{OFFERS}{token}")).await? else {
            return Ok(None);
        };
        let offered = !bus.stopping() && offers(bus, &live).contains(self);
        let branch = &live.value["branches"][self.pr.to_string()];
        let last = branch["last_push"].as_u64();
        Ok(offered.then_some((live.revision, last)))
    }

    // Read outside the reservation. A task can be idle through many EVT
    // pages. Expired places are covered by the checked task timeline and
    // our own projection receipt, even if state has yet to fold that Ready.
    async fn ready(
        &self,
        bus: &Bus,
        author: &Seat,
        cursor: &mut Cursor,
    ) -> Result<Option<Snapshot>> {
        let task = seat::task(author);
        let line = timeline::Line::read(bus, &task)
            .await?
            .context("waiting for a whole task timeline")?;
        let tail = bus.hub.events_tail().await?.seq;
        ensure!(line.through <= tail, "task timeline ahead of EVT");
        let folded = line.rows.iter().rev().find(|row| row.kind == ways::MADE);
        let known = cursor.latest.as_ref().map_or(0, |msg| msg.place.seq);
        let known = known.max(cursor.folded);
        if cursor.through > tail || folded.is_some_and(|row| row.place > known) {
            let msg = match folded {
                Some(row) => {
                    let msg = bus.hub.fetch(&row.id).await?;
                    if let Some(found) = &msg {
                        ensure!(found.place.seq == row.place, "Ready place changed");
                    }
                    msg
                }
                None => None,
            };
            cursor.folded = folded.map_or(0, |row| row.place);
            cursor.latest = msg;
            cursor.through = line.through;
        }
        cursor.through = cursor.through.max(line.through);
        let kinds = [ways::MADE.to_owned()];
        if cursor.through < tail {
            let end = tail.min(cursor.through.saturating_add(4096));
            let page = feed::range(bus.hub.as_ref(), &kinds, cursor.through, end).await?;
            ensure!(page.unread.is_empty(), "unreadable Ready event");
            for msg in page.events {
                if let Some(about) = &msg.env.about
                    && about.repo.as_ref() == Some(&self.repo)
                    && about.issue == Some(self.issue)
                {
                    cursor.latest = Some(msg);
                }
            }
            cursor.through = end;
            if end < tail {
                return Ok(None);
            }
        }
        let latest = cursor.latest.as_ref();
        let mut ready = latest.and_then(|msg| self.provenance(bus, author, msg));
        let token = key_token(&self.repo).map_err(anyhow::Error::msg)?;
        let key = format!("{JOURNAL}{token}.{}", self.pr);
        if let Some(doc) = bus.hub.doc_get(&key).await? {
            let row = &doc.value;
            let place = row["projected_at"].as_u64().unwrap_or_default();
            let prior = &row["projected"];
            if row["result"] == self.head
                && row["issue"] == self.issue
                && prior["seat"] == json!(author)
                && place > 0
                && place <= tail
                && folded.is_none_or(|row| row.place <= place)
                && latest.is_none_or(|msg| msg.place.seq < place)
            {
                ready = Some(prior.clone());
            }
        }
        Ok(Some(Snapshot {
            through: tail,
            ready,
        }))
    }

    fn provenance(&self, bus: &Bus, author: &Seat, msg: &Message) -> Option<Value> {
        let env = &msg.env;
        let about = env.about.as_ref()?;
        let Seat::Worker { role, .. } = author else {
            return None;
        };
        if env.kind != ways::MADE
            || env.v != 1
            || !env.sender.starts_with("bridge.")
            || env.from_seat().as_ref() != Some(author)
            || env.role.as_deref() != Some(seat::role(role))
            || about.repo.as_ref() != Some(&self.repo)
            || about.issue != Some(self.issue)
            || about.pr.is_some_and(|pr| pr != self.pr)
            || about.head.as_ref() != Some(&self.head)
            || !msg.body["branch"].is_string()
            || bus.check("evt.roles.ready.v1", &msg.body).is_err()
        {
            return None;
        }
        let mut body = json!({});
        for key in ["text", "headline", "branch", "rule", "override"] {
            if let Some(value) = msg.body.get(key) {
                body[key] = value.clone();
            }
        }
        let source = json!({"body":body,"source":env.id,"role":env.role,"seat":author,
            "account":env.account,"model":env.model});
        Some(source)
    }

    async fn invoke(
        &self,
        bus: &Bus,
        roles: PathBuf,
        revision: Revision,
        recover: bool,
    ) -> Result<Value> {
        let mut request = json!(self);
        request["offer_revision"] = json!(revision.0);
        // A distinct argument makes an older roles fail closed. Never fall
        // back to ordinary follow when the original authority has gone.
        let args: &[&str] = if recover {
            &["follow", "--recover-only"]
        } else {
            &["follow"]
        };
        let failure = "roles follow failed";
        let result = chores::request_json(roles, args, &request, failure).await?;
        bus.check(
            "cmd.roles.follow.v1",
            &json!({"args":args,"request":request,"exit":0,"result":result}),
        )?;
        Ok(result)
    }

    fn settled(
        &self,
        old: &Value,
        result: &Value,
        ready: Option<Value>,
        now: Time,
    ) -> Result<Option<Value>> {
        let mut row = json!({"issue":self.issue,"head":self.head,"main":self.main,
            "last_push":old["last_push"],"conflict":false,"result":result["head"]});
        match result["outcome"].as_str() {
            Some("pushed") if result["head"] != self.head => {
                row["last_push"] = json!(now.timestamp());
                if let Some(ready) = ready {
                    row["pending"] = ready;
                }
            }
            Some("current") if result["head"] == self.head => {
                if old["result"] == self.head && old["projected"].is_object() {
                    row["projected"] = old["projected"].clone();
                    row["projected_at"] = old["projected_at"].clone();
                }
            }
            Some("conflict") => {
                row["result"] = Value::Null;
                row["conflict"] = json!(true);
                row["paths"] = result["paths"].clone();
                row["causes"] = result["causes"].clone();
                if old["main"] == self.main && old["sent"] == self.id(true) {
                    row["sent"] = old["sent"].clone();
                }
            }
            Some("stale_head" | "stale_main") => return Ok(None),
            _ => anyhow::bail!("inconsistent follow result"),
        }
        Ok(Some(row))
    }

    async fn apply(
        &self,
        bus: &Bus,
        author: Option<Seat>,
        roles: PathBuf,
        activity: &ActivityDocs,
        snapshot: Option<Snapshot>,
    ) -> Result<()> {
        let token = key_token(&self.repo).map_err(anyhow::Error::msg)?;
        let key = format!("{JOURNAL}{token}.{}", self.pr);
        let flight = format!("{FLIGHT}{token}.{}", self.pr);
        let mut started = bus.hub.doc_get(&flight).await?;
        let old = bus.hub.doc_get(&key).await?;
        let previous = old.as_ref().map_or(&Value::Null, |d| &d.value);
        if let Some(doc) = &old {
            bus.check("doc.bridge.follow.v1", previous)?;
            let input = Self::saved(doc).context("invalid saved follow")?;
            if let Some(saved) = &started
                && Self::saved(saved).as_ref() == Some(&input)
            {
                bus.hub.doc_delete(&flight, saved.revision).await?;
                started = None;
            }
            if pending(previous) {
                if input.issue == self.issue
                    && let Some(author) = &author
                {
                    let at = doc.revision;
                    input.deliver(bus, author, &key, previous, at).await?;
                }
                return Ok(());
            }
            if input == *self {
                return Ok(());
            }
        }
        if let Some(doc) = &started {
            // Before the compare-and-set to armed, no command may start.
            // Deleting this exact revision also prevents a late arm.
            if doc.value["prepared"] == true {
                bus.hub.doc_delete(&flight, doc.revision).await?;
                return Ok(());
            }
            let input = Self::saved(doc).context("invalid follow attempt")?;
            if input != *self || doc.value["host"] != bus.host()? {
                return Ok(());
            }
        }
        let attempt = format!("doc.bridge.followed.{}", self.id(false));
        if bus.hub.doc_get(&attempt).await?.is_some() {
            if let Some(saved) = started {
                bus.hub.doc_delete(&flight, saved.revision).await?;
            }
            return Ok(());
        }
        let uncertain = started.is_some();
        let (saved, at, ready, last, recover) = if let Some(doc) = started {
            // A remote push can precede both the PR update and our journal
            // write. Neither today's head nor today's offer proves its fate.
            let row = &doc.value;
            let at = row["offer_revision"].as_u64().context("no revision")?;
            let ready = row.get("ready").filter(|r| !r.is_null()).cloned();
            let last = row["last_push"].as_u64();
            // Only the identical live offer, reauthorized under the lock,
            // allows a normal retry. Roles must check ancestry before retry.
            let at = Revision(at);
            let mut recover = true;
            if let (Some(author), Some(snapshot)) = (&author, snapshot)
                && snapshot.through == bus.hub.events_tail().await?.seq
                && snapshot.ready == ready
                && !blocked(bus, author, None).await?
            {
                let live = self.authorized(bus, author, &token, activity).await?;
                recover = live != Some((at, last));
            }
            (doc.revision, at, ready, last, recover)
        } else {
            let Some(author) = &author else {
                return Ok(());
            };
            let Some(snapshot) = snapshot else {
                return Ok(());
            };
            if blocked(bus, author, None).await? {
                return Ok(());
            }
            // Preserve the previous tuple before replacing the public journal.
            if let Some(input) = old.as_ref().and_then(Self::saved) {
                let prior = format!("doc.bridge.followed.{}", input.id(false));
                if bus.hub.doc_get(&prior).await?.is_none() {
                    bus.hub.doc_create(&prior, json!(input)).await?;
                }
            }
            if snapshot.through != bus.hub.events_tail().await?.seq {
                return Ok(());
            }
            let ready = snapshot.ready;
            let live = self.authorized(bus, author, &token, activity).await?;
            let Some((at, last)) = live else {
                return Ok(());
            };
            let mut row = json!(self);
            row["offer_revision"] = json!(at);
            row["ready"] = json!(ready);
            row["last_push"] = json!(last);
            row["host"] = json!(bus.host()?);
            row["prepared"] = json!(true);
            let saved = bus.hub.doc_create(&flight, row.clone()).await?;
            // Fence the write itself. No command has started on this path.
            let live = self.authorized(bus, author, &token, activity).await?;
            if live != Some((at, last)) {
                bus.hub.doc_delete(&flight, saved).await?;
                return Ok(());
            }
            row["prepared"] = json!(false);
            let armed = bus.hub.doc_update(&flight, row, saved).await?;
            (armed, at, ready, last, false)
        };
        let result = match self.invoke(bus, roles, at, recover).await {
            Err(error) if !uncertain && error.is::<chores::NotStarted>() => {
                bus.hub.doc_delete(&flight, saved).await?;
                return Err(error);
            }
            result => result?,
        };
        let now = bus.hub.clock().now();
        let Some(mut row) = self.settled(previous, &result, ready, now)? else {
            // A classified stale input is spent, but is no settled merge.
            bus.hub.doc_create(&attempt, result).await?;
            bus.hub.doc_delete(&flight, saved).await?;
            return Ok(());
        };
        if row["last_push"].is_null() {
            row["last_push"] = json!(last);
        }
        bus.check("doc.bridge.follow.v1", &row)?;
        let at = bus.put(&key, row.clone(), old.map(|d| d.revision)).await?;
        bus.hub.doc_delete(&flight, saved).await?;
        if pending(&row)
            && let Some(author) = author
        {
            self.deliver(bus, &author, &key, &row, at).await?;
        }
        Ok(())
    }

    fn id(&self, conflict: bool) -> String {
        let head = if conflict { "" } else { self.head.as_str() };
        let key = json!([self.repo, self.pr, self.main, head]);
        let digest = Sha256::digest(key.to_string());
        format!("follow-{}", hex::encode(digest))
    }

    async fn deliver(
        &self,
        bus: &Bus,
        author: &Seat,
        key: &str,
        row: &Value,
        at: Revision,
    ) -> Result<()> {
        let conflict = row["conflict"] == true;
        let id = self.id(conflict);
        let place = if let Some(sent) = bus.hub.fetch(&id).await? {
            let kind = if conflict {
                "note.sendback"
            } else {
                ways::MADE
            };
            ensure!(sent.env.kind == kind, "follow id in use");
            sent.place.seq
        } else if conflict {
            // A pin updater accepts only note.pin. Leave this delivery pending
            // until the coordinator has bound an implementor for takeover.
            if author != &self.worker("impl") {
                return Ok(());
            }
            let text = format!(
                "[bridge] Resolve conflicts with main {}\nPaths {}\nCausing commits {}",
                self.main, row["paths"], row["causes"]
            );
            let body = json!({"text":text,"conflict":{"base":self.main}});
            bus.check("note.sendback.v1", &body)?;
            let note = Draft::new("note.sendback", body)
                .id(id)
                .about(self.about(&self.head));
            bus.hub.send_note_to(author, note).await?.place.seq
        } else {
            let ready = &row["pending"];
            let head = row["result"].as_str().context("missing push")?;
            let role = ready["role"].as_str().context("missing role")?;
            let original = match role {
                "pin-updater" => self.worker("pin"),
                "implementor" => self.worker("impl"),
                _ => anyhow::bail!("invalid Ready role"),
            };
            if let Some(saved) = ready.get("seat") {
                ensure!(*saved == json!(original), "inconsistent Ready author");
            }
            let name = seat::key(&original)?;
            let login = seat::Login::of(&name, ready);
            bus.check("evt.roles.ready.v1", &ready["body"])?;
            let draft = Draft::new(ways::MADE, ready["body"].clone())
                .id(id)
                .about(self.about(head));
            let draft = seat::stamp(draft, &name, role, login.as_ref())?;
            bus.hub.publish(draft).await?.place.seq
        };
        let mut done = row.clone();
        if !conflict {
            done["projected"] = row["pending"].clone();
            done["projected"]["source"] = json!(self.id(false));
            done["projected_at"] = json!(place);
        }
        done.as_object_mut().unwrap().remove("pending");
        done["sent"] = json!(self.id(conflict));
        bus.hub.doc_update(key, done, at).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offer(bus: &Bus) -> Doc {
        let dir = "../../contracts/coordinator/doc.coordinator.follow.v1.examples/ok";
        let bytes = std::fs::read(format!("{dir}/offer.json")).unwrap();
        Doc {
            name: format!("{OFFERS}demo"),
            value: serde_json::from_slice(&bytes).unwrap(),
            revision: Revision(31),
            created: bus.hub.clock().now(),
        }
    }

    #[test]
    fn follow_and_turn_admission_exclude_each_other_in_both_orders() -> Result<()> {
        let data = tempfile::tempdir()?;
        let locks = lock::SeatLocks::default();
        let tree = "host-a=demo=39";
        let turn = locks.share(data.path(), tree)?.unwrap();
        assert!(lock::alone(data.path(), tree)?.is_none());
        drop(turn);
        let follow = lock::alone(data.path(), tree)?.unwrap();
        assert!(locks.share(data.path(), tree)?.is_none());
        drop(follow);
        assert!(locks.share(data.path(), tree)?.is_some());
        Ok(())
    }

    #[test]
    fn only_the_live_offer_for_the_latest_main_counts() {
        let bus = Bus::test_bus();
        let mut doc = offer(&bus);
        let input = offers(&bus, &doc).pop().unwrap();
        assert_eq!(input.main, "b".repeat(40));
        doc.revision = Revision(32);
        assert!(offers(&bus, &doc).contains(&input));
        doc.value["branches"]["40"]["reason"] = json!("train");
        assert!(offers(&bus, &doc).is_empty());
        doc.value["branches"]["40"]["reason"] = json!("offer");
        doc.value["landings"][1]["main"] = json!("c".repeat(40));
        assert!(!offers(&bus, &doc).contains(&input));
        doc.value["enabled"] = json!(false);
        assert!(offers(&bus, &doc).is_empty());

        let mut task = json!({"repo":"demo","issue":39,"pr":{"number":40,"head":input.head}});
        let mut pr = json!({"repo":"demo","number":40,"head":input.head,
            "task":{"repo":"demo","issue":39}});
        assert!(input.open(&task, &pr));
        for state in ["CODING", "TESTING", "REVIEWING", "BUILDING", "DONE"] {
            task["state"]["name"] = json!(state);
            assert!(!input.open(&task, &pr));
        }
        task["state"]["name"] = json!("WAITING");
        pr["head"] = json!("e".repeat(40));
        assert!(!input.open(&task, &pr));
        let mut build = json!({"repo":"demo","head":input.head,"status":"paused"});
        assert!(input.active(&build));
        build["status"] = json!("pass");
        assert!(!input.active(&build));
        let test = json!({"repo":"demo","notify_parts":{"issue":39},"status":"paused"});
        assert!(input.active(&test));
        let mut queue = json!({"asks":[{"pr":40,"head":input.head}]});
        assert!(!input.landing(&queue));
        queue["asks"][0]["under_way"] = json!(true);
        assert!(input.landing(&queue));
    }

    #[tokio::test(start_paused = true)]
    async fn only_an_unarmed_attempt_can_be_retired_without_roles() -> Result<()> {
        let bus = Bus::test_bus();
        let input = offers(&bus, &offer(&bus)).pop().unwrap();
        let flight = "doc.bridge.following.demo.40";
        let activity = ActivityDocs::default();
        let mut row = json!(input);
        row["host"] = json!(bus.host()?);
        row["offer_revision"] = json!(31);
        row["prepared"] = json!(true);
        let saved = bus.hub.doc_create(flight, row.clone()).await?;
        let roles = PathBuf::new();
        input.apply(&bus, None, roles, &activity, None).await?;
        assert!(bus.hub.doc_get(flight).await?.is_none());
        row["prepared"] = json!(false);
        let late = bus.hub.doc_update(flight, row.clone(), saved).await;
        assert!(late.is_err());
        bus.hub.doc_create(flight, row).await?;
        let failed = input.apply(&bus, None, PathBuf::new(), &activity, None);
        assert!(failed.await.unwrap_err().is::<chores::NotStarted>());
        assert!(bus.hub.doc_get(flight).await?.is_some());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn saved_conflict_replays_without_a_live_offer_or_roles() -> Result<()> {
        let bus = Bus::test_bus();
        let input = offers(&bus, &offer(&bus)).pop().unwrap();
        let result = json!({"outcome":"conflict","paths":["src/lib.rs"],"causes":[input.main]});
        let old = json!({"last_push":42});
        let now = bus.hub.clock().now();
        let row = input.settled(&old, &result, None, now)?.unwrap();
        assert_eq!(row["last_push"], 42);
        let key = "doc.bridge.follow.demo.40";
        let author = input.worker("impl");
        assert!(!blocked(&bus, &author, None).await?);
        let at = bus.hub.doc_create(key, row.clone()).await?;
        let flight = "doc.bridge.following.demo.40";
        let mut attempt = json!(input);
        attempt["host"] = json!("old-host");
        bus.hub.doc_create(flight, attempt).await?;
        let pin = input.worker("pin");
        input.deliver(&bus, &pin, key, &row, at).await?;
        assert!(bus.hub.fetch(&input.id(true)).await?.is_none());
        assert!(blocked(&bus, &author, None).await?);
        let activity = ActivityDocs::default();
        for _ in 0..2 {
            input
                .apply(&bus, Some(author.clone()), PathBuf::new(), &activity, None)
                .await?;
        }
        assert!(bus.hub.doc_get(flight).await?.is_none());
        let saved = bus.hub.doc_get(key).await?.unwrap().value;
        assert!(!pending(&saved));
        assert_eq!(saved["paths"], result["paths"]);
        let id = input.id(true);
        let note = bus.hub.fetch(&id).await?.unwrap();
        // Restart with no local knowledge of the delivery.
        let mut restarted = bus.clone();
        restarted.bound = Default::default();
        assert!(blocked(&restarted, &author, Some("fresh")).await?);
        assert!(!blocked(&restarted, &author, Some(&id)).await?);
        let ended = json!({"note":id,"seat":author,"end":{"kind":"turn","turn":"one"}});
        bus.hub.doc_create(&dispatch::note_key(&id), ended).await?;
        assert!(!blocked(&restarted, &author, Some("fresh")).await?);
        assert_eq!(note.env.recipient(), Some(author));
        assert_eq!(note.env.about, Some(input.about(&input.head)));
        assert_eq!(note.body["conflict"]["base"], input.main);
        let text = note.body["text"].as_str().unwrap();
        assert!(text.contains("src/lib.rs") && text.contains(&input.main));
        let mut changed = input;
        changed.head = "e".repeat(40);
        assert_eq!(id, changed.id(true));
        let again = changed.settled(&saved, &result, None, now)?.unwrap();
        assert!(!pending(&again));
        changed.main = "f".repeat(40);
        assert_ne!(id, changed.id(true));
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn pin_ready_survives_takeover_and_timeline_lag() -> Result<()> {
        let (bus, state, hub) = Bus::test_hub();
        let mut input = offers(&bus, &offer(&bus)).pop().unwrap();
        let pin = input.worker("pin");
        let body = json!({"branch":"pins","text":"Pinned"});
        let draft = Draft::new(ways::MADE, body.clone())
            .from_parts(pin.clone(), "pin-updater")
            .about(input.about(&input.head));
        let sent = bus.hub.publish(draft).await?;
        let stamp = utc_stamp(bus.hub.clock().now());
        let timeline = json!({"repo":"demo","issue":39,
            "folded":{"place":sent.place.seq,"id":sent.id},
            "rows":[{"kind":ways::MADE,"place":sent.place.seq,"id":sent.id,
                "state":"WAITING","at":stamp}]});
        let key = "doc.state.timeline.demo.39";
        state.doc_create(key, timeline).await?;
        let mut cursor = Cursor::default();
        let page = input.ready(&bus, &pin, &mut cursor).await?.unwrap();
        let ready = page.ready.unwrap();
        let head = "c".repeat(40);
        let result = json!({"outcome":"pushed","head":head});
        let now = bus.hub.clock().now();
        let row = input
            .settled(&Value::Null, &result, Some(ready), now)?
            .unwrap();
        let journal = "doc.bridge.follow.demo.40";
        let at = bus.hub.doc_create(journal, row.clone()).await?;
        let takeover = input.worker("impl");
        input.deliver(&bus, &takeover, journal, &row, at).await?;
        let event = bus.hub.fetch(&input.id(false)).await?.unwrap();
        assert_eq!(event.env.from_seat(), Some(pin.clone()));
        assert_eq!(event.env.role.as_deref(), Some("pin-updater"));
        assert!(event.env.account.is_none());
        input.head = head;
        let page = input.ready(&bus, &pin, &mut cursor).await?.unwrap();
        let next = page.ready.unwrap();
        assert_eq!(next["source"], event.env.id);
        assert_eq!(next["body"], body);
        hub.remove(&event.place);
        let mut restarted = Cursor::default();
        let snapshot = input.ready(&bus, &pin, &mut restarted).await?.unwrap();
        assert_eq!(snapshot.ready, Some(next));
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_push_projects_the_exact_ready_without_claiming_review_or_gate() -> Result<()> {
        let bus = Bus::test_bus();
        let input = offers(&bus, &offer(&bus)).pop().unwrap();
        let author = input.worker("impl");
        let body = json!({"branch":"topic","text":"Checked","headline":"Moves the branch",
            "rule":{"id":"default","rev":1,"needs":["tested-alone"]},"override":"allow"});
        let draft = Draft::new(ways::MADE, body.clone())
            .from_parts(author.clone(), "implementor")
            .binding("login", "model")
            .about(input.about(&input.head));
        let receipt = bus.hub.publish(draft).await?;
        let mut msg = bus.hub.fetch(&receipt.id).await?.unwrap();
        let ready = input.provenance(&bus, &author, &msg).unwrap();
        let head = "c".repeat(40);
        msg.env.about = Some(input.about(&head));
        assert!(input.provenance(&bus, &author, &msg).is_none());
        let now = bus.hub.clock().now();
        let old = json!({"last_push":17});
        let current = json!({"outcome":"current","head":input.head});
        let row = input
            .settled(&old, &current, Some(ready.clone()), now)?
            .unwrap();
        assert_eq!(row["last_push"], 17);
        assert!(row.get("pending").is_none());
        let stale = json!({"outcome":"stale_head","head":head});
        assert!(input.settled(&old, &stale, None, now)?.is_none());
        let pushed = json!({"outcome":"pushed","head":head});
        let row = input.settled(&old, &pushed, Some(ready), now)?.unwrap();
        let key = "doc.bridge.follow.demo.40";
        let at = bus.hub.doc_create(key, row.clone()).await?;
        input.deliver(&bus, &author, key, &row, at).await?;
        let projected = bus.hub.fetch(&input.id(false)).await?.unwrap();
        assert_eq!(projected.env.about, Some(input.about(&head)));
        assert_eq!(projected.env.from_seat(), Some(author));
        assert_eq!(projected.env.account, msg.env.account);
        assert_eq!(projected.body, body);
        assert_eq!(bus.hub.events_tail().await?.seq, receipt.place.seq + 1);
        Ok(())
    }
}
