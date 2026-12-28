//! The one run that a built event starts by itself. The builder publishes the event before
//! it saves that it did. If it stops in between, it publishes the event again, and once the
//! hub no longer knows the id, that is a new message with a later time (hgl-ai#6295). The
//! run's id has the time of publication in it, so the first id is kept in a document under
//! what every publication repeats: the event's id and the build. The id itself stays as
//! older testers make it, so in a roll both versions claim the same run for the first
//! delivery. An older tester does not read the document: one that takes a repeated
//! publication still makes a run of its own.
//! `again` and `fresh` are requests, and each has an id of its own.
use super::*;
use sha2::{Digest, Sha256};

fn name(event: &str, build: &str) -> String {
    let of = json!([event, build]).to_string();
    format!("doc.tester.built.{}", hex::encode(Sha256::digest(of)))
}

/// The document that binds the run `r`, if an event started it and no request did.
fn binding(r: &Value) -> Option<String> {
    let event = &r["asked"]["event"];
    let own = event["kind"] == "evt.builder.built"
        && ["retry_of", "replaces", "withheld_gate"]
            .iter()
            .all(|k| r[*k].is_null());
    own.then(|| Some(name(event["id"].as_str()?, event["build"].as_str()?)))?
}

/// The automatic runs that the hub had at one moment. What a run was asked never changes,
/// so each run is read once, however often it is written.
#[derive(Default)]
pub(super) struct Index {
    /// The hub's time just before its runs were last listed.
    listed: Option<hgl_ai_kit::Time>,
    known: std::collections::HashSet<String>,
    /// The first run of each event, by the document that would bind it.
    runs: HashMap<String, String>,
}

impl Index {
    pub(super) fn learn(&mut self, rows: &[Value]) {
        for r in rows {
            if let Some(id) = r["id"].as_str() {
                self.add(key(id), id, r);
            }
        }
    }

    fn add(&mut self, name: String, id: &str, r: &Value) {
        if self.known.insert(name)
            && let Some(binding) = binding(r)
        {
            let first = self.runs.entry(binding).or_insert_with(|| id.into());
            if id < first.as_str() {
                *first = id.into();
            }
        }
    }

    /// Whether the runs that it has are enough for `m`. The hub takes a repeated id again
    /// only after its duplicate window. So if it took `m` within that window after the
    /// listing, a first publication came before the listing. Both times are the hub's.
    /// Half the window leaves a peer the other half to save the run of a publication that
    /// came just before the listing.
    fn covers(&self, m: &Message) -> bool {
        let half = chrono::Duration::hours(12);
        let times = self.listed.zip(m.accepted_at());
        times.is_some_and(|(listed, taken)| taken < listed + half)
    }
}

impl Worker {
    /// The id of the event's run, whichever publication `m` is. The create decides between
    /// testers that read two publications at once. Made again, it changes nothing.
    pub(super) async fn bind(&self, h: &dyn Hub, m: &Message, build: &str) -> Result<String> {
        let name = name(&m.env.id, build);
        if let Some(d) = h.doc_get(&name).await? {
            return Ok(field(&d.value, "id")?.to_owned());
        }
        let id = match self.unbound(h, m, build).await? {
            Some(id) => id,
            None => next_id(m, build),
        };
        let bound = json!({"id":id,"event":m.env.id,"build":build});
        match h.doc_create(&name, bound).await {
            Ok(_) => Ok(id),
            Err(e @ HubError::Conflict { .. }) => {
                let d = h.doc_get(&name).await?.ok_or(e)?;
                Ok(field(&d.value, "id")?.to_owned())
            }
            Err(e) => Err(e.into()),
        }
    }

    /// The event's run where no document binds it: an older tester saved it, before this
    /// one started or since. A peer can have done so while this one was cut off, and the
    /// first publication can be gone from the hub by now. So the runs are listed again, but
    /// at most once for all events of half a duplicate window, and only new ones are read.
    async fn unbound(&self, h: &dyn Hub, m: &Message, build: &str) -> Result<Option<String>> {
        let mut index = self.unbound.lock().await;
        if !index.covers(m) {
            let now = self.hub_now(h).await?;
            for name in h.doc_keys(PREFIX).await? {
                if !index.known.contains(&name)
                    && let Some(d) = h.doc_get(&name).await?
                {
                    let id = name.strip_prefix(PREFIX).unwrap_or(&name).to_owned();
                    index.add(name, &id, &d.value);
                }
            }
            index.listed = Some(now);
        }
        Ok(index.runs.get(&name(&m.env.id, build)).cloned())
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
            let draft = Draft::new("evt.builder.built", body)
                .id(env["id"].as_str().unwrap())
                .about(serde_json::from_value(env["about"].clone()).unwrap());
            let sent = self.p.connect("builder").publish(draft).await.unwrap();
            let last = self.p.hub.stored().pop().unwrap().decode().unwrap();
            (last, sent.duplicate)
        }
        /// The first publication of another build's event.
        async fn publish_another(&mut self, n: usize) -> Message {
            self.built["env"]["id"] = format!("another-{n}").into();
            self.built["body"]["id"] = format!("20261219-090600-00000{n}").into();
            self.publish().await.0
        }
        fn forget(&self) {
            let window = chrono::Duration::from_std(DUPLICATE_WINDOW).unwrap();
            self.p.clock.advance(window);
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
            // The worker has started and has listed the runs before an older peer saves this one.
            drop(s.w.prepare(s.h.clone()).await.unwrap());
            let build = field(&first.body, "id").unwrap();
            let seen = s.w.unbound(s.h.as_ref(), &first, build).await.unwrap();
            assert_eq!(seen, None);
            // A retry of it holds the same event, and is not the event's own run.
            let hash = old.rsplit_once('-').unwrap().1;
            let mut retry = r.clone();
            retry["id"] = format!("20261218-000000-{hash}").into();
            retry["retry_of"] = old.clone().into();
            for r in [&retry, &r] {
                let name = key(field(r, "id").unwrap());
                s.h.doc_create(&name, r.clone()).await.unwrap();
            }
            s.forget();
            let (mut again, duplicate) = s.publish().await;
            assert!(!duplicate);
            again.env.time = first.env.time + chrono::Duration::hours(hours);
            s.w.handle(s.h.as_ref(), &again).await.unwrap();
            assert_eq!(s.runs().await, [retry, r], "{hours}");
        }
    }

    /// Runs that go on, and new builds, bring no other listing and no other read of a run.
    #[tokio::test(start_paused = true)]
    async fn events_of_half_a_window_share_one_listing_and_a_known_run_is_not_read_again() {
        let mut s = site();
        let (first, _) = s.publish().await;
        let old = next_id(&first, field(&first.body, "id").unwrap());
        let r = plan::event(s.h.as_ref(), "test-a", &old, &first, &first.body).unwrap();
        s.h.doc_create(&key(&old), r).await.unwrap();
        drop(s.w.prepare(s.h.clone()).await.unwrap());
        let cut = crate::cut::Cut::new(s.h.clone());
        let one = s.publish_another(1).await;
        let two = s.publish_another(2).await;
        s.w.handle(cut.as_ref(), &one).await.unwrap();
        // More revisions than the hub keeps of a document.
        for n in 0..6 {
            let change = |r: &mut Value| {
                r["kept"] = n.into();
                Ok(true)
            };
            amend(s.h.as_ref(), &old, change).await.unwrap();
        }
        cut.exhaust_next_listing(PREFIX);
        s.w.handle(cut.as_ref(), &two).await.unwrap();
        let unspent = cut.doc_keys(PREFIX).await;
        assert!(unspent.is_err(), "the second event listed the runs");

        // The next listing brings the two new runs, and leaves the known one alone.
        s.forget();
        let three = s.publish_another(3).await;
        cut.fail_next_read(&key(&old));
        s.w.handle(cut.as_ref(), &three).await.unwrap();
        assert_eq!(s.w.unbound.lock().await.known.len(), 3);
        let unspent = cut.doc_get(&key(&old)).await;
        assert!(unspent.is_err(), "the known run was read again");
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
        let one = s.w.bind(s.h.as_ref(), &first, build);
        let two = s.w.bind(s.h.as_ref(), &again, build);
        let (one, two, ()) = tokio::join!(one, two, async {
            gate.reached().await;
            gate.open();
        });
        assert_eq!(one.unwrap(), two.unwrap());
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
            ids.insert(s.w.bind(s.h.as_ref(), m, build).await.unwrap());
        }
        assert_eq!(ids.len(), 3, "{ids:?}");
    }
}
