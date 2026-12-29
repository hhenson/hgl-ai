//! Watch notifications only schedule a look. The live offer under the
//! exclusive tree lock authorizes roles. The settled row is also an outbox.
use super::*;
use bindings::list;
use kit::hub::{Seat, key_token};
use sha2::{Digest, Sha256};
use tokio::sync::OnceCell;

const OFFERS: &str = "doc.coordinator.follow.";
const JOURNAL: &str = "doc.bridge.follow.";

async fn closed() -> kit::hub::Result<Doc> {
    Err(kit::HubError::Invalid("follow watch closed".into()))
}

fn pending(row: &Value) -> bool {
    row.get("pending").is_some() || (row["conflict"] == true && row["sent"].is_null())
}

#[derive(Default)]
pub(super) struct Watch {
    stream: Option<kit::Revisions>,
    failed: bool,
    docs: BTreeMap<String, Doc>,
    due: std::collections::BTreeSet<String>,
    jobs: tokio::task::JoinSet<()>,
    activity: Arc<ActivityDocs>,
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
            let both = futures::stream::select(offers, saved);
            self.stream = Some(Box::pin(both));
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
            if key.starts_with(JOURNAL) {
                if let Some(input) = Input::saved(doc) {
                    work.push((input, true));
                }
            } else if !bridge.state.invalid {
                work.extend(offers(&bus, doc).into_iter().map(|input| (input, false)));
            }
        }
        if work.is_empty() {
            return;
        }
        let trees = bridge.trees().await;
        let opts = &bridge.opts;
        for (input, replay) in work {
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
            let Some(author) = author else { continue };
            let tree = seat::tree(&author, &opts.host).unwrap();
            if trees.others(&tree, &[]) != bound::Tree::Free {
                continue;
            }
            // Admission::hold takes this same file shared for the whole turn.
            let lock = match lock::alone(&opts.data_dir, &tree) {
                Ok(Some(lock)) => lock,
                Ok(None) => continue,
                Err(error) => {
                    tracing::warn!("cannot reserve {tree}: {error}");
                    continue;
                }
            };
            let bus = bus.clone();
            let roles = opts.roles.clone();
            let activity = self.activity.clone();
            self.jobs.spawn(async move {
                let _lock = lock;
                if let Err(error) = input.apply(&bus, author, roles, &activity, replay).await {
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
            if held.newest().await?.values().any(|doc| {
                let row = &doc.value;
                row["repo"] == input.repo
                    && (row["head"] == input.head
                        || row["notify_parts"]["issue"] == input.issue
                        || row["pr"] == input.pr)
                    && matches!(row["status"].as_str(), Some("queued" | "running"))
            }) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl Input {
    fn saved(doc: &Doc) -> Option<Self> {
        let (token, number) = doc.name.strip_prefix(JOURNAL)?.split_once('.')?;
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

    // Use the latest Ready only. A headline on the task or a result on
    // another head cannot establish provenance for this push.
    async fn ready(&self, bus: &Bus, author: &Seat, token: &str) -> Result<Option<Value>> {
        let key = format!("doc.state.timeline.{token}.{}", self.issue);
        let Some(first) = bus.hub.doc_get(&key).await? else {
            return Ok(None);
        };
        let parts = first.value["parts"].as_u64().unwrap_or(1);
        for n in (1..=parts).rev() {
            let tail;
            let part = if n == 1 {
                &first.value
            } else {
                let name = format!("{key}.{n}");
                tail = bus.hub.doc_get(&name).await?.context("timeline gap")?;
                &tail.value
            };
            ensure!(
                part["repo"] == self.repo && part["issue"] == self.issue,
                "wrong task timeline"
            );
            for row in list(part, "rows").iter().rev() {
                if row["kind"] != ways::MADE {
                    continue;
                }
                let id = row["id"].as_str().context("missing Ready id")?;
                let Some(msg) = bus.hub.fetch(id).await? else {
                    return Ok(None);
                };
                return Ok(self.provenance(bus, author, &msg));
            }
        }
        Ok(None)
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
        let source = json!({"body":body,"source":env.id,"role":env.role,
            "account":env.account,"model":env.model});
        Some(source)
    }

    async fn invoke(&self, bus: &Bus, roles: PathBuf, revision: Revision) -> Result<Value> {
        let mut request = json!(self);
        request["offer_revision"] = json!(revision.0);
        let file = tempfile::NamedTempFile::new()?;
        serde_json::to_writer(file.as_file(), &request)?;
        let output = tokio::process::Command::new(roles)
            .args(["follow", "--request"])
            .arg(file.path())
            .arg("--json")
            .kill_on_drop(true)
            .output()
            .await?;
        ensure!(output.status.success(), "roles follow failed");
        let result: Value = serde_json::from_slice(&output.stdout)?;
        bus.check(
            "cmd.roles.follow.v1",
            &json!({"args":["follow"],"request":request,"exit":0,"result":result}),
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
            Some("current") if result["head"] == self.head => {}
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
        author: Seat,
        roles: PathBuf,
        activity: &ActivityDocs,
        replay: bool,
    ) -> Result<()> {
        let token = key_token(&self.repo).map_err(anyhow::Error::msg)?;
        let key = format!("{JOURNAL}{token}.{}", self.pr);
        let old = bus.hub.doc_get(&key).await?;
        let previous = old.as_ref().map_or(&Value::Null, |d| &d.value);
        if let Some(doc) = &old {
            bus.check("doc.bridge.follow.v1", previous)?;
            if pending(previous) {
                let input = Self::saved(doc).context("invalid saved follow")?;
                if input.issue == self.issue {
                    input
                        .deliver(bus, &author, &key, previous, doc.revision)
                        .await?;
                }
                return Ok(());
            }
            if previous["main"] == self.main && previous["head"] == self.head {
                return Ok(());
            }
        }
        let attempt = format!("doc.bridge.followed.{}", self.id(false));
        if replay || bus.hub.doc_get(&attempt).await?.is_some() {
            return Ok(());
        }
        // Preserve the previous tuple before replacing the public journal.
        if let Some(input) = old.as_ref().and_then(Self::saved) {
            let prior = format!("doc.bridge.followed.{}", input.id(false));
            if bus.hub.doc_get(&prior).await?.is_none() {
                bus.hub.doc_create(&prior, json!(input)).await?;
            }
        }
        let ready = self.ready(bus, &author, &token).await?;
        let live = self.authorized(bus, &author, &token, activity).await?;
        let Some((at, last)) = live else {
            return Ok(());
        };
        let result = self.invoke(bus, roles, at).await?;
        let now = bus.hub.clock().now();
        let Some(mut row) = self.settled(previous, &result, ready, now)? else {
            // A classified stale input is spent, but is no settled merge.
            bus.hub.doc_create(&attempt, result).await?;
            return Ok(());
        };
        if row["last_push"].is_null() {
            row["last_push"] = json!(last);
        }
        bus.check("doc.bridge.follow.v1", &row)?;
        let at = bus.put(&key, row.clone(), old.map(|d| d.revision)).await?;
        if pending(&row) {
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
        if let Some(sent) = bus.hub.fetch(&id).await? {
            let kind = if conflict {
                "note.sendback"
            } else {
                ways::MADE
            };
            ensure!(sent.env.kind == kind, "follow id in use");
        } else if conflict {
            let text = format!(
                "[bridge] Resolve conflicts with main {}\nPaths {}\nCausing commits {}",
                self.main, row["paths"], row["causes"]
            );
            let body = json!({"text":text,"conflict":{"base":self.main}});
            bus.check("note.sendback.v1", &body)?;
            let note = Draft::new("note.sendback", body)
                .id(id)
                .about(self.about(&self.head));
            let sent = bus.hub.send_note_to(author, note).await?;
            let name = seat::key(author)?;
            bus.bound.conflicts.lock().unwrap().insert(name, sent.id);
        } else {
            let ready = &row["pending"];
            let head = row["result"].as_str().context("missing push")?;
            let role = ready["role"].as_str().context("missing role")?;
            let login = seat::Login::of(&seat::key(author)?, ready);
            bus.check("evt.roles.ready.v1", &ready["body"])?;
            let draft = Draft::new(ways::MADE, ready["body"].clone())
                .id(id)
                .about(self.about(head));
            let draft = seat::stamp(draft, &seat::key(author)?, role, login.as_ref())?;
            bus.hub.publish(draft).await?;
        }
        let mut done = row.clone();
        done.as_object_mut().unwrap().remove("pending");
        done["sent"] = json!(self.id(conflict));
        bus.hub.doc_update(key, done, at).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bus() -> Bus {
        let paths = [PathBuf::from("../../contracts")];
        let p = kit::testing::player::Player::new(&paths).unwrap();
        Bus {
            hub: p.connect(&p.identity("bridge")),
            contracts: Arc::new(Mutex::new(p.contracts)),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        }
    }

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
        let bus = bus();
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
        let mut queue = json!({"asks":[{"pr":40,"head":input.head}]});
        assert!(!input.landing(&queue));
        queue["asks"][0]["under_way"] = json!(true);
        assert!(input.landing(&queue));
    }

    #[tokio::test(start_paused = true)]
    async fn saved_conflict_replays_without_a_live_offer_or_roles() -> Result<()> {
        let bus = bus();
        let input = offers(&bus, &offer(&bus)).pop().unwrap();
        let result = json!({"outcome":"conflict","paths":["src/lib.rs"],"causes":[input.main]});
        let old = json!({"last_push":42});
        let now = bus.hub.clock().now();
        let row = input.settled(&old, &result, None, now)?.unwrap();
        assert_eq!(row["last_push"], 42);
        let key = "doc.bridge.follow.demo.40";
        bus.hub.doc_create(key, row).await?;
        let author = input.worker("impl");
        let activity = ActivityDocs::default();
        for _ in 0..2 {
            input
                .apply(&bus, author.clone(), PathBuf::new(), &activity, true)
                .await?;
        }
        let saved = bus.hub.doc_get(key).await?.unwrap().value;
        assert!(!pending(&saved));
        assert_eq!(saved["paths"], result["paths"]);
        let id = input.id(true);
        let note = bus.hub.fetch(&id).await?.unwrap();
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
    async fn only_a_push_projects_the_exact_ready_without_claiming_review_or_gate() -> Result<()> {
        let bus = bus();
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
