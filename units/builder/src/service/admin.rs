//! Only the neighbouring commands are played when the kit exercises
//! operator requests against the real worker.
use super::*;
use std::collections::VecDeque;

/// The overrides that are done beside the requests.
#[derive(Default)]
pub(super) struct Ways {
    /// Those that wait or are under way.
    taken: BTreeSet<String>,
    /// Those that wait, by their way. A way with a queue has a task that works through it.
    queues: BTreeMap<String, VecDeque<(Bus, String, Value)>>,
}

pub trait Admin: Send + Sync + 'static {
    fn remove_place(&self, key: &str) -> Result<Value>;
    fn refresh(&self, repo: &str, unit: &str) -> Result<()>;
}

impl Admin for Lane {
    fn remove_place(&self, key: &str) -> Result<Value> {
        self.settle_place(key)?;
        self.tree("remove", &[key, "--salvage"], None)
    }
    fn refresh(&self, repo: &str, unit: &str) -> Result<()> {
        self.refresh_recipe(repo, unit)
    }
}

impl Worker {
    /// `work` removes or uses a checkout for no build. Its thread goes on when nobody waits
    /// for it any more, and [`Worker::recovery_ended`] waits until it is done.
    pub(super) async fn on_checkout<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let working = self.checkouts.clone().read_owned().await;
        let done = tokio::task::spawn_blocking(move || {
            let _working = working;
            work()
        });
        done.await?
    }

    /// The override `m`, done beside the requests. `None`: it is not over. The kit asks
    /// again, and then its saved outcome is here.
    pub(super) async fn way_beside(
        &self,
        h: Bus,
        m: &Message,
        ov: &Override,
    ) -> Option<WayOutcome> {
        if let Err(error) = self.check_identity(h.as_ref()) {
            return Some(WayOutcome::Refused(error.to_string()));
        }
        let id = &m.env.id;
        // Asked first: the outcome is written before the override leaves the set.
        let runs = self.ways.lock().unwrap().taken.contains(id);
        let asked = json!({"way":ov.way,"item":m.body["item"],"host":m.env.host});
        // The next request is taken only once the hub has said whether it holds the ask: one
        // that it holds is done, so a build that is asked for later has to come behind it.
        let saved = self.insist(h.as_ref(), id, || {
            self.save_way(h.as_ref(), id, &asked, runs)
        });
        match saved.await {
            Ok(saved) if saved["refused"].is_string() => {
                self.due.settled(|by| by == id);
                Some(WayOutcome::Refused(
                    saved["refused"].as_str().unwrap_or_default().into(),
                ))
            }
            Ok(saved) if !saved["done"].is_null() => {
                self.due.settled(|by| by == id);
                let done = serde_json::from_value(saved["done"].clone());
                Some(match done {
                    Ok(changed) => WayOutcome::Done(changed),
                    Err(error) => WayOutcome::Refused(error.to_string()),
                })
            }
            Ok(_) => {
                if !runs {
                    self.take_way(h, id.clone(), asked);
                }
                None
            }
            // Nothing says whether the hub holds the ask, so the builds behind it wait. The
            // kit asks again, here or at the next builder.
            Err(error) => {
                tracing::warn!(%id, %error, "cannot tell whether an override is saved");
                None
            }
        }
    }

    fn ways_here(&self) -> String {
        format!("doc.builder.way.{}.", self.lane.cfg.host)
    }

    /// What the hub holds of the override `id`, whose ask is saved if nothing is. One that
    /// the hub rejects, and surely does not hold, is `refused`.
    async fn save_way(&self, h: &dyn Hub, id: &str, asked: &Value, runs: bool) -> Result<Value> {
        let name = format!("{}{id}", self.ways_here());
        loop {
            if let Some(d) = h.doc_get(&name).await? {
                let over = !d.value["done"].is_null() || d.value["refused"].is_string();
                if !over && !runs {
                    self.way_is_due(h, id, asked).await?;
                }
                return Ok(d.value);
            }
            if runs {
                return Ok(Value::Null);
            }
            self.way_is_due(h, id, asked).await?;
            match h.doc_create(&name, asked.clone()).await {
                Ok(_) => return Ok(Value::Null),
                Err(HubError::Conflict { .. }) => {}
                Err(e @ HubError::Unreachable { .. }) => return Err(e.into()),
                Err(e) => {
                    if h.doc_get(&name).await?.is_none() {
                        return Ok(json!({"refused":e.to_string()}));
                    }
                }
            }
        }
    }

    /// A build that is asked for from here on comes behind the removal of `asked`.
    async fn way_is_due(&self, h: &dyn Hub, id: &str, asked: &Value) -> Result<()> {
        if asked["way"] == "tree-remove"
            && let Some(place) = behind::named(&asked["item"])
        {
            let ended_seq = self.last_end(h, &place).await?;
            self.due.add(id, place, ended_seq);
        }
        Ok(())
    }

    /// Do the saved override `id` after those of its way that were taken before it.
    fn take_way(&self, h: Bus, id: String, asked: Value) {
        let h = self.own.lock().unwrap().clone().unwrap_or(h);
        let way = asked["way"].as_str().unwrap_or_default().to_owned();
        let mut ways = self.ways.lock().unwrap();
        ways.taken.insert(id.clone());
        if let Some(queue) = ways.queues.get_mut(&way) {
            queue.push_back((h, id, asked));
            return;
        }
        ways.queues
            .insert(way.clone(), VecDeque::from([(h, id, asked)]));
        drop(ways);
        let worker = self.clone();
        tokio::spawn(async move {
            while let Some((h, id, asked)) = worker.next_way(&way) {
                // Else a later start does it again, and what comes behind it waits till then.
                if worker.do_way(&h, &id, asked).await {
                    worker.due.settled(|by| by == id);
                    worker.ways.lock().unwrap().taken.remove(&id);
                }
            }
        });
    }

    /// The next override of `way`. `None`: its queue is empty and gone.
    fn next_way(&self, way: &str) -> Option<(Bus, String, Value)> {
        let mut ways = self.ways.lock().unwrap();
        let next = ways.queues.get_mut(way)?.pop_front();
        if next.is_none() {
            ways.queues.remove(way);
        }
        next
    }

    /// Do the override and save its outcome. `true`: the hub holds the outcome, so nothing
    /// does it again. `false`: this builder has given up its lane.
    async fn do_way(&self, h: &Bus, id: &str, asked: Value) -> bool {
        let removes = asked["way"] == "tree-remove";
        let lock = match removes {
            true => Some(self.cleanup.lock().await),
            false => None,
        };
        // The next builder is asked again.
        if self.handed_over() {
            return false;
        }
        let item = &asked["item"];
        let done = match removes {
            true => self.remove_named(h.as_ref(), item).await,
            false => {
                let after = self.activate(h, item, asked["host"].as_str()).await;
                after.map(|after| Changed {
                    after: Some(after),
                    ..Default::default()
                })
            }
        };
        let mut told = asked.clone();
        match done {
            Ok(changed) => told["done"] = json!(changed),
            Err(e) => told["refused"] = e.to_string().into(),
        }
        let name = format!("{}{id}", self.ways_here());
        let save = async |told: &Value| {
            let saved = self.insist(h.as_ref(), id, || async {
                owner::replace(h.as_ref(), &name, told.clone()).await?;
                Ok(())
            });
            saved.await
        };
        let Err(error) = save(&told).await else {
            return true;
        };
        // Other removals do not wait for the hub to take this.
        drop(lock);
        tracing::error!(%id, %error, %told, "the hub rejects the outcome of an override");
        // It can be the details that the hub rejects.
        let mut short = asked;
        match told["refused"].is_string() {
            true => short["refused"] = "refused; the builder's log has the reason".into(),
            false => short["done"] = json!(Changed::default()),
        }
        while let Err(error) = save(&short).await {
            if self.handed_over() || self.fenced.is_cancelled() {
                return false;
            }
            tracing::warn!(%id, %error, "the outcome of an override needs retry");
            tokio::select! {
                () = self.result_pause(h.as_ref()) => {}
                () = cancelled(&self.fenced) => return false,
            }
        }
        true
    }

    /// The overrides that a former start took and did not end, in the order in which it took
    /// them. The builds behind them wait from here on, for [`Self::go_on`].
    pub(super) async fn left_ways(&self, h: &dyn Hub) -> Result<Vec<(String, Value)>> {
        let mut left = Vec::new();
        for name in h.doc_keys(&self.ways_here()).await? {
            let Some(d) = h.doc_get(&name).await? else {
                continue;
            };
            if d.value["done"].is_null() && !d.value["refused"].is_string() {
                let id = name[self.ways_here().len()..].to_owned();
                self.way_is_due(h, &id, &d.value).await?;
                left.push((d.revision, id, d.value));
            }
        }
        // Each was written once, when it was taken. The hub counts its writes.
        left.sort_by_key(|(revision, ..)| revision.0);
        Ok(left.into_iter().map(|(_, id, asked)| (id, asked)).collect())
    }

    pub(super) fn go_on(&self, h: &Bus, left: Vec<(String, Value)>) {
        for (id, asked) in left {
            self.take_way(h.clone(), id, asked);
        }
    }

    /// Take the recipe that `item` of an override names from main. `to` is the host that
    /// the override was sent to.
    pub(super) async fn activate(&self, h: &Bus, item: &Value, to: Option<&str>) -> Result<Value> {
        ensure!(
            item.get("host").is_none() || item["host"] == self.lane.cfg.host,
            "different recipe host"
        );
        if let Some(here) = h.host() {
            ensure!(
                to == Some(here),
                "address recipe activation to a builder host"
            );
        }
        let unit = field(item, "id")?.to_owned();
        let repo = match item.get("repo") {
            Some(repo) => repo.as_str().context("invalid repository")?.to_owned(),
            None => crate::unit::HOME.into(),
        };
        let admin = self.admin.clone();
        let (of, name) = (repo.clone(), unit.clone());
        let guard = self
            .slots
            .try_activation()
            .context("another recipe activation is still running")?;
        self.on_checkout(move || {
            let _guard = guard;
            admin.refresh(&of, &name)
        })
        .await?;
        if h.host().is_some() {
            self.share_placements(h.as_ref(), Some(&unit)).await?;
        }
        Ok(json!({"repo":repo,"unit":unit}))
    }

    /// Remove the place that `item` of an override names. The caller holds `cleanup`.
    pub(super) async fn remove_named(&self, h: &dyn Hub, item: &Value) -> Result<Changed> {
        let rows = records(h).await?;
        let changed = self.remove_override(item).await?;
        if let [_, repo, number] = field(item, "id")?.split('=').collect::<Vec<_>>().as_slice() {
            let issue = number.parse::<u64>()?;
            if self.finish_salvage(h, repo, issue).await? {
                return Ok(changed);
            }
            for row in rows.iter().filter(|r| {
                r["repo"] == *repo
                    && task_issue(r) == Some(issue)
                    && r["host"] == self.lane.cfg.host
                    && r["gone"] != true
                    // A build that waits for another's result has freed its
                    // tree. It still writes its answer at the revision it read.
                    && !pending(r)
            }) {
                self.mark_gone(h, field(row, "id")?, true).await?;
            }
        }
        Ok(changed)
    }

    pub(super) async fn remove_override(&self, item: &Value) -> Result<Changed> {
        let host = field(item, "host")?;
        ensure!(host == self.lane.cfg.host, "different host");
        let key = field(item, "id")?;
        let (owner, place) = key.split_once('=').context("missing place")?;
        ensure!(owner == host, "different key host");
        let (repo, issue) = place
            .split_once('=')
            .map_or((place, None), |(r, i)| (r, Some(i)));
        ensure!(
            hgl_ai_kit::hub::is_repo(repo)
                && issue.is_none_or(|s| !s.is_empty()
                    && s.len() <= 19
                    && !s.starts_with('0')
                    && s.bytes().all(|c| c.is_ascii_digit())),
            "invalid place key"
        );
        // Only tree can atomically check for a user and remove a place.
        // A queued build will find it removed when it tries to take it.
        let admin = self.admin.clone();
        let key = key.to_owned();
        let result = self.on_checkout(move || admin.remove_place(&key)).await?;
        Ok(Changed {
            before: Some(item.clone()),
            after: Some(result),
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Played;
    impl Admin for Played {
        fn remove_place(&self, key: &str) -> Result<Value> {
            assert!(matches!(key, "host-a=demo=12" | "host-a=demo"));
            Ok(json!({"key":key,"marked":true}))
        }
        fn refresh(&self, _: &str, _: &str) -> Result<()> {
            unreachable!()
        }
    }
    async fn worker(root: &std::path::Path) -> Worker {
        let cfg = serde_json::from_value(json!({"host":"host-a","root":root,"tree":root.join("tree"),"checks":"unused","toolchain":"example"}))
        .unwrap();
        Worker::new(Lane::new(cfg).await.unwrap())
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_whole_place_on_this_host_reaches_tree() {
        let temp = tempfile::tempdir().unwrap();
        let worker = worker(temp.path()).await.with_admin(Arc::new(Played));
        for item in [
            json!({"host":"host-b","id":"host-b=demo=12"}),
            json!({"host":"host-b","id":"host-a=demo=12"}),
            json!({"host":"host-a","id":"host-b=demo=12"}),
            json!({"host":"host-a","id":"host-a=demo=12=gate"}),
            json!({"host":"host-a","repo":"demo","issue":12,"kind":"task"}),
            json!({"id":"host-a=demo"}),
        ] {
            assert!(worker.remove_override(&item).await.is_err());
        }
        for key in ["host-a=demo=12", "host-a=demo"] {
            let item = json!({"host":"host-a","id":key});
            let change = worker.remove_override(&item).await.unwrap();
            assert_eq!(change.before, Some(item));
            assert_eq!(change.after, Some(json!({"key":key,"marked":true})));
        }
    }

    crate::integration_items!("src_service_admin_tests.rs");
}
