//! The figures of the step admission rules, changed while the builder runs (hgl-ai#3128).
//! The owner's channels and the operator set one with
//! `hgl-ai rules set builder.<figure>.<host> VALUE --reason TEXT`. Every process of the
//! lane follows the document, a draining one too, so waiting steps see it at once.
use super::*;
use crate::driver::figures;
use hgl_ai_kit::hub::{Revision, Revisions};

const RULES: &str = "doc.rules.rules";
/// By host: the figures in force, and what was refused.
pub(crate) const IN_FORCE: &str = "doc.builder.resources.";

type Applied = std::result::Result<Vec<String>, String>;

/// The places that `name` gives each repository on `host`.
fn slots_by_repo(
    section: &Value,
    name: &str,
    host: &str,
) -> std::result::Result<BTreeMap<String, u32>, String> {
    let Some(hosts) = section.get(name) else {
        return Ok(BTreeMap::new());
    };
    let hosts = hosts
        .as_object()
        .ok_or_else(|| format!("{name} needs a table by host"))?;
    let Some(values) = hosts.get(host) else {
        return Ok(BTreeMap::new());
    };
    let limits: BTreeMap<String, u32> =
        serde_json::from_value(values.clone()).map_err(|e| format!("{name}.{host}: {e}"))?;
    if !limits.keys().all(|repo| hgl_ai_kit::hub::is_repo(repo)) {
        return Err(format!("invalid {name} repository"));
    }
    Ok(limits)
}

pub(crate) use hgl_ai_kit::hub::one_minute_load as load;

struct Following {
    worker: Worker,
    /// The set in force: its figures and its pool, with when and by which revision of the
    /// rules document it came, and what that document `set` for this host. A lane without a
    /// step pool reports the artifact limit and job settings.
    good: Value,
    refused: Value,
    unknown: Vec<String>,
    written: Option<Value>,
    written_line: Option<queue::OfferLine>,
    /// A successor has shown its own figures.
    displaced: bool,
}

/// A watch of the rules document and the revision that is applied already. The hub's
/// revisions start again when it is built anew, so they only compare within one watch.
type Watch = (Revisions, Option<Revision>);

impl Worker {
    /// Take the figures that the rules document has now, then each change to them, until
    /// the task is ended. A hub that does not answer leaves the figures as they are.
    pub async fn follow_resources(&self, h: Bus) -> tokio::task::JoinHandle<()> {
        let mut following = Following::new(self.clone());
        let mut watch = following.open(h.as_ref()).await;
        tokio::spawn(async move {
            loop {
                let error = match watch {
                    Ok(watch) => following.follow(h.as_ref(), watch).await,
                    Err(error) => error,
                };
                tracing::warn!(%error, "following the step figures needs retry");
                following.pause(h.as_ref()).await;
                watch = following.open(h.as_ref()).await;
            }
        })
    }
}

fn apply_resource_limit(lane: &Lane, limit: u64) {
    let previous = lane.resource_limit.get();
    lane.resource_limit.set(limit);
    if limit < previous
        && let Err(error) =
            crate::exec::resource::store::reduce(&lane.cfg.root.join("resource-store"), limit)
    {
        tracing::warn!(%error, "could not fully trim resource store after limit change");
    }
}

impl Following {
    fn new(worker: Worker) -> Self {
        Self {
            worker,
            good: Value::Null,
            refused: Value::Null,
            unknown: Vec::new(),
            written: None,
            written_line: None,
            displaced: false,
        }
    }

    /// Watch the document and take it as it is now. The watch is there first: one that
    /// begins without a document may begin after a first one that is written meanwhile.
    async fn open(&mut self, h: &dyn Hub) -> Result<Watch> {
        let changes = h.doc_watch(RULES).await;
        let now = h.doc_get(RULES).await?;
        self.take(h, now.as_ref()).await?;
        Ok((changes?, now.map(|d| d.revision)))
    }

    /// Take each change until the watch ends, which is why it returns. A write of the row
    /// that failed is tried again meanwhile, and stops no change.
    async fn follow(&mut self, h: &dyn Hub, (mut changes, applied): Watch) -> anyhow::Error {
        let mut waits = self.worker.lane.cfg.waits.changes();
        let mut slots = self.worker.slots.changes();
        let mut shows = self.worker.shows.subscribe();
        // It may have taken over since the document was read.
        self.show(h).await;
        loop {
            tokio::select! {
                doc = changes.next() => {
                    let doc = match doc {
                        Some(Ok(doc)) => doc,
                        Some(Err(error)) => return error.into(),
                        None => return anyhow::anyhow!("the watch of {RULES} ended"),
                    };
                    // The watch begins with a value that may be older than the one taken.
                    // Revision 0 says that the document is gone.
                    let old = doc.revision.0 != 0 && applied.is_some_and(|a| doc.revision < a);
                    if !old && let Err(error) = self.take(h, Some(&doc)).await {
                        return error;
                    }
                }
                Ok(()) = waits.changed() => self.show(h).await,
                Ok(()) = slots.changed() => {
                    self.show(h).await;
                    self.show_offer(h).await;
                }
                Ok(()) = shows.changed() => self.show(h).await,
                () = self.pause(h), if self.owes() => {
                    self.show(h).await;
                }
            }
        }
    }

    async fn pause(&self, h: &dyn Hub) {
        let waits = &self.worker.lane.cfg.waits;
        waits.pause(h.clock().as_ref(), |w| w.rules_retry).await;
    }

    async fn take(&mut self, h: &dyn Hub, doc: Option<&Doc>) -> Result<()> {
        // A document that is gone reads as null.
        let doc = doc.filter(|d| !d.value.is_null());
        let revision = doc.map(|d| d.revision.0);
        let section = match doc.map(|d| &d.value) {
            Some(Value::Object(rules)) => rules.get("builder").cloned().unwrap_or_default(),
            other => other.cloned().unwrap_or_default(),
        };
        let host = self.worker.lane.cfg.host.clone();
        let mut set = figures::of_host(&section, &host);
        let rules = doc.map(|d| &d.value).unwrap_or(&Value::Null);
        let (applied, mut now) = self.apply_rules(rules, section).await?;
        let error = applied.as_ref().err();
        let mut restored = None;
        if error.is_some() {
            set = self.good["set"].clone();
            if self.good.is_null()
                && let Some(last) = self.last_good(h).await?
            {
                let (applied, then) = self
                    .apply_rules(&last["hosts"], figures::section_of(&last["set"], &host))
                    .await?;
                match applied {
                    Ok(_) => {
                        now = then;
                        set = last["set"].clone();
                        restored = Some(last);
                    }
                    Err(error) => tracing::warn!("the last good step figures: {error}"),
                }
            }
            if set.is_null() {
                set = json!({});
            }
        }
        match error {
            None => self.refused = Value::Null,
            Some(error) if self.refused["error"] != *error => {
                tracing::warn!(
                    revision,
                    "step figures refused, the last good set stays: {error}"
                );
                self.refused = json!({"rules_revision":revision,"error":error});
            }
            Some(_) => {}
        }
        let (figures, pool_bytes) = now;
        let hosts = if error.is_none() {
            rules
                .get("hosts")
                .map(|hosts| json!({"hosts": hosts}))
                .unwrap_or(Value::Null)
        } else {
            self.good["hosts"].clone()
        };
        let before = &self.good["figures"];
        if *before != figures || self.good["set"] != set || self.good["hosts"] != hosts {
            for (name, value) in figures.as_object().into_iter().flatten() {
                if !before.is_null() && before[name] != *value {
                    tracing::info!(revision, "{name}: {} -> {value}", before[name]);
                }
            }
            self.good = json!({"figures":figures,"pool_bytes":pool_bytes,
                "since":utc_stamp(h.clock().now()),
                "rules_revision":revision.filter(|_| error.is_none())});
            if let Some(last) = &restored {
                self.good["rules_revision"] = last["rules_revision"].clone();
                if last["figures"] == self.good["figures"] {
                    self.good["since"] = last["since"].clone();
                }
            }
        }
        self.good["set"] = set;
        if let Some(last) = &restored {
            self.good["hosts"] = last["hosts"].clone();
        } else if error.is_none() {
            self.good["hosts"] = hosts;
        }
        self.unknown = applied.unwrap_or_default();
        self.show(h).await;
        Ok(())
    }

    /// After a restart: what a former start of this builder had in force, if the rules had
    /// set any of it (hgl-ai#3319).
    async fn last_good(&self, h: &dyn Hub) -> Result<Option<Value>> {
        let name = format!("{IN_FORCE}{}", self.worker.lane.cfg.host);
        let last = h.doc_get(&name).await?;
        let last = last.map(|mut d| d.value["in_force"].take());
        Ok(last.filter(|good| good["set"].is_object()))
    }

    /// Whether the row still has to be written. Before this start has taken over, the
    /// row is its predecessor's.
    fn owes(&self) -> bool {
        !self.displaced
            && self.worker.shows.borrow().is_some()
            && self.written.as_ref() != Some(&self.row())
    }

    fn row(&self) -> Value {
        let cfg = &self.worker.lane.cfg;
        let retry = cfg.waits.get().rules_retry.as_secs();
        let owner = *self.worker.shows.borrow();
        let (_, used, waiting) = self.worker.slots.counts();
        let mut row = json!({"used":used,"waiting":waiting,"host":cfg.host,"owner":owner,"in_force":self.good,"refused":self.refused,
            "unknown":self.unknown,"retry":format!("{retry}s")});
        if let Some((at, _)) = self.worker.oldest_author() {
            row["oldest_author_at"] = utc_stamp(at).into();
        }
        row
    }

    /// Write the row when it changed, so other changes to the rules write nothing.
    async fn show(&mut self, h: &dyn Hub) {
        if !self.owes() {
            return;
        }
        let row = self.row();
        let owner = row["owner"].as_i64().unwrap_or_default();
        let name = format!("{IN_FORCE}{}", self.worker.lane.cfg.host);
        match owner::post_own(h, &name, owner, row.clone()).await {
            Ok(()) => {
                self.written = Some(row);
                self.write_offer(h).await;
            }
            Err(error) if !error.is::<HubError>() => {
                tracing::warn!(%error, "the step figures are shown no more");
                self.displaced = true;
            }
            Err(error) => tracing::warn!(%error, "showing the step figures needs retry"),
        }
    }

    async fn write_offer(&mut self, h: &dyn Hub) {
        if let Some(line) = self.worker.write_offer(h).await {
            self.written_line = Some(line);
        }
    }

    /// Update the offer when the line changed without changing `doc.builder.resources`
    /// (for example, priority, gate attachment, or a waiter unblocking from a checkout).
    async fn show_offer(&mut self, h: &dyn Hub) {
        if self.displaced || self.worker.shows.borrow().is_none() {
            return;
        }
        if self.written_line.as_ref() != Some(&self.worker.offer_line(h.clock().now())) {
            self.write_offer(h).await;
        }
    }

    /// Apply the section: the names there that this version does not know, or why the
    /// last good set stays. And what is in force then, with the bytes of the step pool.
    #[cfg(test)]
    async fn apply(&self, section: Value) -> Result<(Applied, (Value, Option<u64>))> {
        self.apply_rules(&Value::Null, section).await
    }

    async fn apply_rules(
        &self,
        rules: &Value,
        section: Value,
    ) -> Result<(Applied, (Value, Option<u64>))> {
        let lane = self.worker.lane.clone();
        // The pool's ledger is on disk.
        let processors = lane.processors();
        let slots = self.worker.slots.clone();
        let rules = rules.clone();
        Ok(tokio::task::spawn_blocking(move || {
            let pool = lane.pool();
            let applied = figures::live(&lane.cfg.resources, &section, &lane.cfg.host).and_then(
                |(cfg, unknown)| {
                    let tests = slots_by_repo(&section, "test_slots", &lane.cfg.host)?;
                    let named = slots_by_repo(&section, "author_step_slots", &lane.cfg.host)?;
                    let ranks = rank::Order::read_rules(&rules, &section, &lane.cfg.host)?;
                    let artifacts = figures::artifacts(&cfg)?;
                    let artifacts_listed = figures::artifacts_listed(&cfg)?;
                    let (mut operating, waits) = crate::operating::Rules::parse(&section, &lane.cfg.host)?;
                    operating.peer_slots.retain(|peer, _| lane.cfg.peers.contains_key(peer));
                    lane.cfg.waits.apply_rules(waits, || {
                        if let Some(pool) = pool {
                            pool.adjust(&cfg)?;
                            pool.set_order(ranks.clone());
                        } else {
                            let rules = figures::Rules::unpooled(&cfg);
                            *lane.serial_jobs.write().unwrap() = rules;
                        }
                        apply_resource_limit(&lane, figures::resource_store(&cfg));
                        lane.artifact_limit.set(artifacts);
                        lane.artifacts_listed.set(artifacts_listed);
                        slots.configure(cfg.slots.unwrap_or(cfg.concurrency.max(1)), tests, named, ranks);
                        lane.operating.set(operating);
                        Ok(())
                    })?;
                    Ok(unknown)
                },
            );
            let (mut active, pool_bytes) = match pool {
                Some(pool) => {
                    let (figures, bytes) = pool.figures();
                    (figures, Some(bytes))
                }
                None => {
                    let mib = figures::artifacts_mib(lane.artifact_limit.get());
                    let listed = figures::artifacts_listed_setting(lane.artifacts_listed.get());
                    let rules = lane.serial_jobs.read().unwrap();
                    let mut active = json!({"step_artifacts_mib":mib, "step_artifacts_listed":listed, "step_jobs": rules.jobs, "slots":rules.slots});
                    if !rules.jobs_by_step.is_empty() {
                        active["jobs_by_step"] = json!(&*rules.jobs_by_step);
                    }
                    active["resource_store_mib"] = json!(figures::artifacts_mib(lane.resource_limit.get()));
                    (active, None)
                }
            };
            if let Some(n) = active["step_jobs"].as_u64() {
                active["step_jobs"] = json!(n.min(processors as u64));
            }
            let operating = lane.operating.read();
            let source = operating.source.unwrap_or(crate::exec::source::LIMITS);
            let peer_slots: BTreeMap<_, _> = lane.cfg.peers.iter().map(|(name, peer)| {
                (name, operating.peer_slots.get(name).copied().unwrap_or(peer.slots).max(1))
            }).collect();
            active["peer_slots"] = json!(peer_slots);
            if !operating.cargo_incremental.is_empty() {
                active["cargo_incremental"] = json!(operating.cargo_incremental);
            }
            if !operating.rust_seed_gib.is_empty() {
                active["rust_seed_gib"] = json!(operating.rust_seed_gib);
            }
            if let Some(remote) = &lane.cfg.remote {
                active["probe_ms"] = json!(operating.probe_ms.unwrap_or(remote.lan.probe_ms));
            } else {
                active["source_cache_bytes"] = json!(operating.source_cache_bytes.or(lane.cfg.source_cache_bytes).unwrap_or(8 << 30));
                active["cxx_history_rows"] = json!(operating.cxx_history_rows.or(lane.cfg.cxx_history_rows.map(std::num::NonZeroU16::get)).unwrap_or(1024));
                active["source"] = json!({"entries": source.entries, "bytes": source.bytes, "depth": source.depth});
            }
            (applied, (active, pool_bytes))
        })
        .await?)
    }
}

#[tokio::test(start_paused = true)]
async fn hosts_only_rule_changes_update_the_revision_in_force() {
    let root = tempfile::tempdir().unwrap();
    let (memory, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    let h: Bus = Arc::new(memory.connect("builder"));
    let following_worker = super::tests::worker(root.path()).await;
    let mut following = Following::new(following_worker);
    for (revision, class) in [(1, "gate"), (2, "iterate")] {
        let doc = Doc {
            name: RULES.into(),
            value: json!({"builder":{},"hosts":{"order":[class]}}),
            revision: Revision(revision),
            created: h.clock().now(),
        };
        following.take(h.as_ref(), Some(&doc)).await.unwrap();
        assert_eq!(following.good["rules_revision"], revision);
        assert_eq!(following.good["hosts"]["hosts"]["order"], json!([class]));
    }
}

#[tokio::test(start_paused = true)]
async fn missing_or_smaller_site_counts_do_not_refuse_the_rules() {
    let root = tempfile::tempdir().unwrap();
    let cfg = json!({"host":"build-a","root":root.path(),"tree":"unused","checks":"unused",
        "toolchain":"example","resources":{"concurrency":0}});
    let mut lane = Lane::new(serde_json::from_value(cfg).unwrap())
        .await
        .unwrap();
    let section = json!({"jobs_by_step":{"build-a":{"test":4}}});
    lane.site_processors = None;
    let mut following = Following::new(Worker::new(lane));
    following.apply(section.clone()).await.unwrap().0.unwrap();
    assert!(following.refused.is_null());

    let mut connected = Lane::for_shell(following.worker.lane.cfg.clone())
        .await
        .unwrap();
    connected.site_processors = Some(4);
    following.worker.lane = Arc::new(connected);
    let (accepted, (active, _)) = following.apply(section).await.unwrap();
    accepted.unwrap();
    assert_eq!(active["jobs_by_step"]["test"], 4);
    let (accepted, (active, _)) = following
        .apply(json!({"step_jobs":{"build-a":5}}))
        .await
        .unwrap();
    accepted.unwrap();
    assert_eq!(active["step_jobs"], 4);
    let (accepted, (active, _)) = following
        .apply(json!({"jobs_by_step":{"build-a":{"test":5}}}))
        .await
        .unwrap();
    accepted.unwrap();
    assert_eq!(active["jobs_by_step"]["test"], 5);
}

#[tokio::test(start_paused = true)]
async fn resource_budget_changes_live_independently_of_step_artifacts() {
    let root = tempfile::tempdir().unwrap();
    let cfg = json!({"host":"build-a","root":root.path(),"tree":"unused","checks":"unused",
        "toolchain":"example","resources":{"concurrency":0,"step_artifacts_mib":16}});
    let lane = Lane::new(serde_json::from_value(cfg).unwrap())
        .await
        .unwrap();
    let budget = lane.resource_limit.clone();
    let following = Following::new(Worker::new(lane));
    assert_eq!(budget.get(), 1024 << 20);
    for (value, bytes) in [(4096, 4096u64 << 20), (0, u64::MAX)] {
        let (accepted, (active, _)) = following
            .apply(json!({"resource_store_mib":{"build-a":value}}))
            .await
            .unwrap();
        assert!(accepted.unwrap().is_empty());
        assert_eq!(active["resource_store_mib"], value);
        assert_eq!(active["step_artifacts_mib"], 16);
        assert_eq!(budget.get(), bytes);
    }
    let (refused, _) = following
        .apply(json!({"resource_store_mib":{"build-a":1048577}}))
        .await
        .unwrap();
    assert!(refused.is_err());
    assert_eq!(budget.get(), u64::MAX);
    let store = root.path().join("resource-store");
    let idle = store.join("a".repeat(64));
    let busy = store.join("b".repeat(64));
    for entry in [&idle, &busy] {
        std::fs::create_dir_all(entry).unwrap();
        std::fs::File::create(entry.join("payload"))
            .unwrap()
            .set_len(2 << 20)
            .unwrap();
    }
    let held = crate::lock::FileLock::lock(&store.join("bb")).unwrap();
    following
        .apply(json!({"resource_store_mib":{"build-a":2}}))
        .await
        .unwrap()
        .0
        .unwrap();
    assert!(!idle.exists());
    assert!(busy.exists());
    drop(held);
    following
        .apply(json!({"resource_store_mib":{"build-a":1}}))
        .await
        .unwrap()
        .0
        .unwrap();
    assert!(!busy.exists());
}

#[tokio::test(start_paused = true)]
async fn live_slots_wake_the_line_and_drain_excess_without_revoking_places() {
    let root = tempfile::tempdir().unwrap();
    let cfg = json!({"host":"build-a","root":root.path(),"tree":"unused","checks":"unused",
        "toolchain":"example","resources":{"concurrency":0}});
    let lane = Lane::new(serde_json::from_value(cfg).unwrap())
        .await
        .unwrap();
    let following = Following::new(Worker::new(lane));
    let slots = &following.worker.slots;
    let first = slots.acquire().await.unwrap();
    let second = slots.acquire();
    tokio::pin!(second);
    assert!(futures::poll!(&mut second).is_pending());
    following
        .apply(json!({"slots":{"build-a":2}}))
        .await
        .unwrap()
        .0
        .unwrap();
    let second = second.await.unwrap();
    following.apply(json!({})).await.unwrap().0.unwrap();
    let third = slots.acquire();
    tokio::pin!(third);
    assert!(futures::poll!(&mut third).is_pending());
    assert_eq!(slots.counts(), (1, 2, 1));
    drop(first);
    assert!(futures::poll!(&mut third).is_pending());
    drop(second);
    drop(third.await.unwrap());
    assert_eq!(slots.counts(), (1, 0, 0));
}

#[tokio::test(start_paused = true)]
async fn test_slots_follow_rules_by_host_and_repo_without_taking_a_place_while_waiting() {
    let root = tempfile::tempdir().unwrap();
    let following = Following::new(super::tests::worker(root.path()).await);
    let slots = &following.worker.slots;
    let change = async |n: Value| {
        let section = json!({"slots":{"host-a":3},"test_slots":{"host-a":{"demo":n,"other":1},"host-b":{"demo":4}}});
        following.apply(section).await.unwrap().0
    };
    let end = Cancel::default();
    let job = |id: u64, repo: &str| json!({"id":id.to_string(),"repo":repo,"issue":id,"purpose":"iterate"});
    let first = job(1, "demo");
    let second = job(2, "demo");
    let other = job(3, "other");
    let mut one = Box::pin(slots.for_build(&first, &end));
    assert!(futures::poll!(&mut one).is_pending());
    change(json!(0)).await.unwrap();
    assert!(futures::poll!(&mut one).is_pending());
    let old = slots.beside_build(None, "old", &first);
    change(json!(1)).await.unwrap();
    assert!(futures::poll!(&mut one).is_pending());
    drop(old);
    let running = one.await.unwrap();
    let mut two = Box::pin(slots.for_build(&second, &end));
    assert!(futures::poll!(&mut two).is_pending());
    let peer = slots.for_build(&other, &end).await.unwrap();
    change(json!(0)).await.unwrap();
    assert_eq!(slots.counts(), (3, 2, 1));
    drop((running, peer));
    assert!(change(json!(-1)).await.is_err());
    assert!(futures::poll!(&mut two).is_pending());
    change(json!(1)).await.unwrap();
    drop(two.await.unwrap());
    assert_eq!(slots.counts(), (3, 0, 0));
}

/// hgl-ai#8509
#[tokio::test(start_paused = true)]
async fn author_limits_are_applied_within_the_test_slots() {
    let root = tempfile::tempdir().unwrap();
    let following = Following::new(super::tests::worker(root.path()).await);
    let slots = &following.worker.slots;
    let change = async |n: Value| {
        let mut section = json!({"slots":{"host-a":9},"test_slots":{"host-a":{"demo":3}},
            "author_steps":{"host-a":{"demo":["fmt"]}}});
        if !n.is_null() {
            section["author_step_slots"] = json!({"host-a":{"demo":n},"host-b":{"demo":0}});
        }
        following.apply(section).await.unwrap().0
    };
    let end = Cancel::default();
    let job = |id: u64, role: &str, trigger: &str| {
        json!({"id":id.to_string(),"repo":"demo","issue":id,"purpose":"iterate",
            "asked":{"request":{"env":{"sender":"bridge.host-a","role":role},
                "body":{"repo":"demo","purpose":"iterate","steps":["fmt"],
                    "worktree_trigger":trigger}}}})
    };
    // Neither figure is an unknown one.
    assert!(change(json!(0)).await.unwrap().is_empty());
    let (first, second) = (
        job(1, "implementor", "manual"),
        job(2, "implementor", "manual"),
    );
    let mut one = Box::pin(slots.for_build(&first, &end));
    let mut two = Box::pin(slots.for_build(&second, &end));
    assert!(futures::poll!(&mut one).is_pending());
    assert!(futures::poll!(&mut two).is_pending());
    {
        let held = slots.changes();
        let order = held.borrow().order(None);
        assert!(order.iter().all(|(_, what)| *what == queue::For::NamedSlot));
    }
    // Other builds are not limited by it.
    let plain = job(3, "implementor", "full");
    let plain = slots.for_build(&plain, &end).await.unwrap();
    change(json!(1)).await.unwrap();
    let running = one.await.unwrap();
    assert!(futures::poll!(&mut two).is_pending());
    // A smaller number lets the running one finish.
    change(json!(0)).await.unwrap();
    drop(running);
    assert!(futures::poll!(&mut two).is_pending());
    // Without one the TEST slots alone count.
    change(Value::Null).await.unwrap();
    drop((two.await.unwrap(), plain));
    assert!(change(json!(-1)).await.is_err());

    let barred = |role: &str, trigger: &str, step: &str| {
        let mut r = job(4, role, trigger);
        r["asked"]["request"]["body"]["steps"] = json!([step]);
        following.worker.barred_here(&r["asked"]["request"])
    };
    let why = barred("implementor", "manual", "lint").unwrap();
    assert!(why.contains("step lint") && why.contains("builder.author_steps.host-a.demo"));
    assert_eq!(barred("implementor", "manual", "fmt"), None);
    assert_eq!(barred("implementor", "full", "lint"), None);
    assert_eq!(barred("debugger", "manual", "lint"), None);
}

#[tokio::test(start_paused = true)]
async fn queue_policy_changes_apply_to_the_same_waiters() {
    let root = tempfile::tempdir().unwrap();
    let following = Following::new(super::tests::worker(root.path()).await);
    let slots = &following.worker.slots;
    let change = async |order: Value| {
        let mut section = json!({"test_slots":{"host-a":{"demo":1}}});
        if !order.is_null() {
            section["queue_order"] = json!({"host-a":order});
        }
        following.apply(section).await.unwrap().0
    };
    change(Value::Null).await.unwrap();
    let busy = slots.acquire().await.unwrap();
    let cancel = Cancel::default();
    let jobs = ["iterate","artifact","ready","gate"].map(|kind| {
        json!({"id":kind,"repo":"demo","unit":"unit","purpose":kind,
            "issue":if kind == "ready" {1} else {2},
            "asked":{"request":{"env":{"about":{"issue":if kind == "ready" {1} else if kind == "gate" {3} else {2}}}}}})
    });
    let mut claims: Vec<_> = jobs
        .iter()
        .map(|r| Box::pin(slots.for_build(r, &cancel)))
        .collect();
    for claim in &mut claims {
        assert!(futures::poll!(claim).is_pending());
    }
    let check = |order: &[usize]| {
        let held = slots.changes();
        let view = held.borrow();
        let ids: Vec<_> = view.order(None).iter().map(|(n, _)| *n).collect();
        let first = *ids.iter().min().unwrap();
        assert_eq!(
            ids,
            order.iter().map(|i| first + *i as u64).collect::<Vec<_>>()
        );
    };
    check(&[3, 2, 1, 0]);
    change(json!([])).await.unwrap();
    check(&[3, 0, 1, 2]);
    change(json!(["iterate", "ready", "artifact", "gate"]))
        .await
        .unwrap();
    assert!(
        change(json!(["gate", "gate", "iterate", "ready"]))
            .await
            .is_err()
    );
    check(&[0, 2, 1, 3]);
    drop(busy);
    for i in [0, 2, 1, 3] {
        drop(claims[i].as_mut().await.unwrap());
    }
}

/// hgl-ai#8916, hgl-ai#8981: `step_artifacts_listed` defaults to 20, applies live,
/// treats 0 as no cut, and refuses values above its ceiling.
#[tokio::test(start_paused = true)]
async fn step_artifacts_listed_changes_live_and_zero_disables_cut() {
    let root = tempfile::tempdir().unwrap();
    let cfg = json!({"host":"build-a","root":root.path(),"tree":"unused","checks":"unused",
        "toolchain":"example","resources":{"concurrency":0}});
    let lane = Lane::new(serde_json::from_value(cfg).unwrap())
        .await
        .unwrap();
    let listed = lane.artifacts_listed.clone();
    let following = Following::new(Worker::new(lane));
    assert_eq!(listed.get(), crate::build::DEFAULT_ARTIFACTS_LISTED);
    for (value, expected) in [(5, 5), (0, usize::MAX), (1048576, 1048576)] {
        let (accepted, (active, _)) = following
            .apply(json!({"step_artifacts_listed":{"build-a":value}}))
            .await
            .unwrap();
        assert!(accepted.unwrap().is_empty());
        assert_eq!(active["step_artifacts_listed"], value);
        assert_eq!(listed.get(), expected);
    }
    let (refused, _) = following
        .apply(json!({"step_artifacts_listed":{"build-a":1048577}}))
        .await
        .unwrap();
    assert!(refused.is_err());
    assert_eq!(listed.get(), 1048576);
}
