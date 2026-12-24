//! A gate's run that still waits when a newer gate build of the same pull request has
//! passed (hgl-ai#4606). Nobody reads its result any more: the lander looks only at the
//! gate on the present `main`. So it ends as not run, and one that has begun goes on.
//!
//! The newest build of each gate is kept in the hub before its run is queued. Each run
//! reads that when it is taken up, so neither the order of the events nor a restart
//! matters. A run that waits by then is ended by the event of the newer build.
//!
//! Only a gate: it names no worker, so the coordinator does not ask for its run again.
use super::*;
use sha2::{Digest, Sha256};

/// What two gate builds have in common if the newer one replaces the other. A run that
/// somebody asked for by hand, by `again` or `fresh`, is not replaced.
fn gate(r: &Value) -> Option<[&Value; 5]> {
    let pr = &r["about"]["pr"];
    let is = r["kind"] == "release"
        && r["purpose"] == "gate"
        && pr.is_u64()
        && r["retry_of"].is_null()
        && r["replaces"].is_null();
    is.then(|| [&r["repo"], pr, &r["unit"], &r["platform"], &r["arch"]])
}

/// The document of the newest build of the gate of `r`, and when the build of `r` was
/// asked for. Builders can finish in another order than they were asked, so that time
/// decides. It is by the sender's clock, so each sender has a document of its own.
/// `build` is the builder's record of it.
fn asked<'a>(r: &Value, build: &'a Value) -> Option<(String, &'a str)> {
    let gate = gate(r)?;
    let env = &build["asked"]["request"]["env"];
    let (by, at) = (env["sender"].as_str()?, env["time"].as_str()?);
    let slot = hex::encode(Sha256::digest(json!([by, gate]).to_string()));
    Some((format!("doc.tester.gate.{slot}"), at))
}

/// The builder's record of the build of `r`, or null without one.
async fn record(h: &dyn Hub, r: &Value) -> Result<Value> {
    let name = format!("{}{}", lane::BUILDS, field(r, "build")?);
    Ok(h.doc_get(&name).await?.map_or(Value::Null, |d| d.value))
}

/// The build of `r` has passed. Keep it if it is the newest of its gate.
pub(super) async fn note(h: &dyn Hub, r: &Value) -> Result<()> {
    if gate(r).is_none() {
        return Ok(());
    }
    let build = record(h, r).await?;
    let Some((name, at)) = asked(r, &build) else {
        return Ok(());
    };
    let newest = json!({"build":r["build"],"at":at});
    loop {
        let written = match h.doc_get(&name).await? {
            None => h.doc_create(&name, newest.clone()).await,
            Some(d) if d.value["at"].as_str() >= Some(at) => return Ok(()),
            Some(d) => h.doc_update(&name, newest.clone(), d.revision).await,
        };
        match written {
            Ok(_) => return Ok(()),
            Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

/// Why the run `r` is not to begin, if a newer build of its gate has passed. `build` is the
/// builder's record of its own. If both were asked for at the same time, both are tested.
pub(super) async fn why(h: &dyn Hub, r: &Value, build: &Value) -> Result<Option<String>> {
    let Some((name, at)) = asked(r, build) else {
        return Ok(None);
    };
    let newest = h.doc_get(&name).await?;
    let newer = newest.filter(|d| d.value["at"].as_str() > Some(at));
    let by = newer.as_ref().and_then(|d| d.value["build"].as_str());
    Ok(by.map(|by| format!("replaced: build {by} of the same pull request is newer")))
}

/// End the run `id` if it is still queued. This write and the one that starts the run
/// exclude each other. Made twice, it changes nothing more.
async fn end_queued(h: &dyn Hub, id: &str, why: &str) -> Result<Doc> {
    amend(h, id, |r| {
        let waits = r["status"] == "queued";
        if waits {
            line::clear(r);
            not_run(r, why, None);
            r["ended_at"] = utc_stamp(h.clock().now()).into();
        }
        Ok(waits)
    })
    .await
}

impl Worker {
    /// `new` is the run of a build that has just passed. End the runs of this tester that
    /// wait with an older build of the same gate.
    pub(super) async fn drop_replaced(&self, h: &dyn Hub, new: &Value) -> Result<()> {
        let Some(slot) = gate(new) else {
            return Ok(());
        };
        for id in self.at_work() {
            // `new` itself looks when it is taken up.
            if new["id"] == *id || crate::build::check_build_id(&id).is_err() {
                continue;
            }
            let Some(d) = h.doc_get(&key(&id)).await? else {
                continue;
            };
            let old = d.value;
            if old["status"] == "queued"
                && self.owns(&old)
                && gate(&old) == Some(slot)
                && let Some(why) = why(h, &old, &record(h, &old).await?).await?
            {
                self.drop_queued(h, &id, &why).await?;
            }
        }
        Ok(())
    }

    async fn drop_queued(&self, h: &dyn Hub, id: &str, why: &str) -> Result<()> {
        let d = retry_unreachable(h, id, || end_queued(h, id, why)).await?;
        if d.value["status"] != "not-run" {
            return Ok(());
        }
        tracing::info!(%id, %why, "a run that waited is dropped");
        // It leaves the line. Its record has the outcome, which its job cannot change.
        let said = async {
            self.end(h, id).await?;
            self.complete(h, id).await
        };
        if let Err(e) = said.await {
            // The job may have left without a word, and the event given again would not
            // find the run. A tester that no longer serves says it at its next start.
            let serving = self.serving.lock().unwrap().clone();
            let Some(bus) = serving else {
                return Err(e);
            };
            tracing::warn!(%id, %e, "publication needs recovery");
            self.retry(bus, id.into(), Recovery::Run);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::examples::Examples;
    use hgl_ai_kit::testing::player::Player;

    const OLD: &str = "20261219-101502-aaaaaa";

    fn worker(dir: &std::path::Path) -> Worker {
        let cfg = json!({"host":"test-a","root":dir,"tree":"unused"});
        Worker::new(Lane::new(serde_json::from_value(cfg).unwrap()).unwrap())
    }

    /// The run `id` of a gate build that was asked for at `time`, with that build's record.
    async fn run(p: &Player, id: &str, build: &str, time: &str) -> Value {
        let example = |contract: &str, name: &str| {
            let (ok, _) = p.contracts.examples(contract).unwrap();
            let found = ok.into_iter().find(|e| e.file.ends_with(name));
            found.unwrap().value
        };
        let mut built = example("evt.builder.built.v1", "gate-task.json");
        built["body"]["id"] = build.into();
        built["body"]["platform"] = std::env::consts::OS.into();
        built["body"]["arch"] = std::env::consts::ARCH.into();
        let mut doc = built["body"].clone();
        doc["asked"] = example("doc.builder.build.v2", "gate-pass-replaced.json")["asked"].clone();
        doc["asked"]["request"]["env"]["time"] = time.into();
        let name = format!("{}{build}", lane::BUILDS);
        p.connect("builder").doc_create(&name, doc).await.unwrap();
        let place = hgl_ai_kit::Place::new("examples", 1);
        let m = Message::decode(&serde_json::to_vec(&built).unwrap(), place).unwrap();
        plan::event(p.connect("tester").as_ref(), "test-a", id, &m, &m.body).unwrap()
    }

    /// The old run is queued, and the newer build is known. Its run need not be: the
    /// tester can stop at any point after that.
    #[tokio::test(start_paused = true)]
    async fn a_restart_begins_no_queued_run_of_a_replaced_build() {
        let e = Examples::new();
        let p = Player::new(&e.roots()).unwrap();
        let h = p.connect("tester");
        let dir = tempfile::tempdir().unwrap();
        let old = run(&p, OLD, "20261219-090500-aaaaaa", "20261219T090000Z").await;
        let id = "20261219-101502-bbbbbb";
        let new = run(&p, id, "20261219-090500-bbbbbb", "20261219T091000Z").await;
        h.doc_create(&key(OLD), old.clone()).await.unwrap();
        note(h.as_ref(), &new).await.unwrap();
        // The older event again does not take its place.
        note(h.as_ref(), &old).await.unwrap();
        let build = record(h.as_ref(), &new).await.unwrap();
        assert!(why(h.as_ref(), &new, &build).await.unwrap().is_none());
        let mut by_hand = old.clone();
        by_hand["retry_of"] = OLD.into();
        let build = record(h.as_ref(), &old).await.unwrap();
        assert!(why(h.as_ref(), &old, &build).await.unwrap().is_some());
        assert!(why(h.as_ref(), &by_hand, &build).await.unwrap().is_none());

        let w = worker(dir.path());
        w.start(h.clone()).await.unwrap();
        w.drained().await;
        let ended = get(h.as_ref(), OLD).await.unwrap().value;
        assert_eq!(ended["status"], "not-run", "{ended}");
        let why = "replaced: build 20261219-090500-bbbbbb of the same pull request is newer";
        assert_eq!(ended["reason"], why);
        let sent: Vec<_> = p.hub.stored().iter().map(|m| m.decode().unwrap()).collect();
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(sent[0].env.kind, "evt.tester.not_run");
        w.shutdown().await;
    }

    /// Its job has left already, as one does that finds the run ended.
    #[tokio::test(start_paused = true)]
    async fn a_dropped_run_is_said_without_a_restart_when_the_first_send_fails() {
        let e = Examples::new();
        let p = Player::new(&e.roots()).unwrap();
        let h = p.connect("tester");
        let dir = tempfile::tempdir().unwrap();
        let w = worker(dir.path());
        w.start(h.clone()).await.unwrap();
        w.finish_discovery().await;
        let old = run(&p, OLD, "20261219-090500-aaaaaa", "20261219T090000Z").await;
        h.doc_create(&key(OLD), old).await.unwrap();
        p.hub.cut("evt.tester.not_run", 0);
        w.drop_queued(h.as_ref(), OLD, "replaced").await.unwrap();
        assert!(p.hub.stored().is_empty());
        let mut rows = h.doc_watch(&key(OLD)).await.unwrap();
        p.clock.advance(chrono::Duration::seconds(1));
        while rows.next().await.unwrap().unwrap().value["published"] != true {}
        assert_eq!(p.hub.stored().len(), 1);
        w.shutdown().await;
    }
}
