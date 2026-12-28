//! The one run that a built event starts by itself. The builder publishes the event before
//! it saves that it did. If it stops in between, it publishes the event again, and once the
//! hub no longer knows the id, that is a new message with a later time (hgl-ai#6295). The
//! run's id has the time of publication in it, so the first id is kept in a document under
//! what every publication repeats: the event's id and the build. The id itself stays as
//! older testers make it, so in a roll both versions claim the same run for the first
//! delivery. An older tester does not read the document: one that takes a repeated
//! publication still makes a run of its own.
//!
//! A run of an older tester has no document. [`Firsts`] finds its id by the order of the
//! stream, and compares no clocks.
//!
//! `again` and `fresh` are requests, and each has an id of its own.
use super::*;
use hgl_ai_kit::{EventStep, Place, hub::EVENTS};
use sha2::{Digest, Sha256};

const BUILT: &str = "evt.builder.built";
/// How many parts of the stream are read at once.
const READS: u64 = 16;

/// The first publications that the hub held, read once and then followed. The events are
/// read before the run keys. So a first publication is either known here, also after the
/// hub drops it, or it was gone before the keys were read. A tester that took it had saved
/// its run by then, as the hub keeps an event for 14 days.
#[derive(Default)]
pub(super) struct Firsts {
    /// The sequence up to which the events are read.
    read: u64,
    /// The run id that the first publication gives, under the name of the document.
    ids: HashMap<String, String>,
    /// The run keys, listed again when an event was gone before it was read.
    runs: Option<Vec<String>>,
}

impl Firsts {
    /// Read on to the end of the stream. What is known changes only once all is read.
    async fn follow(&mut self, h: &dyn Hub) -> Result<()> {
        let tail = h.events_tail().await?;
        if tail.seq < self.read {
            // The stream was made again.
            *self = Self::default();
        }
        let (mut at, mut lost) = (self.read, false);
        let filters = [BUILT.to_owned()];
        // One step passes all that is gone at the start.
        let start = Place::new(EVENTS, at);
        if let EventStep::Gap { last, .. } = h.event_next(&filters, &start, &tail).await? {
            (at, lost) = (last.seq, true);
        }
        let size = (tail.seq - at).div_ceil(READS);
        let mut parts = Vec::new();
        while at < tail.seq {
            let end = tail.seq.min(at + size);
            parts.push(part(h, &filters, at, end));
            at = end;
        }
        let mut found = Vec::new();
        for (ids, gap) in futures::future::try_join_all(parts).await? {
            found.extend(ids);
            lost |= gap;
        }
        if lost || self.runs.is_none() {
            self.runs = Some(h.doc_keys(PREFIX).await?);
        }
        for (name, id) in found {
            self.ids.entry(name).or_insert(id);
        }
        self.read = tail.seq;
        Ok(())
    }

    /// The id that the first publication gives the run. An older tester that took it has
    /// saved the run under that id, or will. So it does not matter when it does.
    async fn id(&mut self, h: &dyn Hub, m: &Message, build: &str, bound: &str) -> Result<String> {
        self.follow(h).await?;
        let id = next_id(m, build);
        // The hash is the same for each publication.
        let hash = &id[15..];
        for name in self.runs.iter().flatten().filter(|n| n.ends_with(hash)) {
            if let Some(d) = h.doc_get(name).await?
                && binding(&d.value).as_deref() == Some(bound)
            {
                return Ok(field(&d.value, "id")?.to_owned());
            }
        }
        Ok(self.ids.get(bound).cloned().unwrap_or(id))
    }
}

/// The built events after `at` up to `end`, as [`Firsts::ids`], and whether any place there
/// was empty.
async fn part(
    h: &dyn Hub,
    filters: &[String],
    at: u64,
    end: u64,
) -> Result<(Vec<(String, String)>, bool)> {
    let (mut at, end) = (Place::new(EVENTS, at), Place::new(EVENTS, end));
    let (mut ids, mut gap) = (Vec::new(), false);
    loop {
        let step = h.event_next(filters, &at, &end).await?;
        match &step {
            EventStep::Event(m) => {
                if let Some(build) = m.body["id"].as_str() {
                    ids.push((name(&m.env.id, build), next_id(m, build)));
                }
            }
            EventStep::Gap { .. } => gap = true,
            EventStep::Unread(_) | EventStep::Passed(_) | EventStep::End => {}
        }
        match step.place() {
            Some(place) => at = place.clone(),
            None => return Ok((ids, gap)),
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

/// The id of the event's run, whichever publication `m` is. The create decides between
/// testers that read two publications at once. Made again, it changes nothing.
pub(super) async fn bind(
    h: &dyn Hub,
    firsts: &tokio::sync::Mutex<Firsts>,
    m: &Message,
    build: &str,
) -> Result<String> {
    let name = name(&m.env.id, build);
    if let Some(d) = h.doc_get(&name).await? {
        return Ok(field(&d.value, "id")?.to_owned());
    }
    let id = firsts.lock().await.id(h, m, build, &name).await?;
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
            let bound = bind(self.h.as_ref(), &self.w.firsts, m, build).await;
            bound.unwrap()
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
    async fn a_first_publication_that_was_read_is_known_once_it_is_gone() {
        let s = site();
        let (first, _) = s.publish().await;
        let build = field(&first.body, "id").unwrap();
        let mut other = first.clone();
        other.env.id = "another-event".into();
        s.bind(&other, build).await;
        // An older tester takes the event only now, and the run keys are already listed.
        s.forget();
        s.p.hub.remove(&first.place);
        let (again, _) = s.publish().await;
        assert_eq!(s.bind(&again, build).await, next_id(&first, build));
    }

    #[tokio::test(start_paused = true)]
    async fn a_backlog_lists_the_runs_once_and_again_only_if_an_unread_event_is_gone() {
        let mut s = site();
        let mut backlog = Vec::new();
        for n in 0..40 {
            s.built["env"]["id"] = format!("result-{n}").into();
            backlog.push(s.publish().await.0);
        }
        s.p.clock.advance(chrono::Duration::days(13));
        let cut = crate::cut::Cut::new(s.h.clone());
        let firsts = tokio::sync::Mutex::default();
        let build = field(&backlog[0].body, "id").unwrap();
        bind(cut.as_ref(), &firsts, &backlog[0], build)
            .await
            .unwrap();
        cut.exhaust_next_listing(PREFIX);
        // An event that was read may go.
        s.p.hub.remove(&backlog[0].place);
        for m in &backlog[1..] {
            let id = bind(cut.as_ref(), &firsts, m, build).await.unwrap();
            assert_eq!(id, next_id(m, build));
        }

        s.built["env"]["id"] = "result-gone".into();
        s.p.hub.remove(&s.publish().await.0.place);
        s.built["env"]["id"] = "result-new".into();
        let new = s.publish().await.0;
        let failed = bind(cut.as_ref(), &firsts, &new, build).await;
        assert!(failed.is_err(), "the runs were not listed again");
        // Nothing of the failed read is kept, so the next one is whole.
        let id = bind(cut.as_ref(), &firsts, &new, build).await.unwrap();
        assert_eq!(id, next_id(&new, build));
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
        let testers = [Default::default(), Default::default()];
        let one = bind(s.h.as_ref(), &testers[0], &first, build);
        let two = bind(s.h.as_ref(), &testers[1], &again, build);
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
            ids.insert(s.bind(m, build).await);
        }
        assert_eq!(ids.len(), 3, "{ids:?}");
    }
}
