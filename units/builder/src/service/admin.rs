//! Only the neighbouring commands are played when the kit exercises
//! operator requests against the real worker.
use super::*;

pub trait Admin: Send + Sync + 'static {
    /// Remove the place, which is of `life` where that is known, for the request `id`. Tree
    /// answers the same request again from its record.
    fn remove_place(&self, key: &str, life: Option<u64>, id: &str) -> Result<Value>;
    /// See [`Lane::place_listed`].
    fn place_listed(&self, _key: &str) -> Result<Value> {
        Ok(Value::Null)
    }
    fn refresh(&self, repo: &str, unit: &str) -> Result<()>;
}

impl Admin for Lane {
    fn remove_place(&self, key: &str, life: Option<u64>, id: &str) -> Result<Value> {
        self.settle_place(key)?;
        let life = life.map(|life| life.to_string());
        let mut args = vec![key, "--salvage"];
        if let Some(life) = &life {
            args.extend(["--life", life]);
        }
        args.extend(["--id", id]);
        self.tree("remove", &args, None)
    }
    fn place_listed(&self, key: &str) -> Result<Value> {
        Lane::place_listed(self, key)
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

    /// The removal that the override `m` asks for, done beside the requests. `None`: it is
    /// not over. The kit asks again, and then its saved outcome is here.
    pub(super) async fn removal(&self, h: Bus, m: &Message) -> Option<WayOutcome> {
        let id = m.env.id.clone();
        let name = format!("doc.builder.removal.{id}");
        // Asked first: the task writes the outcome before it leaves the set.
        let runs = !self.removing.lock().unwrap().insert(id.clone());
        let saved = h.doc_get(&name).await;
        let over = |v: &Value| match serde_json::from_value(v["done"].clone()) {
            Ok(changed) => Some(WayOutcome::Done(changed)),
            Err(_) => Some(WayOutcome::Refused(v["refused"].as_str()?.into())),
        };
        let outcome = match &saved {
            Ok(d) => d.as_ref().and_then(|d| over(&d.value)),
            Err(error) => {
                tracing::warn!(%id, %error, "cannot read the outcome of a removal");
                None
            }
        };
        if runs {
            return outcome;
        }
        let (None, Ok(saved)) = (&outcome, saved) else {
            self.removing.lock().unwrap().remove(&id);
            return outcome;
        };
        let (worker, m) = (self.clone(), m.clone());
        tokio::spawn(async move {
            if let Err(error) = worker.removes(h.as_ref(), &m, &name, saved).await {
                tracing::warn!(%id, %error, "a removal is asked for again");
            }
            worker.removing.lock().unwrap().remove(&id);
        });
        None
    }

    /// Save which life of the place the request is about, then remove that one after the
    /// cleanups before it, and save the outcome. An error is of the hub: the kit asks again.
    async fn removes(
        &self,
        h: &dyn Hub,
        m: &Message,
        name: &str,
        saved: Option<Doc>,
    ) -> Result<()> {
        fn told<T>(result: Result<T>) -> Result<Result<T, Value>> {
            match result {
                Ok(done) => Ok(Ok(done)),
                Err(e) if e.is::<HubError>() => Err(e),
                Err(e) => Ok(Err(json!({"refused":e.to_string()}))),
            }
        }
        let item = &m.body["item"];
        let (target, revision) = match saved {
            Some(d) => (d.value["target"].clone(), d.revision),
            None => match told(self.removal_target(h, m, item).await)? {
                Ok(target) => {
                    let saved = h.doc_create(name, json!({"target":target})).await?;
                    (target, saved)
                }
                Err(refused) => {
                    h.doc_create(name, refused).await?;
                    return Ok(());
                }
            },
        };
        let _lock = self.cleanup.lock().await;
        // The next builder is asked again.
        if self.handed_over() {
            return Ok(());
        }
        let mut row = match told(self.remove_target(h, m, item, &target).await)? {
            Ok(changed) => json!({"done":changed}),
            Err(refused) => refused,
        };
        row["target"] = target;
        h.doc_update(name, row, revision).await?;
        Ok(())
    }

    /// What stands in the place that `item` names when the request `m` is first taken, as
    /// [`Admin::place_listed`] has it.
    pub(super) async fn removal_target(
        &self,
        h: &dyn Hub,
        m: &Message,
        item: &Value,
    ) -> Result<Value> {
        let key = self.place_of(item)?;
        let (admin, place) = (self.admin.clone(), key.clone());
        let target = tokio::task::spawn_blocking(move || admin.place_listed(&place)).await??;
        // The list can take its time, and a request can wait for a builder.
        if let Some(life) = target["life"].as_u64().filter(|life| *life > 0)
            && let [_, repo, issue] = key.split('=').collect::<Vec<_>>().as_slice()
            && let Some(opened) = finished::opened(h, life, repo, issue.parse()?).await?
        {
            ensure!(
                m.accepted_at().is_none_or(|asked| opened <= asked),
                "the task was opened again after this request: ask anew"
            );
        }
        Ok(target)
    }

    /// Remove the place that `item` names, only as `target` has it.
    pub(super) async fn remove_target(
        &self,
        h: &dyn Hub,
        m: &Message,
        item: &Value,
        target: &Value,
    ) -> Result<Changed> {
        let key = self.place_of(item)?;
        let rows = records(h).await?;
        let (admin, place) = (self.admin.clone(), key.clone());
        let now = tokio::task::spawn_blocking(move || admin.place_listed(&place)).await??;
        // Tree compares a life that it is told, but here it is told none.
        ensure!(
            target["life"].is_u64() || now.is_null() || now == *target,
            "another place came after this request: ask anew"
        );
        let life = target["life"].as_u64();
        // Only tree can atomically check for a user and remove a place.
        // A queued build will find it removed when it tries to take it.
        let (admin, place, id) = (self.admin.clone(), key.clone(), m.env.id.clone());
        let result = self
            .on_checkout(move || admin.remove_place(&place, life, &id))
            .await?;
        if let [_, repo, number] = key.split('=').collect::<Vec<_>>().as_slice() {
            let issue = number.parse::<u64>()?;
            let last = life.or(result["life"].as_u64());
            // Where another life stands, tree told of an earlier removal, and a row that
            // waits is of that life.
            let same = now.is_null() || now == *target;
            if !same || !self.finish_salvage(h, repo, issue).await? {
                for row in rows.iter().filter(|r| {
                    r["repo"] == *repo
                        && task_issue(r) == Some(issue)
                        && r["host"] == self.lane.cfg.host
                        && r["gone"] != true
                        && last.is_none_or(|last| !later_life(r, last))
                        // A build that waits for another's result has freed its
                        // tree. It still writes its answer at the revision it read.
                        && !pending(r)
                }) {
                    self.mark_gone(h, field(row, "id")?, true).await?;
                }
            }
        }
        Ok(Changed {
            before: Some(item.clone()),
            after: Some(result),
            ..Default::default()
        })
    }

    /// The key of the whole place on this host that `item` names.
    fn place_of(&self, item: &Value) -> Result<String> {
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
        Ok(key.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Played;
    impl Admin for Played {
        fn remove_place(&self, key: &str, _: Option<u64>, _: &str) -> Result<Value> {
            assert!(matches!(key, "host-a=demo=12" | "host-a=demo"));
            Ok(json!({"key":key,"marked":true}))
        }
        fn refresh(&self, _: &str, _: &str) -> Result<()> {
            unreachable!()
        }
    }
    fn asked() -> (Bus, Message) {
        let env = json!({"id":"over","kind":"req.builder.override","v":3,
            "time":"20261218T172001Z","sender":"operator"});
        let bytes = json!({"env":env,"body":{}}).to_string();
        let place = hgl_ai_kit::Place::new("REQ", 1);
        let m = Message::decode(bytes.as_bytes(), place).unwrap();
        (crate::service::tests::hub().1, m)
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
        let (h, m) = asked();
        for item in [
            json!({"host":"host-b","id":"host-b=demo=12"}),
            json!({"host":"host-b","id":"host-a=demo=12"}),
            json!({"host":"host-a","id":"host-b=demo=12"}),
            json!({"host":"host-a","id":"host-a=demo=12=gate"}),
            json!({"host":"host-a","repo":"demo","issue":12,"kind":"task"}),
            json!({"id":"host-a=demo"}),
        ] {
            let refused = worker
                .remove_target(h.as_ref(), &m, &item, &Value::Null)
                .await;
            assert!(refused.is_err());
        }
        for key in ["host-a=demo=12", "host-a=demo"] {
            let item = json!({"host":"host-a","id":key});
            let change = worker
                .remove_target(h.as_ref(), &m, &item, &Value::Null)
                .await;
            let change = change.unwrap();
            assert_eq!(change.before, Some(item));
            assert_eq!(change.after, Some(json!({"key":key,"marked":true})));
        }
    }

    crate::integration_items!("src_service_admin_tests.rs");
}
