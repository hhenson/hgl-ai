//! What this host offers for builds and its waiting line (`doc.builder.offer.<host>`,
//! `offer.v1`, hgl-ai#9051).
//!
//! Written beside the sign of life in [`super::alive`] and on each change of the line in
//! [`super::resources`].
use super::*;
use hgl_ai_kit::{
    clock::Time,
    fleet::{Kind, Machine, Offer, Takes},
};
use std::io;

/// Maximum waiting builds listed in an offer; any further waiters are counted in `waiting_more`.
const MAX_WAITING: usize = 64;

/// Cap a reason to fit the `offer.v1` `takes.no.why` 1024-character limit.
fn takes_no(why: String) -> Takes {
    const MAX: usize = 1024;
    let why = why.trim();
    let why = if why.is_empty() {
        "unavailable".to_owned()
    } else if why.chars().count() > MAX {
        why.chars().take(MAX).collect()
    } else {
        why.to_owned()
    };
    Takes::No { why }
}

/// Read machine facts from the system, matching the lane's execution platform and CPU.
fn machine(lane: &Lane) -> io::Result<(Machine, Option<u64>)> {
    let mut machine = hgl_ai_kit::fleet::offer::machine()?;
    machine.platform = lane.exec.platform().as_str().to_owned();
    machine.arch = lane.arch.clone();
    if lane.cfg.remote.is_some() {
        if let Some(cores) = lane.site_processors.filter(|&n| n > 0 && n < usize::MAX) {
            machine.cores = u32::try_from(cores).unwrap_or(u32::MAX);
        }
        return Ok((machine, None));
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let memory_available_bytes = hgl_ai_kit::host_memory::available().ok();
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let memory_available_bytes = None;
    Ok((machine, memory_available_bytes))
}

impl Worker {
    pub(super) fn offer_line(&self, now: Time) -> queue::OfferLine {
        self.slots.offer_line(now, MAX_WAITING)
    }

    fn takes_work(&self, signs: &alive::Signs, control: &str) -> Takes {
        let host = &self.lane.cfg.host;
        if self.handed_over() {
            return takes_no(format!(
                "handover: builder {host} handed over to its successor"
            ));
        }
        if control == "handover" {
            return takes_no(format!(
                "handover: builder {host} hands over to its successor"
            ));
        }
        if control == "retired" {
            return takes_no(format!("retired: builder {host} is retired"));
        }
        if self.shutdown.is_cancelled() || self.is_closing() {
            return takes_no(format!("stopping: builder {host} is stopping"));
        }
        if !*self.admits.borrow() {
            if signs.withdrawn {
                return takes_no(format!("stopping: builder {host} is stopping"));
            }
            return takes_no(format!(
                "starting: builder {host} is not admitting requests yet"
            ));
        }
        if !self.lane.available() {
            return takes_no(alive::cut_off(host));
        }
        match control {
            "active" => Takes::Yes,
            "draining" => takes_no(format!("drain: builder {host} is draining")),
            other => takes_no(format!("control state: {other}")),
        }
    }

    fn build_offer(
        &self,
        now: Time,
        signs: &alive::Signs,
        control: &str,
        line: queue::OfferLine,
    ) -> io::Result<Offer> {
        let waits = self.lane.cfg.waits.get();
        let every_s = waits.alive_every.as_secs().clamp(1, u64::from(u32::MAX));
        let silent_after = waits
            .alive_for
            .as_secs()
            .div_ceil(every_s)
            .clamp(1, u64::from(u32::MAX)) as u32;
        let (machine, memory_available_bytes) = machine(&self.lane)?;
        let sdks = self.lane.exec.sdk_names().into_iter().collect();
        Ok(Offer {
            host: self.lane.cfg.host.clone(),
            kind: Kind::Build,
            at: now,
            every_s: every_s as u32,
            silent_after: Some(silent_after),
            machine,
            memory_available_bytes,
            tools: BTreeMap::new(),
            sdks,
            repos: signs.repos(),
            takes: self.takes_work(signs, control),
            places: line.places,
            used: line.used,
            running_gates: Some(line.running_gates),
            waiting: line.waiting,
            waiting_more: line.waiting_more,
        })
    }

    /// Write `doc.builder.offer.<host>` while holding `signs`.
    /// An offer write failure logs a warning without failing sign-of-life.
    pub(super) async fn publish_offer(
        &self,
        h: &dyn Hub,
        signs: &alive::Signs,
    ) -> Option<queue::OfferLine> {
        if self.handed_over() || self.fenced.is_cancelled() {
            return None;
        }
        let control = match routing::control(h, &self.lane.cfg.host).await {
            Ok(state) => state,
            Err(error) => {
                tracing::warn!(%error, "cannot read builder control state for offer");
                return None;
            }
        };
        let now = h.clock().now();
        let line = self.offer_line(now);
        let offer = match self.build_offer(now, signs, &control, line.clone()) {
            Ok(offer) => offer,
            Err(error) => {
                tracing::warn!(%error, "cannot read machine facts for offer");
                return None;
            }
        };
        if let Err(error) = hgl_ai_kit::fleet::offer::write(h, "builder", &offer).await {
            tracing::warn!(%error, "cannot write builder offer");
            return None;
        }
        Some(line)
    }

    /// Acquire `self.signs` and write `doc.builder.offer.<host>`.
    pub(super) async fn write_offer(&self, h: &dyn Hub) -> Option<queue::OfferLine> {
        let signs = self.signs.lock().await;
        self.publish_offer(h, &signs).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::Platform;
    use crate::exec::local::Local;
    use hgl_ai_kit::{
        clock::parse_stamp,
        contract::Open,
        fleet::{
            Asked, Class,
            offer::{Offer, read_all},
        },
        hub::memory::MemoryHub,
    };
    use std::fs;

    fn recipe(repo: &str) -> String {
        format!("repo='{repo}'\nunit='demo'\n[[step]]\nname='lint'\nrun='true'\n")
    }

    /// hgl-ai#9051: for a scripted state the offer equals the local row of `routing.rs`,
    /// the sign's `buildable_repositories`, and `used` and `waiting` of `doc.builder.resources`.
    #[tokio::test(start_paused = true)]
    async fn offer_equals_local_row_sign_repos_and_resources_line() {
        let (memory, clock) = MemoryHub::scripted();
        clock.set(parse_stamp("20270102T120000Z").unwrap());
        memory.rights(&crate::rights(true));
        let host = "host-b";
        let h: Bus = Arc::new(memory.connect(&format!("builder.{host}")));

        let root = tempfile::tempdir().unwrap();
        let path = root.path().canonicalize().unwrap();
        let sdk_a = path.join("sdk-a");
        let sdk_b = path.join("sdk-b");
        fs::create_dir_all(&sdk_a).unwrap();
        fs::create_dir_all(&sdk_b).unwrap();
        let cfg = serde_json::from_value(json!({
            "host": host,
            "root": path.join("service"),
            "tree": path.join("tree"),
            "checks": path.join("checks"),
            "toolchain": "fixture",
            "resources": {"concurrency": 0, "slots": 2},
            "sdk": {"demo-sdk": sdk_a, "extra-sdk": sdk_b}
        }))
        .unwrap();
        let mut lane = Lane::for_shell(cfg).await.unwrap();
        let sdks = BTreeMap::from([
            ("demo-sdk".into(), sdk_a.display().to_string()),
            ("extra-sdk".into(), sdk_b.display().to_string()),
        ]);
        let local = Local::new(lane.cfg.root.clone(), sdks, Default::default())
            .on_platform(Platform::Macos);
        lane.exec = Arc::new(local.recorded().unwrap());
        lane.arch = "aarch64".into();
        for repo in ["demo", "demo.lib"] {
            let dir = lane.cfg.installed_recipes(repo);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("demo"), recipe(repo)).unwrap();
        }

        let worker = Worker::new(lane);
        worker.signs.lock().await.owner = 1;
        worker.shows.send_replace(Some(1));
        worker.admit();

        // First beat before recipes are scanned: repos is None (not known yet).
        worker.beat(h.as_ref()).await.unwrap();
        let sign_key = format!("doc.builder.sign.{host}");
        let res_key = format!("doc.builder.resources.{host}");
        let offer_key = Kind::Build.doc_name(host);
        let initial_sign = h.doc_get(&sign_key).await.unwrap().unwrap().value;
        assert!(initial_sign["buildable_repositories"].is_null());
        let initial_offers = read_all(h.as_ref(), Kind::Build).await.unwrap();
        assert_eq!(initial_offers.len(), 1);
        assert_eq!(initial_offers[0].repos, None);

        // Scan and share installed recipes so sign gains `buildable_repositories`.
        let installed = worker.lane.buildable_recipes().unwrap();
        worker
            .refresh_repositories(h.as_ref(), async move { Ok(installed) })
            .await;

        // Start following resources so line changes write both `doc.builder.resources` and `offer`.
        let mut offers_watch = h.doc_watch(&offer_key).await.unwrap();
        let mut resources_watch = h.doc_watch(&res_key).await.unwrap();
        let follow = worker.follow_resources(h.clone()).await;

        // Acquire both places: one running gate of `demo`, one running ready of `demo.lib`.
        let end = Cancel::default();
        let running_gate = json!({
            "id": "build-1", "repo": "demo", "unit": "demo", "purpose": "gate",
            "started_at": "20270102T115900Z",
            "asked": {"request": {"env": {"about": {"issue": 1}}}}
        });
        let running_ready = json!({
            "id": "build-2", "repo": "demo.lib", "unit": "demo", "purpose": "ready",
            "issue": 2, "started_at": "20270102T115910Z",
            "asked": {"request": {"env": {"about": {"issue": 2}}}}
        });
        let hold_gate = worker.slots.for_build(&running_gate, &end).await.unwrap();
        let hold_ready = worker.slots.for_build(&running_ready, &end).await.unwrap();

        // Queue two builds waiting for a place: a release (artifact) and a priority gate.
        let waiting_release = json!({
            "id": "build-3", "repo": "demo.lib", "unit": "demo", "purpose": "release",
            "started_at": "20270102T115920Z",
            "asked": {"request": {"env": {"about": {"issue": 3}}}}
        });
        let waiting_gate = json!({
            "id": "build-4", "repo": "demo", "unit": "demo", "purpose": "gate",
            "rank": {"class": "gate", "priority": true, "asked": "2027-01-02T11:59:30Z"},
            "asked": {"request": {"env": {"about": {"issue": 4}}}}
        });
        let mut w_release = Box::pin(worker.slots.for_build(&waiting_release, &end));
        let mut w_gate = Box::pin(worker.slots.for_build(&waiting_gate, &end));
        assert!(futures::poll!(&mut w_release).is_pending());
        assert!(futures::poll!(&mut w_gate).is_pending());

        // Wait until both `doc.builder.resources` and `doc.builder.offer` reflect `used=2, waiting=2`.
        let resources_row = loop {
            let doc = resources_watch.next().await.unwrap().unwrap();
            if doc.value["used"] == 2 && doc.value["waiting"] == 2 {
                break doc.value;
            }
        };
        let offer = loop {
            let doc = offers_watch.next().await.unwrap().unwrap();
            let parsed = Offer::read_for(Kind::Build, &doc.value).unwrap();
            if parsed.used == 2 && parsed.waiting.len() == 2 {
                break parsed;
            }
        };

        // Compare against the local row of `routing.rs`, the sign, and `doc.builder.resources`.
        let local_row = worker.local_inventory_row(h.as_ref()).await.unwrap();
        let sign = h.doc_get(&sign_key).await.unwrap().unwrap().value;
        let sign_repos: BTreeSet<String> =
            serde_json::from_value(sign["buildable_repositories"].clone()).unwrap();

        assert_eq!(offer.host, local_row.label);
        assert_eq!(offer.kind, Kind::Build);
        assert_eq!(offer.machine.platform, local_row.platform.as_str());
        assert_eq!(Some(offer.machine.arch.as_str()), local_row.arch.as_deref());
        assert_eq!(Some(&offer.sdks), local_row.sdks.as_ref());
        assert_eq!(offer.places, local_row.slots);
        assert_eq!(offer.repos, Some(sign_repos));
        assert_eq!(offer.used as u64, resources_row["used"].as_u64().unwrap());
        assert_eq!(
            (offer.waiting.len() + offer.waiting_more as usize) as u64,
            resources_row["waiting"].as_u64().unwrap()
        );
        assert_eq!(offer.takes, Takes::Yes);
        assert_eq!(offer.every_s, 30);
        assert_eq!(offer.silent_after, Some(4));
        assert!(offer.machine.cores >= 1);
        assert!(offer.machine.memory_bytes >= 1);
        assert_eq!(
            offer.running_gates,
            Some(BTreeMap::from([("demo".to_owned(), 1)]))
        );
        // Priority gate comes before release (artifact) in `waiting`.
        assert_eq!(
            offer.waiting,
            vec![
                Asked {
                    id: "build-4".into(),
                    class: Open::Known(Class::Gate),
                    priority: true,
                    repo: Some("demo".into()),
                    asked_at: parse_stamp("20270102T115930Z").unwrap(),
                },
                Asked {
                    id: "build-3".into(),
                    class: Open::Known(Class::Artifact),
                    priority: false,
                    repo: Some("demo.lib".into()),
                    asked_at: parse_stamp("20270102T115920Z").unwrap(),
                },
            ]
        );
        assert_eq!(offer.waiting_more, 0);

        // A build waiting on a busy checkout (same issue as `running_ready`) is NOT in `offer.waiting`.
        let same_tree = json!({
            "id": "build-5", "repo": "demo.lib", "unit": "demo", "purpose": "ready",
            "issue": 2, "started_at": "20270102T115940Z",
            "asked": {"request": {"env": {"about": {"issue": 2}}}}
        });
        let mut w_tree = Box::pin(worker.slots.for_build(&same_tree, &end));
        assert!(futures::poll!(&mut w_tree).is_pending());
        let resources_with_tree = loop {
            let doc = resources_watch.next().await.unwrap().unwrap();
            if doc.value["waiting"] == 3 {
                break doc.value;
            }
        };
        assert_eq!(resources_with_tree["waiting"], 3);
        let offer_with_tree = read_all(h.as_ref(), Kind::Build)
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(offer_with_tree.waiting.len(), 2);
        assert_eq!(offer_with_tree.waiting_more, 0);

        // Drain state flows into `takes`.
        h.doc_create(
            &format!("doc.builder.control.{host}"),
            json!({"state": "draining"}),
        )
        .await
        .unwrap();
        worker.beat(h.as_ref()).await.unwrap();
        let drained = read_all(h.as_ref(), Kind::Build)
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert!(matches!(drained.takes, Takes::No { ref why } if why.starts_with("drain:")));

        // Withdrawal updates the offer to `takes: No` (stopping).
        h.doc_update(
            &format!("doc.builder.control.{host}"),
            json!({"state": "active"}),
            h.doc_get(&format!("doc.builder.control.{host}"))
                .await
                .unwrap()
                .unwrap()
                .revision,
        )
        .await
        .unwrap();
        worker.withdraw(h.as_ref()).await.unwrap();
        let stopped = read_all(h.as_ref(), Kind::Build)
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert!(matches!(stopped.takes, Takes::No { ref why } if why.starts_with("stopping:")));

        // A fenced / displaced builder writes no further offer.
        worker.fence();
        let before = h.doc_get(&offer_key).await.unwrap().unwrap().revision;
        assert!(worker.write_offer(h.as_ref()).await.is_none());
        assert_eq!(
            h.doc_get(&offer_key).await.unwrap().unwrap().revision,
            before
        );

        drop((w_tree, w_gate, w_release, hold_gate, hold_ready));
        follow.abort();
    }
}
