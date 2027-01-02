//! Watch notifications only schedule a look. The live offer under the
//! exclusive tree lock authorizes roles. The settled row is also an outbox.
use super::*;
use bindings::list;
use kit::hub::{Seat, key_token};
use sha2::{Digest, Sha256};
use tokio::sync::OnceCell;

const SUFFIX: u64 = 64;
const OFFERS: &str = "doc.coordinator.follow.";
const JOURNAL: &str = "doc.bridge.follow.";
const CHECK: &str = "cmd.roles.follow-check.v1";
const FLIGHT: &str = "doc.bridge.following.";

async fn closed() -> kit::hub::Result<Doc> {
    Err(kit::HubError::Invalid("follow watch closed".into()))
}

// Health comes from durable records so an unavailable checker stays
// visible after a restart, even before the next recovery pass.
pub(super) async fn health(bus: &Bus) -> Result<Option<kit::Check>> {
    let mut waiting = Vec::new();
    for doc in documents(&*bus.hub, FLIGHT, DOC_READS).await? {
        if doc.value["host"] == bus.host()?
            && doc.value["prepared"] != true
            && doc.value.get("observed").is_none()
        {
            let input = Input::saved(&doc).context("invalid follow attempt")?;
            waiting.push(format!("{}#{}", input.repo, input.pr));
        }
    }
    Ok((!waiting.is_empty()).then(|| {
        kit::Check::warn(
            "follow-check",
            format!("Cannot confirm a push for {}", waiting.join(", ")),
            "Check roles and forge access on the author host. Recovery retries automatically.",
        )
    }))
}

fn pr_closed(doc: &Doc) -> bool {
    doc.value["closed"] == true || !doc.value["landed"].is_null()
}

fn pending(row: &Value) -> bool {
    row.get("pending").is_some() || (row["conflict"] == true && row["sent"].is_null())
}

// Sent conflicts can outlive the input occupying the public journal.
// Carry only their note IDs, and discard each once it ends or moves.
async fn outstanding(bus: &Bus, doc: &Doc) -> Result<Vec<String>> {
    let input = Input::saved(doc).context("invalid follow journal")?;
    let seat = json!(input.worker("impl"));
    let mut ids = Vec::new();
    let mut candidates = list(&doc.value, "priority").to_vec();
    let mut unsent = None;
    if doc.value["conflict"] == true {
        let current = input.id(true);
        candidates.push(json!(current));
        if doc.value["sent"].is_null() {
            unsent = Some(current);
        }
    }
    for candidate in candidates {
        let id = candidate.as_str().context("invalid conflict note id")?;
        let note = bus.hub.doc_get(&dispatch::note_key(id)).await?;
        if let Some(note) = note
            && (!note.value["end"].is_null() || note.value["seat"] != seat)
        {
            continue;
        }
        if unsent.as_deref() == Some(id) || bus.hub.fetch(id).await?.is_some() {
            ids.push(id.to_owned());
        }
    }
    Ok(ids)
}

async fn archive(bus: &Bus, doc: &Doc, next: &mut Value) -> Result<()> {
    let prior = Input::saved(doc).context("invalid saved follow")?;
    let key = format!("doc.bridge.followed.{}", prior.id(false));
    if bus.hub.doc_get(&key).await?.is_none() {
        bus.hub.doc_create(&key, json!(prior)).await?;
    }
    let ids = outstanding(bus, doc).await?;
    if !ids.is_empty() {
        next["priority"] = json!(ids);
    }
    Ok(())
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
    let relevant = |row: &Value| {
        row["issue"] == *issue && (row["conflict"] == true || row["priority"].is_array())
    };
    let mut rows = Vec::new();
    match bus.bound.conflicts.get_or_try_init(hold).await {
        Ok(held) => {
            let docs = held.newest().await?;
            for (name, doc) in docs.range(prefix.clone()..) {
                if !name.starts_with(&prefix) {
                    break;
                }
                if relevant(&doc.value) {
                    rows.push(doc.clone());
                }
            }
        }
        Err(kit::HubError::Invalid(_)) => {
            for doc in documents(&*bus.hub, &prefix, DOC_READS).await? {
                if relevant(&doc.value) {
                    rows.push(Arc::new(doc));
                }
            }
        }
        Err(error) => return Err(error.into()),
    }
    let mut waiting = false;
    for doc in rows {
        for id in outstanding(bus, &doc).await? {
            if taking == Some(id.as_str()) {
                return Ok(false);
            }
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
    scans: tokio::task::JoinSet<Result<Option<Scanned>>>,
    scanned: Option<Scanned>,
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
        let doc = tokio::select! {
            Some(done) = self.scans.join_next() => {
                match done {
                    Ok(Ok(scan)) => self.scanned = scan,
                    Ok(Err(error)) => tracing::warn!("follow deferred: {error:#}"),
                    Err(error) => tracing::warn!("follow interrupted: {error}"),
                }
                return Ok(());
            }
            next = stream.next() => next.context("follow watch ended")??,
        };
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
        let scanned = self.scanned.take();
        if bridge.state.stopped || bridge.bus.stopping() {
            return;
        }
        let bus = bridge.bus.direct();
        let mut work = Vec::new();
        if let Some(scan) = scanned
            && !bridge.state.invalid
        {
            let checked = Some((scan.author, scan.snapshot));
            work.push((scan.input, false, false, checked));
        }
        for key in std::mem::take(&mut self.due) {
            let Some(doc) = self.docs.get(&key) else {
                continue;
            };
            if key.starts_with(JOURNAL) || key.starts_with(FLIGHT) {
                if let Some(input) = Input::saved(doc) {
                    let recovery = key.starts_with(FLIGHT) && doc.value["host"] == bridge.opts.host;
                    work.push((input, true, recovery, None));
                }
            } else if !bridge.state.invalid {
                for input in offers(&bus, doc) {
                    work.push((input, false, false, None));
                }
            }
        }
        if work.is_empty() {
            return;
        }
        let trees = bridge.trees().await;
        let opts = &bridge.opts;
        for (input, replay, recovery, scanned) in work {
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
            // Scans return to this loop for a fresh view of all tree users,
            // the serving binding, idle checks and holds before reservation.
            let cursor = self.cursors.entry(tree.clone()).or_default().clone();
            let bus = bus.clone();
            let mut snapshot = match scanned {
                Some((seat, snapshot)) if author.as_ref() == Some(&seat) => Some(snapshot),
                Some(_) => continue,
                None if replay => None,
                None => {
                    self.scans.spawn(input.scan(bus, author, cursor));
                    continue;
                }
            };
            // No await between the local eligibility checks and the lock
            // that Admission::hold shares for the whole turn.
            let lock = match lock::alone(&opts.data_dir, &tree) {
                Ok(Some(lock)) => lock,
                Ok(None) => continue,
                Err(error) => {
                    tracing::warn!("cannot reserve {tree}: {error}");
                    continue;
                }
            };
            let roles = (opts.roles.clone(), bridge.state.tuning.tree_limit_s);
            let activity = self.activity.clone();
            self.scans.spawn(async move {
                if let (Some(seat), Some(page)) = (&author, &mut snapshot)
                    && !input.refresh(&bus, seat, page).await?
                {
                    // Resume promptly outside the reservation if the suffix
                    // grew too large or has a gap requiring timeline evidence.
                    drop(lock);
                    return input.scan(bus, author, cursor).await;
                }
                let lock = Arc::new(lock);
                input
                    .apply(
                        &bus,
                        author,
                        (roles.0, roles.1, Some(lock.clone())),
                        &activity,
                        snapshot,
                    )
                    .await?;
                drop(lock);
                Ok(None)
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
    // Last missing EVT place. Only evidence at or beyond it can rule
    // out a newer Ready for this task.
    gap: u64,
}

struct Scanned {
    input: Input,
    author: Seat,
    snapshot: Snapshot,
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
        let number = number.split('.').next()?;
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

    async fn scan(
        self,
        bus: Bus,
        author: Option<Seat>,
        cursor: Arc<tokio::sync::Mutex<Cursor>>,
    ) -> Result<Option<Scanned>> {
        let Ok(mut cursor) = cursor.try_lock() else {
            return Ok(None);
        };
        let author = author.context("missing author")?;
        let snapshot = self.ready(&bus, &author, &mut cursor).await?;
        Ok(snapshot.map(|snapshot| Scanned {
            input: self,
            author,
            snapshot,
        }))
    }

    // Read outside the reservation. A task can be idle through many EVT
    // pages. Remember missing places even after advancing the cursor.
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
            cursor.gap = 0;
            cursor.folded = folded.map_or(0, |row| row.place);
            cursor.latest = msg;
            cursor.through = line.through;
        }
        cursor.through = cursor.through.max(line.through);
        loop {
            let tail = bus.hub.events_tail().await?.seq;
            while cursor.through < tail {
                let end = tail.min(cursor.through.saturating_add(4096));
                self.advance(bus, cursor, end).await?;
                tokio::task::yield_now().await;
            }
            if bus.hub.events_tail().await?.seq <= tail.saturating_add(SUFFIX) {
                break;
            }
        }
        let tail = cursor.through;
        let latest = cursor.latest.as_ref();
        let mut ready = latest.and_then(|msg| self.provenance(bus, author, msg));
        let mut covered = line.through;
        if let Some(msg) = latest
            && ready.is_some()
        {
            covered = covered.max(msg.place.seq);
        }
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
                covered = covered.max(place);
            }
        }
        if cursor.gap > covered {
            return Ok(None);
        }
        Ok(Some(Snapshot {
            through: tail,
            ready,
        }))
    }

    async fn advance(&self, bus: &Bus, cursor: &mut Cursor, end: u64) -> Result<()> {
        let kinds = [ways::MADE.to_owned()];
        let page = feed::range(bus.hub.as_ref(), &kinds, cursor.through, end).await?;
        if let Some(&(_, last)) = page.gaps.last() {
            cursor.gap = cursor.gap.max(last);
        }
        for msg in page.events {
            if let Some(about) = &msg.env.about
                && about.repo.as_ref() == Some(&self.repo)
                && about.issue == Some(self.issue)
            {
                cursor.latest = Some(msg);
            }
        }
        cursor.through = end;
        Ok(())
    }

    // The tree is now reserved. Read only the short suffix since paging.
    // Events for other tasks do not invalidate the earlier snapshot.
    async fn refresh(&self, bus: &Bus, author: &Seat, snapshot: &mut Snapshot) -> Result<bool> {
        let tail = bus.hub.events_tail().await?.seq;
        if tail < snapshot.through || tail - snapshot.through > SUFFIX {
            return Ok(false);
        }
        let mut suffix = Cursor {
            through: snapshot.through,
            ..Default::default()
        };
        self.advance(bus, &mut suffix, tail).await?;
        if let Some(msg) = suffix.latest {
            snapshot.ready = self.provenance(bus, author, &msg);
            if snapshot.ready.is_some() && msg.place.seq > suffix.gap {
                suffix.gap = 0;
            }
        }
        snapshot.through = tail;
        Ok(suffix.gap == 0)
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
        roles: (PathBuf, u32, Option<Arc<FileLock>>),
        offer: Option<Revision>,
    ) -> Result<Value> {
        let mut request = json!(self);
        let (command, contract) = if let Some(revision) = offer {
            request["offer_revision"] = json!(revision.0);
            ("follow", "cmd.roles.follow.v1")
        } else {
            ("follow-check", CHECK)
        };
        let args = [command];
        let failure = format!("roles {command} failed");
        let result = chores::request_json(
            bus,
            chrono::Duration::seconds(roles.1.into()),
            roles.0,
            &args,
            &request,
            &failure,
            roles.2,
        )
        .await?;
        bus.check(
            contract,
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

    // A branch move after a negative check can be a delayed push. Keep
    // both author seats' turn identities so a takeover counts as well.
    async fn turns(&self, bus: &Bus) -> Result<Value> {
        let mut turns = json!({});
        for role in ["impl", "pin"] {
            let name = seat::key(&self.worker(role))?;
            if let Some(doc) = bound::readable(bus, &name).await? {
                let last = list(&doc.value, "turns").last();
                if let Some(turn) = last {
                    turns[role] = turn["id"].clone();
                }
            }
        }
        Ok(turns)
    }

    async fn state_pr(&self, bus: &Bus) -> Result<Option<Doc>> {
        let token = key_token(&self.repo).map_err(anyhow::Error::msg)?;
        let key = format!("doc.state.pr.{token}.{}", self.pr);
        let doc = bus.hub.doc_get(&key).await?;
        let ours = |d: &Doc| d.value["repo"] == self.repo && d.value["number"] == self.pr;
        Ok(doc.filter(ours))
    }

    // A negative proof ends the attempt. Keep its evidence under a
    // separate key so a fresh offer can compete for the vacant PR slot.
    async fn remember(
        &self,
        bus: &Bus,
        flight: &str,
        doc: &Doc,
        head: &Value,
        before: Option<&Doc>,
    ) -> Result<()> {
        let key = format!("{flight}.{}", self.id(false));
        let mut row = doc.value.clone();
        row["observed"] = head.clone();
        // State may already lag the forge. Only the pre-check snapshot
        // can distinguish that lag from a push arriving during the check.
        if let Some(pr) = before {
            row["state_head"] = pr.value["head"].clone();
            row["state_revision"] = json!(pr.revision.0);
        }
        if row.get("turns").is_none() {
            row["turns"] = self.turns(bus).await?;
        }
        let old = bus.hub.doc_get(&key).await?;
        bus.put(&key, row, old.map(|d| d.revision)).await?;
        Ok(())
    }

    async fn forget_pair(&self, bus: &Bus, flight: &str) -> Result<()> {
        let key = format!("{flight}.{}", self.id(false));
        if let Some(pair) = bus.hub.doc_get(&key).await? {
            bus.hub.doc_delete(&key, pair.revision).await?;
        }
        Ok(())
    }

    // Reserve the same PR slot for a late check before any fresh offer
    // for the changed head. A crash after reservation repeats only a check.
    async fn late(&self, bus: &Bus, flight: &str, state: &Doc) -> Result<bool> {
        let pr = &state.value;
        let mut due = false;
        let prefix = format!("{flight}.");
        let pairs = scan_documents(&*bus.hub, &prefix, DOC_READS).await?;
        tokio::pin!(pairs);
        while let Some(doc) = pairs.try_next().await? {
            let input = Self::saved(&doc).context("invalid retained follow pair")?;
            let key = doc.name;
            if pr_closed(state) || doc.value["turns"] != input.turns(bus).await? {
                bus.hub.doc_delete(&key, doc.revision).await?;
                continue;
            }
            let baseline = doc.value["state_revision"].as_u64().unwrap_or_default();
            if !pr["head"].is_string()
                || state.revision.0 <= baseline
                || pr["head"] == doc.value["state_head"]
            {
                continue;
            }
            if pr["head"] == doc.value["observed"] {
                // With no pre-check state, only a first head matching
                // the remote observation can safely become the baseline.
                let mut row = doc.value;
                row["state_head"] = pr["head"].clone();
                row["state_revision"] = json!(state.revision.0);
                bus.hub.doc_update(&key, row, doc.revision).await?;
                continue;
            }
            due = true;
            if doc.value["host"] != bus.host()? || input.issue != self.issue {
                continue;
            }
            // The watcher that won the reservation may be for a different
            // retained pair of this PR. Promote the due pair itself.
            let mut row = doc.value;
            row.as_object_mut().unwrap().remove("observed");
            row["recheck"] = json!(true);
            bus.hub.doc_create(flight, row).await?;
            bus.hub.doc_delete(&key, doc.revision).await?;
            break;
        }
        Ok(due)
    }

    async fn apply(
        &self,
        bus: &Bus,
        author: Option<Seat>,
        roles: (PathBuf, u32, Option<Arc<FileLock>>),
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
            input.forget_pair(bus, &flight).await?;
        }
        let state = self.state_pr(bus).await?;
        let closed = state.as_ref().is_some_and(pr_closed);
        if started.is_none()
            && let Some(pr) = &state
            && self.late(bus, &flight, pr).await?
        {
            // The watch can run while this same reservation is still held.
            // Handle a promoted pair here before releasing the reservation.
            started = bus.hub.doc_get(&flight).await?;
            if started.is_none() {
                return Ok(());
            }
        }
        let selected = if let Some(doc) = &started {
            // Before the compare-and-set to armed, no command may start.
            if doc.value["prepared"] == true || closed {
                bus.hub.doc_delete(&flight, doc.revision).await?;
                return Ok(());
            }
            let input = Self::saved(doc).context("invalid follow attempt")?;
            if input.issue != self.issue || doc.value["host"] != bus.host()? {
                return Ok(());
            }
            if doc.value["recheck"] == true {
                input.forget_pair(bus, &flight).await?;
            }
            input
        } else {
            if closed || old.as_ref().and_then(Self::saved).as_ref() == Some(self) {
                return Ok(());
            }
            self.clone()
        };
        let attempt = format!("doc.bridge.followed.{}", selected.id(false));
        if started.is_none() && bus.hub.doc_get(&attempt).await?.is_some() {
            return Ok(());
        }
        let (saved, offer, ready, last) = if let Some(doc) = &started {
            // A remote push can precede both the PR update and our journal
            // write. Neither today's head nor today's offer proves its fate.
            let row = &doc.value;
            let ready = row.get("ready").filter(|r| !r.is_null()).cloned();
            let last = row["last_push"].as_u64();
            // Even a still-live offer cannot authorize a retry until the
            // read-only check has accounted for this armed attempt.
            (doc.revision, None, ready, last)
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
            row["turns"] = self.turns(bus).await?;
            let saved = bus.hub.doc_create(&flight, row.clone()).await?;
            row["prepared"] = json!(false);
            let armed = bus.hub.doc_update(&flight, row, saved).await?;
            // Arming fences only this record. The offer can change while
            // that write is outstanding. No child exists on either refusal.
            let live = self.authorized(bus, author, &token, activity).await;
            if !matches!(&live, Ok(Some(pair)) if *pair == (at, last)) {
                bus.hub.doc_delete(&flight, armed).await?;
                return live.map(|_| ());
            }
            (armed, Some(at), ready, last)
        };
        let result = match selected.invoke(bus, roles, offer).await {
            Err(error) if offer.is_some() && error.is::<chores::NotStarted>() => {
                bus.hub.doc_delete(&flight, saved).await?;
                return Err(error);
            }
            // A refusal or an unreadable reply leaves the exact armed
            // revision intact for health and the next read-only check.
            result => result?,
        };
        if let Some(doc) = &started
            && result["outcome"] == "not_pushed"
        {
            if doc.value["recheck"] != true {
                let head = &result["head"];
                selected
                    .remember(bus, &flight, doc, head, state.as_ref())
                    .await?;
            }
            bus.hub.doc_delete(&flight, saved).await?;
            return Ok(());
        }
        let now = bus.hub.clock().now();
        let Some(mut row) = selected.settled(previous, &result, ready, now)? else {
            // A classified stale input is spent, but is no settled merge.
            bus.hub.doc_create(&attempt, result).await?;
            bus.hub.doc_delete(&flight, saved).await?;
            return Ok(());
        };
        if row["last_push"].is_null() {
            row["last_push"] = json!(last);
        }
        // Every replacement, including a recovered push, preserves the
        // displaced input before the journal compare-and-set.
        if let Some(doc) = &old {
            archive(bus, doc, &mut row).await?;
        }
        bus.check("doc.bridge.follow.v1", &row)?;
        let at = bus.put(&key, row.clone(), old.map(|d| d.revision)).await?;
        selected.forget_pair(bus, &flight).await?;
        bus.hub.doc_delete(&flight, saved).await?;
        if pending(&row)
            && let Some(author) = author
        {
            selected.deliver(bus, &author, &key, &row, at).await?;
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

    /// No command of roles starts here.
    fn without_roles() -> (Bus, Arc<dyn Hub>) {
        let (bus, state) = Bus::test_with_state();
        let none = |_: &str, _: &Value| Err(std::io::ErrorKind::NotFound.into());
        bus.bound.sessions.play(Arc::new(none));
        (bus, state)
    }

    #[test]
    fn follow_check_examples_require_a_complete_pair_and_proof() -> Result<()> {
        let bus = Bus::test_bus();
        let dir = "../../contracts/roles/cmd.roles.follow-check.v1.examples";
        for (group, accepted) in [("ok", true), ("bad", false)] {
            for file in std::fs::read_dir(format!("{dir}/{group}"))? {
                let path = file?.path();
                let value = serde_json::from_slice(&std::fs::read(&path)?)?;
                assert_eq!(bus.check(CHECK, &value).is_ok(), accepted, "{path:?}");
            }
        }
        Ok(())
    }

    #[test]
    fn follow_and_turn_admission_exclude_each_other_in_both_orders() -> Result<()> {
        let data = tempfile::tempdir()?;
        let locks = lock::SeatLocks::default();
        let tree = "host-a=demo=39";
        let admit = || locks.turn(data.path(), tree, "host-a=demo=39=write");
        let turn = admit()?.unwrap();
        assert!(lock::alone(data.path(), tree)?.is_none());
        drop(turn);
        let follow = lock::alone(data.path(), tree)?.unwrap();
        assert!(admit()?.is_none());
        drop(follow);
        assert!(admit()?.is_some());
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
    async fn an_unknown_attempt_stays_visible_until_the_pr_closes() -> Result<()> {
        let (bus, state) = without_roles();
        let input = offers(&bus, &offer(&bus)).pop().unwrap();
        let flight = "doc.bridge.following.demo.40";
        let activity = ActivityDocs::default();
        let mut row = json!(input);
        row["host"] = json!(bus.host()?);
        row["offer_revision"] = json!(31);
        row["prepared"] = json!(true);
        let saved = bus.hub.doc_create(flight, row.clone()).await?;
        let roles = PathBuf::new();
        input
            .apply(
                &bus,
                None,
                (roles, Tuning::default().tree_limit_s, None),
                &activity,
                None,
            )
            .await?;
        assert!(bus.hub.doc_get(flight).await?.is_none());
        row["prepared"] = json!(false);
        let late = bus.hub.doc_update(flight, row.clone(), saved).await;
        assert!(late.is_err());
        bus.hub.doc_create(flight, row).await?;
        let armed = bus.hub.doc_get(flight).await?.unwrap();
        let failed = input.apply(
            &bus,
            None,
            (PathBuf::new(), Tuning::default().tree_limit_s, None),
            &activity,
            None,
        );
        assert!(failed.await.unwrap_err().is::<chores::NotStarted>());
        let held = bus.hub.doc_get(flight).await?.unwrap();
        assert_eq!(held.revision, armed.revision);
        assert_eq!(held.value, armed.value);
        let warning = health(&bus).await?.unwrap();
        assert!(warning.detail.contains("demo#40"));
        let data = tempfile::tempdir()?;
        let (mut bridge, _) = service::tests::maintenance().await;
        bridge.opts.data_dir = data.path().into();
        let task = json!({"repo":input.repo,"issue":input.issue});
        let tree = seat::task_tree(&task, &bridge.opts.host).unwrap();
        let admission = bridge.trees().await.admission(&seat::author(&task), &[]);
        let reservation = Arc::new(lock::alone(data.path(), &tree)?.unwrap());
        let (release, wait) = tokio::sync::oneshot::channel();
        let (first, expired) = tokio::sync::oneshot::channel();
        let cleanup = tokio::spawn(chores::keep_reserved(
            (reservation, bus.bound.sessions.register()?),
            first,
            async { anyhow::bail!("cleanup expired") },
            async {
                wait.await.unwrap();
            },
        ));
        assert!(expired.await?.is_err());
        let pr = json!({"repo":"demo","number":40,"head":input.head,"closed":true});
        state.doc_create("doc.state.pr.demo.40", pr).await?;
        let roles = PathBuf::new();
        input
            .apply(
                &bus,
                None,
                (roles, Tuning::default().tree_limit_s, None),
                &activity,
                None,
            )
            .await?;
        assert!(bus.hub.doc_get(flight).await?.is_none());
        assert!(health(&bus).await?.is_none());
        assert!(admission.hold(&bus).await.is_none());
        release.send(()).unwrap();
        cleanup.await?;
        assert!(admission.hold(&bus).await.unwrap().tree.is_some());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn first_pair_can_check_the_second_after_a_real_head_change() -> Result<()> {
        let (bus, state) = without_roles();
        let mut first = offers(&bus, &offer(&bus)).pop().unwrap();
        let mut second = first.clone();
        second.main = "f".repeat(40);
        if first.id(false) > second.id(false) {
            std::mem::swap(&mut first, &mut second);
        }
        let flight = "doc.bridge.following.demo.40";
        let key = "doc.state.pr.demo.40";
        let intermediate = "b".repeat(40);
        let remote = "c".repeat(40);
        let moved = "d".repeat(40);
        let mut pr = json!({"repo":"demo","number":40,"head":intermediate});
        let at = state.doc_create(key, pr.clone()).await?;
        let before = first.state_pr(&bus).await?;
        for (input, observed) in [(&first, &moved), (&second, &remote)] {
            let mut doc = offer(&bus);
            doc.value = json!(input);
            doc.value["host"] = json!(bus.host()?);
            let head = json!(observed);
            input
                .remember(&bus, flight, &doc, &head, before.as_ref())
                .await?;
        }

        // Neither the stale intermediate head nor a newer revision with
        // that same head is evidence of a move after the negative check.
        let activity = ActivityDocs::default();
        let run = || {
            first.apply(
                &bus,
                None,
                (PathBuf::new(), Tuning::default().tree_limit_s, None),
                &activity,
                None,
            )
        };
        run().await?;
        pr["draft"] = json!(true);
        let at = state.doc_update(key, pr.clone(), at).await?;
        run().await?;
        assert!(bus.hub.doc_get(flight).await?.is_none());

        // The first pair matches the new head. The second must reach the
        // checker even though the first pair won the tree reservation.
        pr["head"] = json!(moved);
        state.doc_update(key, pr, at).await?;
        assert!(run().await.unwrap_err().is::<chores::NotStarted>());
        let armed = bus.hub.doc_get(flight).await?.unwrap();
        assert_eq!(Input::saved(&armed), Some(second));
        assert_eq!(armed.value["recheck"], true);
        let retained = format!("{flight}.{}", first.id(false));
        assert!(bus.hub.doc_get(&retained).await?.is_some());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_batch_still_promotes_a_due_pair_before_a_bad_row() -> Result<()> {
        let (bus, _, hub) = Bus::test_hub();
        let input = offers(&bus, &offer(&bus)).pop().unwrap();
        let flight = "doc.bridge.following.demo.40";
        let mut pair = offer(&bus);
        pair.value = json!(input);
        pair.value["host"] = json!(bus.host()?);
        input
            .remember(&bus, flight, &pair, &json!("old"), None)
            .await?;
        let bad = format!("{flight}.z");
        let gone = format!("{flight}.zz");
        bus.hub.doc_create(&bad, json!({})).await?;
        let at = bus.hub.doc_create(&gone, json!({})).await?;
        let listed = hub.gate(&format!("keys:{flight}."));
        let mut state = offer(&bus);
        state.value = json!({"head":"new"});
        let late = input.late(&bus, flight, &state);
        tokio::pin!(late);
        tokio::select! {
            () = listed.reached() => {}
            _ = &mut late => panic!("missed the retained pair listing"),
        }
        bus.hub.doc_delete(&gone, at).await?;
        listed.open();
        assert!(late.await?);
        let promoted = bus.hub.doc_get(flight).await?.unwrap();
        assert_eq!(Input::saved(&promoted).as_ref(), Some(&input));
        assert_eq!(promoted.value["recheck"], true);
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
                .apply(
                    &bus,
                    Some(author.clone()),
                    (PathBuf::new(), Tuning::default().tree_limit_s, None),
                    &activity,
                    None,
                )
                .await?;
        }
        assert!(bus.hub.doc_get(flight).await?.is_none());
        let saved = bus.hub.doc_get(key).await?.unwrap().value;
        assert!(!pending(&saved));
        assert_eq!(saved["paths"], result["paths"]);
        let id = input.id(true);
        let note = bus.hub.fetch(&id).await?.unwrap();
        // A recovered push displaces the conflict before the worker takes it.
        let conflict = bus.hub.doc_get(key).await?.unwrap();
        let mut recovered = input.clone();
        recovered.main = "f".repeat(40);
        let push = json!({"outcome":"pushed","head":"c".repeat(40)});
        let mut next = recovered.settled(&saved, &push, None, now)?.unwrap();
        archive(&bus, &conflict, &mut next).await?;
        bus.hub.doc_update(key, next, conflict.revision).await?;
        let prior = format!("doc.bridge.followed.{}", input.id(false));
        let archived = bus.hub.doc_get(&prior).await?.unwrap();
        assert_eq!(archived.value, json!(input));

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
        let mut snapshot = input.ready(&bus, &pin, &mut restarted).await?.unwrap();
        assert_eq!(snapshot.ready, Some(next));
        // A receipt covers its own expired place, never a later hole.
        let newer = Draft::new(ways::MADE, body.clone())
            .from_parts(pin.clone(), "pin-updater")
            .about(input.about(&input.head));
        let other = Draft::new("evt.bridge.seat", json!({}));
        bus.hub.publish(other).await?;
        assert!(input.refresh(&bus, &pin, &mut snapshot).await?);
        let missing = bus.hub.publish(newer.clone()).await?;
        hub.remove(&missing.place);
        assert!(!input.refresh(&bus, &pin, &mut snapshot).await?);
        for _ in 0..2 {
            let page = input.ready(&bus, &pin, &mut restarted).await?;
            assert!(page.is_none());
        }
        let mut cold = Cursor::default();
        assert!(input.ready(&bus, &pin, &mut cold).await?.is_none());
        let last = bus.hub.publish(newer).await?;
        let page = input.ready(&bus, &pin, &mut restarted).await?.unwrap();
        assert_eq!(page.ready.unwrap()["source"], last.id);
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
