//! The one run that a built event starts by itself. The builder publishes the event before
//! it saves that it did. If it stops in between, it publishes the event again, and once the
//! hub no longer knows the id, that is a new message with a later time (hgl-ai#6295). So the
//! run's id comes from what every publication repeats: the event's id and the build.
//! `again` and `fresh` are requests, and each has an id of its own.
use super::*;

/// A publication this long after the build's end can be a repeated one. It is well inside
/// the day in which the hub drops a repeated id, so two hosts' clocks need not agree.
const FIRST_BY: chrono::Duration = chrono::Duration::hours(12);

/// The build's time and the event's hash.
pub(super) fn id(m: &Message, build: &str) -> Result<String> {
    crate::build::check_build_id(build)?;
    Ok(format!("{}-{:06x}", &build[..15], hash(m, build)))
}

/// The run that a tester saved for this event when the id still had the publication's time
/// in it. The hash was the same, so a run of an earlier publication is found by that.
pub(super) async fn earlier(h: &dyn Hub, m: &Message, build: &str) -> Result<Option<Doc>> {
    let ended = m.body["ended_at"].as_str();
    let ended = ended.and_then(hgl_ai_kit::clock::parse_stamp);
    let names = if ended.is_some_and(|at| m.env.time < at + FIRST_BY) {
        vec![key(&next_id(m, build))]
    } else {
        let end = format!("-{:06x}", hash(m, build));
        let mut names = h.doc_keys(PREFIX).await?;
        names.retain(|name| name.ends_with(&end));
        names
    };
    for name in names {
        let Some(d) = h.doc_get(&name).await? else {
            continue;
        };
        let (r, event) = (&d.value, &d.value["asked"]["event"]);
        if event["id"] == m.env.id
            && event["build"] == build
            && ["retry_of", "replaces", "withheld_gate"]
                .iter()
                .all(|k| r[*k].is_null())
        {
            return Ok(Some(d));
        }
    }
    Ok(None)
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
    async fn a_run_that_an_older_tester_named_by_the_time_is_found() {
        for republished in [false, true] {
            let s = site();
            let (first, _) = s.publish().await;
            let build = field(&first.body, "id").unwrap();
            let old = next_id(&first, build);
            assert_ne!(old, id(&first, build).unwrap());
            let r = plan::event(s.h.as_ref(), "test-a", &old, &first, &first.body).unwrap();
            // A retry of it holds the same event, and is not the event's own run.
            let hash = old.rsplit_once('-').unwrap().1;
            let mut retry = r.clone();
            retry["id"] = format!("20261218-000000-{hash}").into();
            retry["retry_of"] = old.clone().into();
            for r in [&retry, &r] {
                let name = key(field(r, "id").unwrap());
                s.h.doc_create(&name, r.clone()).await.unwrap();
            }
            let m = if republished {
                s.forget();
                s.publish().await.0
            } else {
                first
            };
            s.w.handle(s.h.as_ref(), &m).await.unwrap();
            assert_eq!(s.runs().await, [retry, r], "{republished}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn another_event_or_build_has_a_run_of_its_own() {
        let s = site();
        let (m, _) = s.publish().await;
        let build = field(&m.body, "id").unwrap();
        let mut other = m.clone();
        other.env.id = "another-event".into();
        let ids = [
            id(&m, build).unwrap(),
            id(&other, build).unwrap(),
            id(&m, "20261219-090500-ab12ce").unwrap(),
        ];
        assert_eq!(ids.iter().collect::<BTreeSet<_>>().len(), 3, "{ids:?}");
        assert!(id(&m, "no-build").is_err());
    }
}
