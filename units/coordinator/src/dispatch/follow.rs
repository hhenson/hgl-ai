//! A landing changes desired state. Only the bridge can reserve a branch
//! against a turn and act on an offer at the current document revision.
use super::*;
use crate::events::commit;
use std::sync::Arc;

const PREFIX: &str = "doc.coordinator.follow.";

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Follow {
    pub enabled: bool,
    pub interval_seconds: u32,
}

impl Default for Follow {
    fn default() -> Self {
        Self {
            enabled: false,
            interval_seconds: 600,
        }
    }
}

#[derive(Serialize, Deserialize, Default)]
struct Plan {
    repo: String,
    through: At,
    serial: u64,
    scanned: u64,
    enabled: bool,
    landings: Vec<Landing>,
    branches: BTreeMap<u64, Branch>,
}

#[derive(Serialize, Deserialize)]
struct Landing {
    main: String,
    members: BTreeSet<u64>,
    landed: i64,
    elapsed_seconds: Option<i64>,
}

#[derive(Serialize, Deserialize, Default)]
struct Branch {
    issue: u64,
    head: String,
    behind: u64,
    reason: String,
    last_push: Option<i64>,
}

// The bridge keeps the latest successful push time even on a later
// ancestry check or conflict. A result names both sides of the push,
// since state can learn the new head before or after the bridge replies.
#[derive(Deserialize)]
struct Outcome {
    issue: u64,
    main: String,
    head: String,
    result: Option<String>,
    conflict: bool,
    last_push: Option<i64>,
}

impl Plan {
    async fn store(&self, hub: &dyn Hub, key: &str, old: Option<&Doc>) -> Result<()> {
        save(hub, key, old, serde_json::to_value(self)?).await
    }

    fn landed(&mut self, at: At, main: &str, pr: Option<u64>, time: i64) {
        if self.serial != 0 && !at.newer(&self.through) {
            return;
        }
        self.through = at;
        if let Some(known) = self.landings.iter_mut().find(|l| l.main == main) {
            known.members.extend(pr);
            return;
        }
        self.enabled = true;
        self.serial += 1;
        self.landings.push(Landing {
            main: main.into(),
            members: pr.into_iter().collect(),
            landed: time,
            elapsed_seconds: None,
        });
        // Keep recent measurements without losing the count on a branch
        // that has waited through more than this many landings.
        if self.landings.len() > 256 {
            self.landings.remove(0);
        }
        for branch in self.branches.values_mut() {
            branch.behind += 1;
            branch.reason = "settling".into();
        }
    }

    fn finish(&mut self, now: i64) {
        let behind = self
            .branches
            .values()
            .filter(|b| !matches!(b.reason.as_str(), "conflict" | "train"))
            .map(|b| b.behind)
            .max()
            .unwrap_or(0);
        for (age, l) in self.landings.iter_mut().rev().enumerate() {
            if age as u64 >= behind && l.elapsed_seconds.is_none() {
                l.elapsed_seconds = Some((now - l.landed).max(0));
            }
        }
    }
}

impl Branch {
    fn decide(
        &mut self,
        latest: &Landing,
        now: i64,
        settings: Follow,
        busy: Option<&str>,
        outcome: Option<Outcome>,
    ) {
        let outcome = outcome.filter(|o| o.issue == self.issue);
        if let Some(o) = &outcome {
            self.last_push = self.last_push.max(o.last_push);
        }
        let answer = outcome.filter(|o| {
            o.main == latest.main && (o.head == self.head || o.result.as_ref() == Some(&self.head))
        });
        self.reason = if answer
            .as_ref()
            .is_some_and(|o| !o.conflict && o.result.as_deref().is_some_and(commit))
        {
            self.behind = 0;
            "current"
        } else if answer.is_some_and(|o| o.conflict) {
            "conflict"
        } else if let Some(reason) = busy {
            reason
        } else if now < latest.landed.saturating_add(60) {
            "settling"
        } else if self
            .last_push
            .is_some_and(|t| now < t.saturating_add(settings.interval_seconds.into()))
        {
            "interval"
        } else {
            "offer"
        }
        .into();
    }
}

pub(super) async fn record(hub: &dyn Hub, repo: &str, m: &Message) -> Result<()> {
    let key = format!("{PREFIX}{}", token(repo)?);
    let old = hub.doc_get(&key).await?;
    let mut plan = match &old {
        Some(doc) => Plan::deserialize(&doc.value)?,
        None => Plan {
            repo: repo.into(),
            ..Plan::default()
        },
    };
    let main = m.body["merge"]["resulting_main"]
        .as_str()
        .filter(|s| commit(s))
        .context("missing main")?;
    plan.landed(
        At::read(hub, m).await?,
        main,
        m.env.about.as_ref().and_then(|a| a.pr),
        m.accepted_at().unwrap_or(m.env.time).timestamp(),
    );
    // The next member's event can be delayed beyond the settling time.
    if let Some(landing) = plan.landings.last_mut().filter(|l| l.main == main)
        && let Some(rest) = m.body["train_remaining"]["members"].as_array()
    {
        landing
            .members
            .extend(rest.iter().filter_map(|p| p["pr"].as_u64()));
    }
    plan.store(hub, &key, old.as_ref()).await
}

// Index running work only. Queued work follows the current main at start.
#[derive(Clone, Default)]
struct Active<const TEST: bool>(BTreeMap<String, Arc<Doc>>);

impl<const TEST: bool> held::Shape for Active<TEST> {
    const PREFIX: &'static str = if TEST {
        "doc.tester.run."
    } else {
        "doc.builder.build."
    };

    fn change(&mut self, key: &str, _: Option<&Doc>, new: Option<&Arc<Doc>>) -> Result<()> {
        self.0.remove(key);
        if let Some(doc) = new.filter(|d| d.value["status"] == "running") {
            self.0.insert(key.into(), doc.clone());
        }
        Ok(())
    }
}

impl<const TEST: bool> Active<TEST> {
    fn includes(&self, task: &Task, head: &str) -> bool {
        self.0.values().any(|doc| {
            let v = &doc.value;
            v["repo"] == task.repo
                && (v["issue"] == task.issue
                    || v["notify_parts"]["issue"] == task.issue
                    || v["asked"]["request"]["env"]["about"]["issue"] == task.issue
                    || v["head"] == head
                    || v["source_head"] == head)
        })
    }
}

#[derive(Clone, Default)]
struct Outcomes;

impl held::Shape for Outcomes {
    const PREFIX: &'static str = "doc.bridge.follow.";

    fn change(&mut self, _: &str, _: Option<&Doc>, _: Option<&Arc<Doc>>) -> Result<()> {
        Ok(())
    }
}

#[derive(Default)]
struct WorkSets {
    outcomes: held::Set<Outcomes>,
    builds: held::Set<Active<false>>,
    runs: held::Set<Active<true>>,
}

impl WorkSets {
    async fn reconcile(
        &self,
        hub: &dyn Hub,
        kept: &Kept,
        plan: &mut Plan,
        settings: Follow,
    ) -> Result<()> {
        let repo = token(&plan.repo)?;
        let latest = plan.landings.last().context("missing landing")?;
        let superseded = routing::newest_main(hub, &plan.repo)
            .await?
            .is_some_and(|(at, tip)| at.newer(&plan.through) && tip != latest.main);
        let mut train = BTreeSet::new();
        if let Some(queue) = hub.doc_get(&format!("doc.lander.queue.{repo}")).await? {
            ensure!(
                crate::schema::accepts("doc.lander.queue.v1", &queue.value)
                    && queue.value["repo"] == plan.repo,
                "unreadable lander queue"
            );
            for ask in queue.value["asks"].as_array().context("missing asks")? {
                // Only the final member is marked under_way at dispatch.
                // Until membership is explicit, protect the whole queue.
                train.insert(ask["pr"].as_u64().context("missing PR")?);
            }
        }
        let (pulls, _) = kept.sets.pulls.newest(hub).await?;
        let (seats, _) = kept.sets.seats.newest(hub).await?;
        let running: BTreeSet<_> = seats.running().collect();
        let (builds, _) = self.builds.newest(hub).await?;
        let (runs, _) = self.runs.newest(hub).await?;
        let (_, outcomes) = self.outcomes.newest(hub).await?;
        let now = hub.clock().now().timestamp();
        let mut open = BTreeMap::new();
        for pr in pulls.open().filter(|p| p.repo == plan.repo) {
            if plan.landings.iter().any(|l| l.members.contains(&pr.number)) {
                continue;
            }
            let Some(task) = pr
                .task
                .as_ref()
                .filter(|t| t.repo == plan.repo && t.issue != 0)
            else {
                continue;
            };
            let Some(head) = pr.head.as_deref().filter(|h| commit(h)) else {
                continue;
            };
            let mut branch = plan
                .branches
                .remove(&pr.number)
                .filter(|b| b.issue == task.issue)
                .unwrap_or_else(|| Branch {
                    issue: task.issue,
                    behind: plan.serial.saturating_sub(plan.scanned).max(1),
                    ..Branch::default()
                });
            branch.head = head.into();
            // Only a new landing can put a current branch behind again.
            // An author push still updates the observed head above.
            if branch.behind == 0 {
                branch.reason = "current".into();
                open.insert(pr.number, branch);
                continue;
            }
            let busy = if superseded {
                Some("superseded")
            } else if train.contains(&pr.number) {
                Some("train")
            } else if running.contains(task) {
                Some("turn")
            } else if builds.includes(task, head) {
                Some("build")
            } else if runs.includes(task, head) {
                Some("test")
            } else {
                None
            };
            let key = format!("doc.bridge.follow.{repo}.{}", pr.number);
            let outcome = outcomes
                .get(&key)
                .map(|d| Outcome::deserialize(&d.value))
                .transpose()?;
            branch.decide(latest, now, settings, busy, outcome);
            open.insert(pr.number, branch);
        }
        plan.branches = open;
        plan.scanned = plan.serial;
        if now >= latest.landed.saturating_add(60) {
            plan.finish(now);
        }
        Ok(())
    }

    async fn step(
        &self,
        hub: &dyn Hub,
        kept: &Kept,
        key: &str,
        settings: &BTreeMap<String, Follow>,
    ) -> Result<()> {
        let Some(doc) = hub.doc_get(key).await? else {
            return Ok(());
        };
        let mut plan = Plan::deserialize(&doc.value)?;
        let setting = settings.get(&plan.repo).copied().unwrap_or_default();
        if !setting.enabled && plan.enabled {
            plan.enabled = false;
            plan.scanned = plan.serial;
            for b in plan.branches.values_mut() {
                b.reason = "off".into();
            }
        } else if setting.enabled {
            // The measurement can finish before queue members leave.
            // Keep following them through subsequent waits and the reply.
            let pending = plan
                .branches
                .values()
                .any(|b| !matches!(b.reason.as_str(), "current" | "conflict"));
            if !plan.enabled
                || pending
                || plan
                    .landings
                    .last()
                    .is_some_and(|l| l.elapsed_seconds.is_none())
            {
                plan.enabled = true;
                self.reconcile(hub, kept, &mut plan, setting).await?;
            }
        }
        plan.store(hub, key, Some(&doc)).await
    }
}

/// Independent of scheduler job frequency and of event traffic. A concurrent
/// landing wins over a stale scan by revision, retried on the next pass.
pub async fn watch_follow(
    hub: Arc<dyn Hub>,
    tuning: crate::Live,
    kept: Kept,
) -> std::convert::Infallible {
    let mut work = WorkSets::default();
    let clock = hub.clock();
    // Withdraw surviving offers on startup and on switch-off. With no
    // repository enabled, release the held histories and leave the hub idle.
    let mut checked_off = false;
    loop {
        tuning.refresh_from(hub.as_ref()).await;
        let settings = tuning.follow();
        let off = !settings.values().any(|s| s.enabled);
        if off && checked_off {
            clock
                .until(clock.now() + chrono::Duration::seconds(15))
                .await;
            continue;
        }
        checked_off = false;
        match hub.doc_keys(PREFIX).await {
            Ok(keys) => {
                if off {
                    work = WorkSets::default();
                    checked_off = true;
                }
                for key in keys {
                    if let Err(e) = work.step(hub.as_ref(), &kept, &key, &settings).await {
                        checked_off = false;
                        eprintln!("coordinator: follow {key}: {e}");
                    }
                }
            }
            Err(e) => eprintln!("coordinator: follow documents: {e}"),
        }
        clock
            .until(clock.now() + chrono::Duration::seconds(15))
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::hub::memory::MemoryHub;
    use serde_json::json;

    const KEY: &str = "doc.coordinator.follow.demo";

    fn enabled() -> Follow {
        toml::from_str("enabled = true").unwrap()
    }

    fn plan(now: i64) -> Plan {
        let mut plan = Plan {
            repo: "demo".into(),
            ..Plan::default()
        };
        plan.landed(At::of(1, None), &"a".repeat(40), Some(100), now - 60);
        plan
    }

    async fn pulls(hub: &dyn Hub, count: u64) {
        for n in 1..=count {
            hub.doc_create(
                &format!("doc.state.pr.demo.{n}"),
                json!({
                    "repo":"demo","number":n,"head":format!("{n:040x}"),
                    "task":{"repo":"demo","issue":n+50}
                }),
            )
            .await
            .unwrap();
        }
    }

    async fn scan(hub: &dyn Hub) -> Doc {
        // New readers on every pass, as after a stop.
        let settings = BTreeMap::from([("demo".into(), enabled())]);
        WorkSets::default()
            .step(hub, &Kept::default(), KEY, &settings)
            .await
            .unwrap();
        hub.doc_get(KEY).await.unwrap().unwrap()
    }

    #[tokio::test]
    async fn record_uses_resulting_main_and_replay_cannot_reopen_finished_work() {
        let (bus, clock) = MemoryHub::scripted();
        let hub = bus.connect("coordinator");
        let main = "a".repeat(40);
        let (env, body) = hgl_ai_kit::Draft::new(
            "evt.lander.landed",
            json!({
                "merge":{"merge_commit":"b".repeat(40),"resulting_main":main}
            }),
        )
        .about(hgl_ai_kit::About {
            repo: Some("demo".into()),
            pr: Some(70),
            ..Default::default()
        })
        .id("landed-demo")
        .stamp("lander", &clock);
        let m = Message {
            env,
            body,
            place: Place::new(EVENTS, 1),
        };
        record(&hub, "demo", &m).await.unwrap();
        pulls(&bus.connect("state"), 1).await;
        clock.advance(chrono::Duration::seconds(60));
        let offered = scan(&hub).await;
        assert_eq!(offered.value["landings"][0]["main"], main);
        bus.connect("bridge").doc_create("doc.bridge.follow.demo.1",json!({
            "issue":51,"head":format!("{:040x}",1),"main":main,
            "conflict":false,"result":"c".repeat(40),"last_push":hub.clock().now().timestamp()
        })).await.unwrap();
        clock.advance(chrono::Duration::seconds(15));
        let done = scan(&hub).await;
        assert_eq!(done.value["landings"][0]["elapsed_seconds"], 75);
        record(&hub, "demo", &m).await.unwrap();
        assert_eq!(scan(&hub).await.revision, done.revision);
    }

    #[tokio::test]
    async fn twenty_offers_no_messages_and_restart_after_one_push_and_one_conflict() {
        let (bus, _) = MemoryHub::scripted();
        let hub = bus.connect("coordinator");
        let now = hub.clock().now().timestamp();
        pulls(&bus.connect("state"), 20).await;
        plan(now).store(&hub, KEY, None).await.unwrap();
        let first = scan(&hub).await;
        let offered = |doc: &Doc| {
            doc.value["branches"]
                .as_object()
                .unwrap()
                .values()
                .filter(|b| b["reason"] == "offer")
                .count()
        };
        assert_eq!(offered(&first), 20);
        assert_eq!(scan(&hub).await.revision, first.revision);
        let bridge = bus.connect("bridge");
        for n in 1..=2 {
            bridge
                .doc_create(
                    &format!("doc.bridge.follow.demo.{n}"),
                    json!({
                        "issue":n+50, "head":format!("{n:040x}"), "main":"a".repeat(40),
                        "conflict":n==2, "result":(n==1).then(|| "b".repeat(40)),
                        "last_push":(n==1).then_some(now)
                    }),
                )
                .await
                .unwrap();
        }
        let resumed = scan(&hub).await;
        assert_eq!(offered(&resumed), 18);
        assert_eq!(resumed.value["branches"]["1"]["behind"], 0);
        assert_eq!(resumed.value["branches"]["2"]["reason"], "conflict");
        assert_eq!(scan(&hub).await.revision, resumed.revision);
        assert!(bus.sent_calls().is_empty());
        WorkSets::default()
            .step(&hub, &Kept::default(), KEY, &BTreeMap::new())
            .await
            .unwrap();
        let off = hub.doc_get(KEY).await.unwrap().unwrap();
        assert_eq!(offered(&off), 0);
        assert_eq!(off.value["enabled"], false);
        let on = scan(&hub).await;
        assert_eq!(on.value["enabled"], true);
        assert_eq!(offered(&on), 18);
        assert_eq!(on.value["branches"]["1"]["reason"], "current");
        assert_eq!(on.value["branches"]["2"]["reason"], "conflict");
    }

    #[tokio::test]
    async fn burst_and_train_members_share_one_offer_and_stale_scan_cannot_restore_it() {
        let (bus, clock) = MemoryHub::scripted();
        let hub = bus.connect("coordinator");
        let now = hub.clock().now().timestamp();
        pulls(&bus.connect("state"), 1).await;
        let mut p = plan(now);
        for (seq, letter, age) in [(2, "a", 60), (3, "b", 45), (4, "c", 10), (3, "b", 45)] {
            p.landed(
                At::of(seq, None),
                &letter.repeat(40),
                Some(seq + 100),
                now - age,
            );
        }
        assert_eq!(p.serial, 3);
        assert_eq!(p.landings[0].members.len(), 2);
        p.store(&hub, KEY, None).await.unwrap();
        let before = scan(&hub).await;
        assert_eq!(before.value["branches"]["1"]["reason"], "settling");
        clock.advance(chrono::Duration::seconds(50));
        let after = scan(&hub).await;
        assert_eq!(after.value["branches"]["1"]["reason"], "offer");
        assert_eq!(after.value["branches"]["1"]["behind"], 3);
        assert_eq!(after.value["landings"][2]["main"], "c".repeat(40));
        assert!(p.store(&hub, KEY, Some(&before)).await.is_err());
        assert_eq!(scan(&hub).await.revision, after.revision);
    }

    #[tokio::test]
    async fn queued_prefix_leaves_then_waits_for_a_turn_and_completes_after_measurement() {
        let (bus, _) = MemoryHub::scripted();
        let hub = bus.connect("coordinator");
        let lander = bus.connect("lander");
        let bridge = bus.connect("bridge");
        let now = hub.clock().now().timestamp();
        pulls(&bus.connect("state"), 1).await;
        plan(now).store(&hub, KEY, None).await.unwrap();
        let queue = "doc.lander.queue.demo";
        let head = format!("{:040x}", 1);
        let rev = lander
            .doc_create(
                queue,
                json!({"repo":"demo","asks":[
                    {"repo":"demo","pr":1,"head":head,"asked_at":"20261219T101300Z",
                     "revision":1,"request":"land-demo-1","under_way":false},
                    {"repo":"demo","pr":2,"head":"b".repeat(40),"asked_at":"20261219T101301Z",
                     "revision":2,"request":"land-demo-2","under_way":true}
                ]}),
            )
            .await
            .unwrap();
        let held = scan(&hub).await;
        assert_eq!(held.value["branches"]["1"]["reason"], "train");
        assert_eq!(held.value["landings"][0]["elapsed_seconds"], 60);
        lander.doc_delete(queue, rev).await.unwrap();
        let seat = "doc.bridge.seat.worker.impl.demo.51";
        let rev = bridge
            .doc_create(seat, json!({"turn":{"id":"active"}}))
            .await
            .unwrap();
        assert_eq!(scan(&hub).await.value["branches"]["1"]["reason"], "turn");
        bridge
            .doc_update(seat, json!({"turn":null}), rev)
            .await
            .unwrap();
        assert_eq!(scan(&hub).await.value["branches"]["1"]["reason"], "offer");
        bridge
            .doc_create(
                "doc.bridge.follow.demo.1",
                json!({
                    "issue":51,"head":head,"main":"a".repeat(40),"result":head,"conflict":false
                }),
            )
            .await
            .unwrap();
        let done = scan(&hub).await;
        assert_eq!(done.value["branches"]["1"]["reason"], "current");
        assert_eq!(done.value["landings"][0]["elapsed_seconds"], 60);
    }

    #[tokio::test]
    async fn an_author_push_does_not_reopen_a_completed_follow_while_another_waits() {
        let (bus, _) = MemoryHub::scripted();
        let hub = bus.connect("coordinator");
        let state = bus.connect("state");
        let bridge = bus.connect("bridge");
        let now = hub.clock().now().timestamp();
        pulls(&state, 2).await;
        plan(now).store(&hub, KEY, None).await.unwrap();
        for n in 1..=2 {
            bridge
                .doc_create(
                    &format!("doc.bridge.follow.demo.{n}"),
                    json!({
                        "issue":n+50, "head":format!("{n:040x}"), "main":"a".repeat(40),
                        "result":"c".repeat(40), "conflict":false, "last_push":now
                    }),
                )
                .await
                .unwrap();
            if n == 1 {
                let first = scan(&hub).await;
                assert_eq!(first.value["branches"]["1"]["reason"], "current");
                assert_eq!(first.value["branches"]["2"]["reason"], "offer");
                let key = "doc.state.pr.demo.1";
                let mut pr = state.doc_get(key).await.unwrap().unwrap();
                pr.value["head"] = json!("d".repeat(40));
                state.doc_update(key, pr.value, pr.revision).await.unwrap();
            }
        }
        let done = scan(&hub).await;
        let branch = &done.value["branches"]["1"];
        assert_eq!(branch["head"], "d".repeat(40));
        assert_eq!(branch["behind"], 0);
        assert_eq!(branch["reason"], "current");
        assert_eq!(done.value["landings"][0]["elapsed_seconds"], 60);
    }

    #[tokio::test]
    async fn train_and_active_work_wait_but_a_queued_build_does_not() {
        let (bus, _) = MemoryHub::scripted();
        let hub = bus.connect("coordinator");
        let now = hub.clock().now().timestamp();
        pulls(&bus.connect("state"), 5).await;
        let mut plan = plan(now);
        let work = WorkSets::default();
        let kept = Kept::default();
        let mut rows = Vec::new();
        for (unit, key, value) in [
            (
                "lander",
                "doc.lander.queue.demo",
                json!({"repo":"demo","asks":[{
                    "repo":"demo","pr":1,"head":format!("{:040x}",1),"asked_at":"20261219T101300Z",
                    "revision":1,"request":"land-demo-1","under_way":true
                }]}),
            ),
            (
                "bridge",
                "doc.bridge.seat.worker.impl.demo.52",
                json!({"turn":{"id":"active"}}),
            ),
            (
                "builder",
                "doc.builder.build.a",
                json!({"repo":"demo","issue":53,"status":"running"}),
            ),
            (
                "tester",
                "doc.tester.run.b",
                json!({"repo":"demo","notify_parts":{"issue":54},"status":"running"}),
            ),
            (
                "builder",
                "doc.builder.build.c",
                json!({"repo":"demo","issue":55,"status":"queued"}),
            ),
        ] {
            let client = bus.connect(unit);
            let rev = client.doc_create(key, value).await.unwrap();
            rows.push((client, key, rev));
        }
        work.reconcile(&hub, &kept, &mut plan, enabled())
            .await
            .unwrap();
        assert_eq!(
            plan.branches
                .values()
                .map(|b| b.reason.as_str())
                .collect::<Vec<_>>(),
            ["train", "turn", "build", "test", "offer"]
        );
        for (client, key, rev) in rows {
            client.doc_delete(key, rev).await.unwrap();
        }
        work.reconcile(&hub, &kept, &mut plan, enabled())
            .await
            .unwrap();
        assert!(plan.branches.values().all(|b| b.reason == "offer"));
    }

    #[test]
    fn cooldown_is_from_the_push_and_conflicts_are_scoped_to_main() {
        assert!(!Follow::default().enabled);
        let mut p = plan(60);
        let mut b = Branch {
            issue: 1,
            head: "c".repeat(40),
            behind: 1,
            ..Branch::default()
        };
        let outcome = |conflict| Outcome {
            issue: 1,
            main: "a".repeat(40),
            head: "c".repeat(40),
            result: None,
            conflict,
            last_push: Some(50),
        };
        b.decide(&p.landings[0], 60, enabled(), None, Some(outcome(true)));
        assert_eq!(b.reason, "conflict");
        p.branches.insert(1, b);
        p.finish(60);
        assert_eq!(p.landings[0].elapsed_seconds, Some(60));
        p.landed(At::of(2, None), &"d".repeat(40), None, 70);
        let b = p.branches.get_mut(&1).unwrap();
        b.decide(&p.landings[1], 649, enabled(), None, Some(outcome(true)));
        assert_eq!(b.reason, "interval");
        b.decide(&p.landings[1], 650, enabled(), None, None);
        assert_eq!(b.reason, "offer");
    }
}
