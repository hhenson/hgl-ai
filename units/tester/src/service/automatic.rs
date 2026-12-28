//! The one run that a built event starts by itself. The builder publishes the event before
//! it saves that it did. If it stops in between, it publishes the event again, and once the
//! hub no longer knows the id, that is a new message with a later time (hgl-ai#6295). The
//! run's id has the time of publication in it, so the first id is kept in a document under
//! what every publication repeats: the event's id and the build. The id itself stays as
//! older testers make it, so in a roll both versions claim the same run for the first
//! delivery. An older tester does not read the document: one that takes a repeated
//! publication still makes a run of its own.
//!
//! A run of an older tester has no document. [`Runs`] knows those. No clock is compared.
//!
//! `again` and `fresh` are requests, and each has an id of its own.
use super::*;
use hgl_ai_kit::Revisions;
use sha2::{Digest, Sha256};

const BUILT: &str = "evt.builder.built";
/// All documents of the testers: the runs, and the mark that shows how far they are read.
const DOCS: &str = "doc.tester.";

/// The runs that build events started, whichever tester saved them and however late. One
/// watch gives them as they are written. It goes on from the last revision it gave, so only
/// the first read is of all documents.
#[derive(Default)]
pub(super) struct Runs {
    watch: Option<Revisions>,
    /// The run's id, under the name of the document that binds it.
    ids: HashMap<String, String>,
}

impl Runs {
    /// Read all that was written before this call.
    pub(super) async fn catch_up(&mut self, w: &Worker, h: &dyn Hub) -> Result<()> {
        let began = self.watch.is_some();
        match self.read(w, h).await {
            // The watch ended, as where the bucket was made again. A new one reads it all.
            Err(_) if began && self.watch.is_none() => self.read(w, h).await,
            read => read,
        }
    }

    async fn read(&mut self, w: &Worker, h: &dyn Hub) -> Result<()> {
        if self.watch.is_none() {
            self.ids.clear();
            self.watch = Some(h.doc_watch_all(DOCS).await?);
        }
        // The watch gives writes in their order. Once it gives the mark, or a later write,
        // it has given all before the mark.
        let mark = w.mark(h).await?;
        let watch = self.watch.as_mut().context("no watch")?;
        let mut failed = None;
        loop {
            match watch.next().await {
                Some(Ok(d)) => {
                    if d.name.starts_with(PREFIX)
                        && let Some(bound) = binding(&d.value)
                    {
                        let id = field(&d.value, "id")?;
                        // Of several, the first: the ids begin with the time.
                        let kept = self.ids.entry(bound).or_insert_with(|| id.to_owned());
                        if id < kept.as_str() {
                            *kept = id.to_owned();
                        }
                    }
                    if d.revision.0 >= mark.0 {
                        return Ok(());
                    }
                }
                // One document that cannot be read does not end the watch.
                Some(Err(e)) => failed = Some(e),
                None => {
                    self.watch = None;
                    return Err(match failed {
                        Some(e) => e.into(),
                        None => anyhow::anyhow!("the watch of {DOCS} ended"),
                    });
                }
            }
        }
    }
}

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
    /// The id of the event's run, whichever publication `m` is. The create decides between
    /// testers that read two publications at once. Made again, it changes nothing.
    pub(super) async fn bind(&self, h: &dyn Hub, m: &Message, build: &str) -> Result<String> {
        let name = name(&m.env.id, build);
        if let Some(d) = h.doc_get(&name).await? {
            return Ok(field(&d.value, "id")?.to_owned());
        }
        let id = self.first_id(h, m, build, &name).await?;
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

    /// The id that the first publication gives the run. While the hub keeps that event, it
    /// does not matter when an older tester saves the run. The event is looked up before the
    /// runs are, so one that is gone has its run among them, if a tester took it.
    async fn first_id(&self, h: &dyn Hub, m: &Message, build: &str, bound: &str) -> Result<String> {
        let first = match h.fetch(&m.env.id).await {
            Ok(first) => first,
            // No event has the id, and this unit reads no notes.
            Err(HubError::Denied { .. }) => None,
            Err(e) => return Err(e.into()),
        };
        let mut runs = self.automatic.lock().await;
        runs.catch_up(self, h).await?;
        // The first copy that is kept can itself be a repeat, so a saved run goes first.
        if let Some(id) = runs.ids.get(bound) {
            return Ok(id.clone());
        }
        let same = |f: &Message| f.env.kind == m.env.kind && f.body["id"] == build;
        Ok(next_id(
            first.as_ref().filter(|f| same(f)).unwrap_or(m),
            build,
        ))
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
            self.w.bind(self.h.as_ref(), m, build).await.unwrap()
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
    async fn a_backlog_opens_one_watch_and_lists_nothing() {
        let mut s = site();
        let mut backlog = Vec::new();
        for n in 0..300 {
            s.built["env"]["id"] = format!("result-{n}").into();
            backlog.push(s.publish().await.0);
        }
        s.p.clock.advance(chrono::Duration::days(13));
        // `Cut` refuses a read of the events one by one.
        let cut = crate::cut::Cut::new(s.h.clone());
        cut.exhaust_next_listing(PREFIX);
        let build = field(&backlog[0].body, "id").unwrap();
        for m in backlog.iter().rev() {
            let id = s.w.bind(cut.as_ref(), m, build).await.unwrap();
            assert_eq!(id, next_id(m, build));
        }
        let watches = cut.prefix_watches.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(watches, 1);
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
