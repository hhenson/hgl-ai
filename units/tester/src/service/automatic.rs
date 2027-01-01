//! The one run that a built event starts by itself. The builder publishes the event before
//! it saves that it did. If it stops in between, it publishes the event again, and once the
//! hub no longer knows the id, that is a new message with a later time (hgl-ai#6295). The
//! run's id has the time of publication in it, so the first id is kept in a document under
//! what every publication repeats: the event's id and the build. The id itself stays as
//! older testers make it, so in a roll both versions claim the same run for the first
//! delivery. An older tester does not read the document: one that takes a repeated
//! publication still makes a run of its own.
//!
//! A run of an older tester has no document, and is looked for among the saved runs. No
//! clock is compared.
//!
//! `again` and `fresh` are requests, and each has an id of its own.
use super::*;
use sha2::{Digest, Sha256};

const BUILT: &str = "evt.builder.built";

fn name(event: &str, build: &str) -> String {
    let of = json!([event, build]).to_string();
    format!("doc.tester.built.{}", hex::encode(Sha256::digest(of)))
}

/// The document that binds the run `r`, if an event started it and no request did.
fn binding(r: &Value) -> Option<String> {
    let event = &r["asked"]["event"];
    let own = event["kind"] == BUILT
        && ["retry_of", "replaces", "withheld_gate"]
            .iter()
            .all(|k| r[*k].is_null());
    own.then(|| Some(name(event["id"].as_str()?, event["build"].as_str()?)))?
}

impl Worker {
    pub(super) async fn watch_builds(&self, h: &Bus) {
        self.watch_until_quiet(h, "gate builds", || self.builds_once(h.as_ref()))
            .await;
    }

    async fn builds_once(&self, h: &dyn Hub) -> Result<()> {
        // On open and after a gap the watch replays current builds. Skip
        // historical claims in bulk. Binding still settles concurrent delivery.
        let mut builds = h.doc_watch_all(lane::BUILDS).await?;
        let claimed: BTreeSet<_> = self
            .history(h)
            .await?
            .values()
            .filter_map(|d| binding(&d.value))
            .collect();
        while let Some(next) = builds.next().await {
            let doc = next?;
            if doc.is_deleted() {
                continue;
            }
            let result = if doc.value["gate"].is_object() {
                self.take_kept(h, &doc).await
            } else {
                self.restore_gate(h, &doc, &claimed).await
            };
            if let Err(e) = result {
                if unreachable(&e) {
                    return Err(e);
                }
                tracing::warn!(build=%doc.name,%e,"invalid gate build");
            }
        }
        bail!("build watch ended")
    }

    pub(super) async fn restore_gate(
        &self,
        h: &dyn Hub,
        doc: &Doc,
        claimed: &BTreeSet<String>,
    ) -> Result<()> {
        let b = &doc.value;
        if b["purpose"] != "gate"
            || b["published"] != true
            || b["status"] != "pass"
            || !b["test"].is_object()
            || !b["compile_only"].is_null()
        {
            return Ok(());
        }
        // Match builder's result::publish and record::change, including
        // the original request on a build retry.
        let build = field(b, "id")?;
        let event = format!("result-{build}");
        if claimed.contains(&name(&event, build)) {
            return Ok(());
        }
        self.lane.check_build(&doc.name, b)?;
        let env = &b["asked"]["request"]["env"];
        let mut about: About = serde_json::from_value(env["about"].clone()).unwrap_or_default();
        about.repo = about.repo.or_else(|| b["repo"].as_str().map(str::to_owned));
        about.head = about.head.or_else(|| b["head"].as_str().map(str::to_owned));
        if let Some(ask) = env["id"].as_str() {
            about.ask = Some(ask.into());
        }
        // A stable ID prefix only if neither a binding, a run nor the
        // publication survives. No timestamp decides whether work is due.
        let time = b["ended_at"]
            .as_str()
            .or_else(|| b["started_at"].as_str())
            .and_then(hgl_ai_kit::clock::parse_stamp)
            .context("missing build time")?;
        self.automatic(h, b, &event, time, Some(&about)).await
    }

    pub(super) async fn automatic(
        &self,
        h: &dyn Hub,
        b: &Value,
        event: &str,
        time: hgl_ai_kit::Time,
        about: Option<&About>,
    ) -> Result<()> {
        // Even a peer on another platform must be able to record a
        // placed Ready if the chosen tester never saw the event.
        let claims = self.claims(h, b);
        if !claims && b["purpose"] != "ready" {
            return Ok(());
        }
        let build = field(b, "id")?;
        let candidate = run_id(event, time, build);
        let mut r = plan::from_event(h, &self.lane.cfg.host, &candidate, BUILT, event, about, b)
            .map_err(refusal)?;
        // No later try would make room for a result.
        let (_, asker) = Self::check_submission(&r).map_err(refusal)?;
        let placed = match &asker {
            Some(asker) => self.check_asked(h, &r, asker).await?,
            None => false,
        };
        if placed {
            r["host"] = r["builder"].clone();
            closing::date(h, &mut r).await?;
        } else if !claims {
            return Ok(());
        }
        let order = if !placed && h.host().is_some() {
            let required = self
                .lane
                .required_step_budget(h, &r, b)
                .await
                .unwrap_or_default();
            let order = self.run_order(h, &r, required, None).await;
            if !order.is_empty() && !order.contains(&self.lane.cfg.host) {
                return Ok(());
            }
            order
        } else {
            Vec::new()
        };
        // `unskip` gives the event once, so a lost answer is no refusal.
        retry_unreachable(h, &candidate, || self.note_gate(h, &r)).await?;
        // An event that is published again has a later time. Its run keeps the first.
        let id =
            retry_unreachable(h, &candidate, || self.bind(h, event, build, &candidate)).await?;
        r["id"] = id.clone().into();
        if !placed
            && h.host().is_some()
            && let Some(saved) = self.claim_in_order(h, &key(&id), &order).await?
            && !self.owns(&saved.value)
        {
            Self::check_replay(&saved.value, &r)?;
        } else {
            self.queue_checked(h, &r, &id, true).await?;
        }
        retry_unreachable(h, &id, || self.drop_replaced(h, &r)).await?;
        Ok(())
    }

    /// Every run that is saved now. The first read is of all, in batches. A later one is of
    /// what was written since, or of all where the kit cannot show that it goes on.
    pub(super) async fn history(&self, h: &dyn Hub) -> Result<hgl_ai_kit::HeldDocs> {
        let held = self.history.get_or_try_init(|| h.doc_hold(PREFIX)).await?;
        Ok(held.newest().await?)
    }

    /// The id of the event's run, across publications. The create decides between
    /// testers that read two publications at once. Made again, it changes nothing.
    async fn bind(&self, h: &dyn Hub, event: &str, build: &str, candidate: &str) -> Result<String> {
        let name = name(event, build);
        if let Some(d) = h.doc_get(&name).await? {
            return Ok(field(&d.value, "id")?.to_owned());
        }
        let id = self.first_id(h, event, build, &name, candidate).await?;
        let bound = json!({"id":id,"event":event,"build":build});
        match h.doc_create(&name, bound).await {
            Ok(_) => Ok(id),
            Err(e @ HubError::Conflict { .. }) => {
                let d = h.doc_get(&name).await?.ok_or(e)?;
                Ok(field(&d.value, "id")?.to_owned())
            }
            Err(e) => Err(e.into()),
        }
    }

    /// The id that the first publication gives the run. While the hub keeps that event, it
    /// does not matter when an older tester saves the run. The event is looked up before the
    /// runs are, so one that is gone has its run among them, if a tester took it.
    async fn first_id(
        &self,
        h: &dyn Hub,
        event: &str,
        build: &str,
        bound: &str,
        candidate: &str,
    ) -> Result<String> {
        let first = match h.fetch(event).await {
            Ok(first) => first,
            // No event has the id, and this unit reads no notes.
            Err(HubError::Denied { .. }) => None,
            Err(e) => return Err(e.into()),
        };
        // The hash is the same for each publication. The oldest run comes first.
        let hash = &candidate[15..];
        let runs = self.history(h).await?;
        let mut of = runs.iter().filter(|(name, _)| name.ends_with(hash));
        // The first copy that is kept can itself be a repeat, so a saved run goes first.
        if let Some((_, d)) = of.find(|(_, d)| binding(&d.value).as_deref() == Some(bound)) {
            return Ok(field(&d.value, "id")?.to_owned());
        }
        let same = |f: &Message| f.env.kind == BUILT && f.body["id"] == build;
        Ok(first
            .filter(same)
            .map_or_else(|| candidate.to_owned(), |f| next_id(&f, build)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::examples::{Examples, example};
    use hgl_ai_kit::testing::{layout::DUPLICATE_WINDOW, player::Player};

    struct Site {
        p: Player,
        h: Bus,
        w: Worker,
        built: Value,
        _examples: Examples,
        _dir: tempfile::TempDir,
    }

    /// A worker that was not started: it saves what it takes and begins none of it.
    fn site() -> Site {
        let examples = Examples::new();
        let p = Player::new(&examples.roots()).unwrap();
        let built = example(&p, "evt.builder.built.v1", "gate-task.json");
        let ended = built["body"]["ended_at"].as_str().unwrap();
        p.clock.set(hgl_ai_kit::clock::parse_stamp(ended).unwrap());
        let dir = tempfile::tempdir().unwrap();
        let cfg = json!({"host":"test-a","root":dir.path()});
        let w = Worker::new(Lane::new(serde_json::from_value(cfg).unwrap()).unwrap());
        let h = p.connect("tester");
        Site {
            p,
            h,
            w,
            built,
            _examples: examples,
            _dir: dir,
        }
    }

    impl Site {
        /// Publish as the builder does, and give what the hub then holds last.
        async fn publish(&self) -> (Message, bool) {
            let (env, body) = (&self.built["env"], self.built["body"].clone());
            let draft = Draft::new(BUILT, body)
                .id(env["id"].as_str().unwrap())
                .about(serde_json::from_value(env["about"].clone()).unwrap());
            let sent = self.p.connect("builder").publish(draft).await.unwrap();
            let last = self.p.hub.stored().pop().unwrap().decode().unwrap();
            (last, sent.duplicate)
        }
        fn forget(&self) {
            let window = chrono::Duration::from_std(DUPLICATE_WINDOW).unwrap();
            self.p.clock.advance(window);
        }
        async fn bind(&self, m: &Message, build: &str) -> String {
            self.w
                .bind(self.h.as_ref(), &m.env.id, build, &next_id(m, build))
                .await
                .unwrap()
        }
        async fn runs(&self) -> Vec<Value> {
            records(self.h.as_ref()).await.unwrap()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_event_published_again_after_the_duplicate_window_keeps_its_run() {
        for status in ["queued", "not-run", "pass"] {
            let s = site();
            let (first, _) = s.publish().await;
            s.w.handle(s.h.as_ref(), &first).await.unwrap();
            let id = field(&s.runs().await[0], "id").unwrap().to_owned();
            amend(s.h.as_ref(), &id, |r| {
                r["status"] = status.into();
                Ok(true)
            })
            .await
            .unwrap();
            let before = get(s.h.as_ref(), &id).await.unwrap();

            // The builder lost the acknowledgement. Within the window the hub drops the event.
            assert!(s.publish().await.1);
            s.forget();
            let (again, duplicate) = s.publish().await;
            assert!(!duplicate);
            assert_eq!(again.env.id, first.env.id);
            assert!(again.env.time > first.env.time && again.place != first.place);
            s.w.handle(s.h.as_ref(), &again).await.unwrap();
            assert_eq!(s.runs().await, [before.value], "{status}");
            let after = get(s.h.as_ref(), &id).await.unwrap();
            assert_eq!(after.revision, before.revision, "{status}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_older_tester_looks_for_the_run_of_a_first_delivery_under_the_same_id() {
        let s = site();
        let (first, _) = s.publish().await;
        s.w.handle(s.h.as_ref(), &first).await.unwrap();
        let id = next_id(&first, field(&first.body, "id").unwrap());
        assert_eq!(s.runs().await[0]["id"], id);
    }

    #[tokio::test(start_paused = true)]
    async fn a_run_that_an_older_tester_saved_is_found_whatever_the_clocks_say() {
        // The builder that publishes again can have a clock behind that of the first.
        for hours in [-13, 0, 11, 24] {
            let s = site();
            let (first, _) = s.publish().await;
            let old = next_id(&first, field(&first.body, "id").unwrap());
            let r = plan::event(s.h.as_ref(), "test-a", &old, &first, &first.body).unwrap();
            // A retry of it holds the same event, and is not the event's own run.
            let hash = old.rsplit_once('-').unwrap().1;
            let mut retry = r.clone();
            retry["id"] = format!("20261218-000000-{hash}").into();
            retry["retry_of"] = old.clone().into();
            s.forget();
            let (mut again, duplicate) = s.publish().await;
            assert!(!duplicate);
            again.env.time = first.env.time + chrono::Duration::hours(hours);
            // The peer saves it as late as it can be: after this tester has bound the event.
            let build = field(&first.body, "id").unwrap();
            assert_eq!(s.bind(&again, build).await, old);
            for r in [&retry, &r] {
                let name = key(field(r, "id").unwrap());
                s.h.doc_create(&name, r.clone()).await.unwrap();
            }
            s.w.handle(s.h.as_ref(), &again).await.unwrap();
            assert_eq!(s.runs().await, [retry, r], "{hours}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_run_is_found_once_its_event_is_gone_whatever_the_clocks_say() {
        // After one day the build looks new to a tester whose clock is days behind.
        for days in [1, 12, 15] {
            let s = site();
            let (first, _) = s.publish().await;
            let old = next_id(&first, field(&first.body, "id").unwrap());
            let r = plan::event(s.h.as_ref(), "test-a", &old, &first, &first.body).unwrap();
            s.h.doc_create(&key(&old), r.clone()).await.unwrap();
            s.p.clock.advance(chrono::Duration::days(days));
            s.p.hub.remove(&first.place);
            let (again, duplicate) = s.publish().await;
            assert!(!duplicate);
            s.w.handle(s.h.as_ref(), &again).await.unwrap();
            assert_eq!(s.runs().await, [r], "{days}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_run_that_an_older_tester_saves_after_its_event_is_gone_is_found() {
        let s = site();
        let (first, _) = s.publish().await;
        let build = field(&first.body, "id").unwrap();
        let old = next_id(&first, build);
        let r = plan::event(s.h.as_ref(), "test-a", &old, &first, &first.body).unwrap();
        s.forget();
        s.p.hub.remove(&first.place);
        // This tester has read the runs, with the event gone and no run of it saved.
        let mut other = first.clone();
        other.env.id = "another-event".into();
        s.bind(&other, build).await;
        // An `unskip` gives the older tester the event that it had set aside.
        s.h.doc_create(&key(&old), r.clone()).await.unwrap();
        let (again, _) = s.publish().await;
        s.w.handle(s.h.as_ref(), &again).await.unwrap();
        assert_eq!(s.runs().await, [r]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_saved_run_goes_before_a_repeat_that_is_the_first_event_kept() {
        let s = site();
        let (first, _) = s.publish().await;
        let build = field(&first.body, "id").unwrap();
        let old = next_id(&first, build);
        let r = plan::event(s.h.as_ref(), "test-a", &old, &first, &first.body).unwrap();
        s.h.doc_create(&key(&old), r).await.unwrap();
        s.forget();
        s.publish().await;
        s.forget();
        s.p.hub.remove(&first.place);
        let (last, _) = s.publish().await;
        assert_eq!(s.bind(&last, build).await, old);
    }

    #[tokio::test(start_paused = true)]
    async fn a_start_and_a_backlog_read_many_saved_runs_once() {
        let mut s = site();
        let (first, _) = s.publish().await;
        let build = field(&first.body, "id").unwrap();
        let old = next_id(&first, build);
        let mut r = plan::event(s.h.as_ref(), "test-b", &old, &first, &first.body).unwrap();
        r["status"] = "pass".into();
        r["published"] = true.into();
        for n in 0..1000 {
            let id = format!("20261201-000000-{n:06x}");
            r["id"] = id.clone().into();
            r["asked"]["event"]["id"] = format!("result-old-{n}").into();
            s.h.doc_create(&key(&id), r.clone()).await.unwrap();
        }
        // `Cut` refuses a read of the events one by one, and here a list of the runs.
        let cut = crate::cut::Cut::new(s.h.clone());
        cut.exhaust_next_listing(PREFIX);
        drop(s.w.prepare(cut.clone()).await.unwrap());
        for n in 0..100 {
            s.built["env"]["id"] = format!("result-{n}").into();
            let m = s.publish().await.0;
            let id =
                s.w.bind(cut.as_ref(), &m.env.id, build, &next_id(&m, build))
                    .await
                    .unwrap();
            assert_eq!(id, next_id(&m, build));
        }
        assert_eq!(cut.holds.load(std::sync::atomic::Ordering::SeqCst), 1);
        let unspent = cut.doc_keys(PREFIX).await;
        assert!(unspent.is_err(), "the runs were listed");
    }

    #[tokio::test(start_paused = true)]
    async fn two_publications_read_at_once_bind_one_run() {
        let s = site();
        let (first, _) = s.publish().await;
        s.forget();
        let (again, _) = s.publish().await;
        let build = field(&first.body, "id").unwrap();
        // Both find no run and no document. The create of the first is held back.
        let gate =
            s.p.hub
                .gate(&format!("create:{}", name(&first.env.id, build)));
        let one = s.bind(&first, build);
        let two = s.bind(&again, build);
        let (one, two, ()) = tokio::join!(one, two, async {
            gate.reached().await;
            gate.open();
        });
        assert_eq!(one, two);
    }

    #[tokio::test(start_paused = true)]
    async fn another_event_or_build_has_a_run_of_its_own() {
        let s = site();
        let (m, _) = s.publish().await;
        let build = field(&m.body, "id").unwrap();
        let mut other = m.clone();
        other.env.id = "another-event".into();
        let mut ids = BTreeSet::new();
        for (m, build) in [(&m, build), (&other, build), (&m, "20261219-090500-ab12ce")] {
            ids.insert(s.bind(m, build).await);
        }
        assert_eq!(ids.len(), 3, "{ids:?}");
    }
}
