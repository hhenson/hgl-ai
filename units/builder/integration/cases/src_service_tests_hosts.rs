#[cfg(feature = "integration")]
mod execution {
    use super::*;
    use crate::integration::git;
    pub(super) fn origin(root: &Path) -> String {
        let unit = root.join("units/demo");
        fs::create_dir_all(&unit).unwrap();
        fs::write(
            unit.join("recipe.toml"),
            RECIPE.replace("true", "echo ran >> $HGL_AI_BUILD_DIR/runs"),
        )
        .unwrap();
        fs::write(unit.join("unit.toml"), "name='demo'\n").unwrap();
        fs::write(unit.join("tests.toml"), "").unwrap();
        git(root, &["init", "-b", "main"]);
        git(root, &["add", "."]);
        git(root, &["commit", "-m", "fixture"]);
        git(root, &["rev-parse", "HEAD"])
    }

    impl Site {
        pub(super) fn checkout(&self, origin: &Path, task: bool) {
            self.checkout_for(origin, "demo", task);
        }
        fn checkout_for(&self, origin: &Path, repo: &str, task: bool) {
            let root = self.root.path().canonicalize().unwrap();
            git(&root, &["clone", "-q", origin.to_str().unwrap(), "src"]);
            let main = format!("{}={repo}", self.h.host().unwrap());
            let issue = if task {
                12
            } else {
                crate::lane::FIRST_POOL_TREE
            };
            let key = format!("{main}={issue}");
            fs::write(
                root.join("main.json"),
                json!({"key":main,"dir":root}).to_string(),
            )
            .unwrap();
            std::os::unix::fs::symlink(
                Path::new("tests/support/tree").canonicalize().unwrap(),
                root.join("tree"),
            )
            .unwrap();
            fs::write(root.join("list.json"), "[]").unwrap();
            fs::write(
                root.join("response.json"),
                json!({"key":key,"dir":root}).to_string(),
            )
            .unwrap();
            fs::write(
                root.join("free.json"),
                json!({"key":key,"freed":true}).to_string(),
            )
            .unwrap();
        }
        fn ran_once(&self) {
            assert_eq!(
                fs::read_to_string(self.root.path().join("build/runs")).unwrap(),
                "ran\n"
            );
            assert_eq!(
                fs::read_to_string(self.root.path().join("freed"))
                    .unwrap()
                    .lines()
                    .count(),
                1
            );
        }
    }

    /// Add the unit `release`, which packs `demo`. Gives the commit.
    fn add_release(repo: &Path) -> String {
        let dir = repo.join("units/release");
        fs::create_dir(&dir).unwrap();
        fs::write(
            dir.join("recipe.toml"),
            RECIPE.replace("unit='demo'", "unit='release'"),
        )
        .unwrap();
        fs::write(dir.join("unit.toml"), "name='release'\n").unwrap();
        fs::write(dir.join("tests.toml"), "").unwrap();
        fs::write(
            dir.join("release.toml"),
            "[[release]]\n[[release.platform]]\nname='linux-x86_64'\nunits=['demo','release']\n",
        )
        .unwrap();
        git(repo, &["add", "."]);
        git(repo, &["commit", "-m", "release"]);
        git(repo, &["rev-parse", "HEAD"])
    }

    #[tokio::test]
    async fn release_activation_routes_unchanged_package_versions_to_their_checkout() {
        let repo = tempfile::tempdir().unwrap();
        let version = origin(repo.path());
        let head = add_release(repo.path());
        let (memory, _) = fleet();
        let linux = Site::new(&memory, LINUX).await;
        let other = Site::new(&memory, MAC).await;
        linux.control("draining").await;
        linux.checkout(repo.path(), false);
        other.checkout(repo.path(), false);
        let mut cfg = other.worker.lane.cfg.clone();
        cfg.placement_sources
            .insert("demo".into(), repo.path().to_str().unwrap().into());
        let mut lane = Lane::for_shell(cfg).await.unwrap();
        lane.arch = "x86_64".into();
        lane.exec = linux.worker.lane.exec.clone();
        let pair = Worker::new(lane);
        let mut input = record(FIRST, "pass");
        input["purpose"] = "artifact".into();
        input["version"] = version.into();
        linux
            .h
            .doc_create(&key(FIRST), input.clone())
            .await
            .unwrap();
        fs::create_dir_all(linux.worker.lane.cfg.root.join("artifacts").join(FIRST)).unwrap();
        linux
            .worker
            .refresh_presence(linux.h.as_ref(), FIRST)
            .await
            .unwrap();
        input["id"] = THIRD.into();
        input["host"] = MAC.into();
        input["head"] = head.clone().into();
        let mut unrelated = input.clone();
        unrelated["unit"] = "unrelated".into();
        let local = pair.lane.cfg.root.join("artifacts").join(THIRD);
        fs::create_dir_all(&local).unwrap();
        other.h.doc_create(&key(THIRD), unrelated).await.unwrap();
        let b = json!({"repo":"demo","unit":"release","id":SECOND,"head":head,
             "purpose":"release","platform":"linux","arch":"x86_64"});
        assert_eq!(
            pair.select(other.h.as_ref(), &b, None, None)
                .await
                .unwrap()
                .as_deref(),
            Some(LINUX)
        );
        // A passing row, even one that once had files, cannot stand in for the directory.
        input["package_present"] = true.into();
        owner::replace(other.h.as_ref(), &key(THIRD), input)
            .await
            .unwrap();
        fs::remove_dir(&local).unwrap();
        for worker in [&pair, &linux.worker] {
            worker.lane.refresh_recipe("demo", "release").unwrap();
        }
        assert_eq!(
            pair.select(other.h.as_ref(), &b, None, None)
                .await
                .unwrap()
                .as_deref(),
            Some(LINUX)
        );
        let h = linux.h.as_ref();
        assert!(
            pair.validate_local(other.h.as_ref(), &json!({"request":{"body":b}}), None, None)
                .await
                .is_err()
        );
        assert_eq!(get(h, THIRD).await.unwrap().value["package_present"], false);
        let r = linux
            .worker
            .initial(h, SECOND, json!({"request":{"body":b}}));
        linux
            .worker
            .validate_local(h, &r["asked"], None, None)
            .await
            .unwrap();
        let job = linux
            .worker
            .prepare(h, &r, &[], &Default::default())
            .await
            .unwrap();
        assert_eq!(job.packed[0]["build"], FIRST);
        linux.worker.free(h, &job.tree_key, &r).await.unwrap();
    }

    #[tokio::test]
    async fn failed_completion_wake_needs_no_other_event_or_restart() {
        let repo = tempfile::tempdir().unwrap();
        origin(repo.path());
        let (memory, clock) = fleet();
        let peer = Site::new(&memory, MAC).await;
        let worker = Site::new(&memory, LINUX).await;
        peer.checkout(repo.path(), false);
        let h = peer.h.as_ref();
        let mut r = record(FIRST, "running");
        r["landing"] = 12.into();
        r["asked"] = json!({"event":{"body":{"id":FIRST}}});
        worker
            .h
            .doc_create(
                &format!("doc.builder.artifact-owner.{FIRST}"),
                json!({"host":LINUX,"landing":12,"asked":r["asked"]}),
            )
            .await
            .unwrap();
        let rev = worker.h.doc_create(&key(FIRST), r.clone()).await.unwrap();
        had_place(h, MAC, "demo", 12).await;
        let end = ended_with(h, 9, json!([FIRST])).await;
        peer.worker
            .record_landing(h, "demo", 12, end)
            .await
            .unwrap();
        peer.worker.lane.cfg.waits.set(crate::waits::Waits {
            look_retry: std::time::Duration::from_secs(7),
            ..Default::default()
        });
        let retry = peer.worker.retry_due(h);
        tokio::pin!(retry);
        assert!(retry.as_mut().now_or_never().is_none());
        r["status"] = "pass".into();
        r["published"] = true.into();
        worker.h.doc_update(&key(FIRST), r, rev).await.unwrap();
        memory.cut(landing::WAKE, 0);
        worker
            .worker
            .artifact_ended(worker.h.as_ref(), FIRST)
            .await
            .unwrap();
        assert!(h.doc_get(landing::WAKE).await.unwrap().is_none());
        clock.advance(chrono::Duration::seconds(6));
        assert!(retry.as_mut().now_or_never().is_none());
        clock.advance(chrono::Duration::seconds(1));
        assert!(retry.as_mut().now_or_never().is_some());
        peer.worker.resume_landings(h).await.unwrap();
        assert_eq!(
            fs::read_to_string(peer.root.path().join("removed")).unwrap(),
            "host-b=demo=12\n"
        );
    }

    #[tokio::test]
    async fn one_unrelated_wake_recovers_all_skipped_and_refused_removals() {
        let repo = tempfile::tempdir().unwrap();
        origin(repo.path());
        let (memory, _) = fleet();
        let site = Site::new(&memory, LINUX).await;
        site.checkout(repo.path(), false);
        let root = site.root.path();
        let refusal: Value = serde_json::from_str(include_str!(
            "../../../../contracts/tree/cmd.tree.remove.v2.examples/ok/in-use.json"
        ))
        .unwrap();
        fs::write(root.join("remove.json"), refusal["result"].to_string()).unwrap();
        fs::write(root.join("remove.exit"), refusal["exit"].to_string()).unwrap();
        let h = site.h.as_ref();
        for (id, issue) in [(FIRST, 12), (SECOND, 13)] {
            let mut r = record(id, "pass");
            r["issue"] = issue.into();
            r["published"] = true.into();
            let r = placed(h, r).await;
            h.doc_create(&key(id), r).await.unwrap();
        }
        let end = ended_with(h, 9, json!([])).await;
        site.worker
            .record_landing(h, "demo", 12, end.clone())
            .await
            .unwrap();
        let owner = site.worker.start(site.h.clone()).await.unwrap();
        site.worker
            .record_landing(h, "demo", 13, end)
            .await
            .unwrap();
        for issue in [12, 13] {
            let name = format!("doc.builder.retire.host-a.demo.{issue}");
            assert_ne!(h.doc_get(&name).await.unwrap().unwrap().value["done"], true);
        }
        fs::remove_file(root.join("remove.json")).unwrap();
        owner::replace(h, landing::WAKE, json!({"repo":"other","issue":44}))
            .await
            .unwrap();
        memory
            .until(|m| {
                m.writes()
                    .iter()
                    .filter(|w| {
                        w.name.starts_with("doc.builder.retire.") && w.value["done"] == true
                    })
                    .count()
                    == 2
            })
            .await;
        assert!(!owner.is_finished());
        owner.abort();
    }

    #[tokio::test]
    async fn mac_to_linux_executes_once_and_replies_to_the_asker_in_either_order() {
        let repo = tempfile::tempdir().unwrap();
        let head = origin(repo.path());
        for pass in [false, true] {
            let (memory, _) = fleet();
            let linux = Site::new(&memory, LINUX).await;
            let mac = Site::new(&memory, MAC).await;
            linux.checkout(repo.path(), true);
            let bridge = memory.connect("bridge.host-b");
            let mut draft = ready(FIRST);
            draft.body["purpose"] = "iterate".into();
            draft.body["steps"] = json!(["lint"]);
            linux
                .worker
                .slots
                .resize(1, BTreeMap::from([("demo".into(), 1)]));
            draft.body["head"] = head.clone().into();
            draft.about.as_mut().unwrap().head = Some(head.clone());
            let (a, b) = if pass { (&mac, &linux) } else { (&linux, &mac) };
            let mut first = a.serve().await;
            let (answer, second) = tokio::join!(
                bridge.request(draft, bridge.clock().now() + chrono::Duration::minutes(1)),
                async {
                    first.wait(|s| !s.settled.is_empty()).await;
                    b.serve().await
                }
            );
            let answer = reply(answer);
            assert_eq!(answer.env.sender, "builder.host-a");
            assert_eq!(answer.body["state"], "accepted", "{}", answer.body);
            linux.worker.drained().await;
            let saved = get(linux.h.as_ref(), FIRST).await.unwrap().value;
            assert_eq!(saved["status"], "pass", "{saved}");
            assert_eq!(memory.replies().len(), 1);
            let notes: Vec<_> = memory
                .stored()
                .into_iter()
                .filter(|s| s.subject.starts_with("note."))
                .collect();
            assert_eq!(notes.len(), 1);
            assert_eq!(notes[0].subject, "note.seat-a");
            assert_eq!(
                notes[0].decode().unwrap().env.about.unwrap().ask.as_deref(),
                Some("original")
            );
            linux.ran_once();
            assert!(!mac.root.path().join("build").exists());
            assert!(!mac.worker.lane.cfg.root.join("artifacts").exists());
            first.stop().await.unwrap();
            second.stop().await.unwrap();
        }
    }

    async fn handled(service: &mut Running) {
        let status = service
            .wait(|s| s.handled.len() >= 2 || s.stuck.is_some())
            .await;
        assert!(status.stuck.is_none(), "{:?}", status.stuck);
        for (_, _, outcome) in status.handled {
            assert_eq!(outcome, Handled::Done);
        }
    }

    #[tokio::test]
    async fn the_only_cpu_or_sdk_match_reports_its_reserved_check_at_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        origin(repo);
        let recipe = format!(
            "{}needs=['sdk:compiler']\n\
             [[step]]\nname='x86-only'\narch=['x86_64']\nrun='true'\n\
             [[step]]\nname='checks-lint'\narch=['x86_64']\nneeds=['sdk:compiler']\nrun='false'\n\
             [[step]]\nname='checks-units'\narch=['x86_64']\nrun='false'\n",
            RECIPE.replace("repo='demo'", "repo='hgl-ai'")
        );
        fs::write(repo.join("units/demo/recipe.toml"), recipe).unwrap();
        git(
            repo,
            &["commit", "-am", "reserved check on the only eligible host"],
        );
        let head = git(repo, &["rev-parse", "HEAD"]);
        let (memory, _) = fleet();
        let mut x86 = Site::new(&memory, LINUX).await;
        let mut arm = Site::new(&memory, MAC).await;
        x86.set_judge(Some("hgl-ai")).await;
        arm.set_judge(Some("hgl-ai")).await;
        x86.checkout_for(repo, "hgl-ai", true);
        async fn worker(site: &Site, repo: &Path, compiler: bool) -> Worker {
            let mut cfg = site.worker.lane.cfg.clone();
            cfg.placement_sources
                .insert("hgl-ai".into(), repo.to_str().unwrap().into());
            let peer = cfg.peers.values_mut().next().unwrap();
            peer.platform = Platform::Linux;
            let mut sdks = std::collections::BTreeMap::new();
            if compiler {
                sdks.insert("compiler".into(), "fixture".into());
            } else {
                peer.sdks.insert("compiler".into());
            }
            let mut lane = Lane::for_shell(cfg).await.unwrap();
            lane.arch = site.worker.lane.arch.clone();
            lane.exec = Arc::new(
                Local::new(lane.cfg.root.clone(), sdks, Default::default())
                    .on_platform(Platform::Linux),
            );
            Worker::new(lane)
        }
        let owner = worker(&x86, repo, true).await;
        owner
            .slots
            .resize(1, BTreeMap::from([("hgl-ai".into(), 1)]));
        let peer = worker(&arm, repo, false).await;
        for (id, step) in [
            (FIRST, "x86-only"),
            (SECOND, "lint"),
            (THIRD, "checks-lint"),
        ] {
            let mut ask = placement::role_request(id);
            ask.env.id = format!("manual-{step}");
            ask.env.about.as_mut().unwrap().repo = Some("hgl-ai".into());
            ask.env.about.as_mut().unwrap().head = Some(head.clone());
            ask.body["repo"] = "hgl-ai".into();
            ask.body["head"] = head.clone().into();
            ask.body["purpose"] = "iterate".into();
            ask.body["worktree_trigger"] = "manual".into();
            ask.body["steps"] = json!([step]);
            ask.body.as_object_mut().unwrap().remove("arch");
            let asked = json!({"request":ask.to_json()});
            for (worker, site) in [(&peer, &arm), (&owner, &x86)] {
                let h = site.h.as_ref();
                assert_eq!(
                    worker.route(h, &ask).await.unwrap().as_deref(),
                    Some(LINUX),
                    "{step}"
                );
                assert_eq!(
                    worker.validate_local(h, &asked, None, None).await.is_ok(),
                    h.host() == Some(LINUX)
                );
            }
            ask.env.host = Some(MAC.into());
            assert!(peer.request(arm.h.clone(), &ask).await.is_err());
            assert!(arm.h.doc_get(&key(id)).await.unwrap().is_none());
            ask.env.host = Some(LINUX.into());
            owner.request(x86.h.clone(), &ask).await.unwrap();
            owner.drained().await;
            let row = get(x86.h.as_ref(), id).await.unwrap().value;
            assert_eq!(row["host"], LINUX);
            assert_eq!(row["status"], "not-run", "{row}");
            assert_eq!(row["reason"], "reserved check name");
            assert!(row["not_run_cause"].is_null());
            assert_eq!(row["published"], true);
        }
    }

    #[tokio::test]
    async fn a_reserved_only_landing_holds_both_task_places_after_checkout_fails() {
        for name in ["checks-lint", "checks-units"] {
            let dir = tempfile::tempdir().unwrap();
            let repo = dir.path();
            origin(repo);
            fs::write(
                repo.join("units/demo/recipe.toml"),
                format!("repo='hgl-ai'\nunit='demo'\n[[step]]\nname='{name}'\nrun='false'\n"),
            )
            .unwrap();
            git(repo, &["commit", "-am", "only a reserved step"]);
            let head = git(repo, &["rev-parse", "HEAD"]);
            let (memory, _) = fleet();
            let mut linux = Site::new(&memory, LINUX).await;
            let mut mac = Site::new(&memory, MAC).await;
            linux.set_judge(Some("hgl-ai")).await;
            mac.set_judge(Some("hgl-ai")).await;
            // Only the first consumer has the unactivated recipe.
            let mut cfg = mac.worker.lane.cfg.clone();
            cfg.placement_sources
                .insert("hgl-ai".into(), repo.to_str().unwrap().into());
            let mut lane = Lane::for_shell(cfg).await.unwrap();
            lane.exec = mac.worker.lane.exec.clone();
            lane.arch = mac.worker.lane.arch.clone();
            mac.worker = Worker::new(lane);
            let mut event = landed(&head);
            event.env.about.as_mut().unwrap().repo = Some("hgl-ai".into());
            event.body["units"][0]["platforms"] = json!(["linux-x86_64"]);
            let id = next_id(&event, "demo-linux-x86_64");
            for site in [&mac, &linux] {
                site.checkout_for(repo, "hgl-ai", false);
                site.worker.handle(site.h.clone(), &event).await.unwrap();
                site.worker.drained().await;
            }
            for site in [&mac, &linux] {
                let h = site.h.as_ref();
                let end = ended(h, event.place.seq).await;
                site.worker
                    .record_landing(h, "hgl-ai", 1007, end)
                    .await
                    .unwrap();
                let key = format!("doc.builder.retire.{}.hgl-ai.1007", h.host().unwrap());
                let task = h.doc_get(&key).await.unwrap().unwrap().value;
                assert_eq!(task["builds"], json!([id]));
                assert_ne!(task["done"], true, "{task}");
                assert!(!site.root.path().join("removed").exists());
            }
            let row = get(linux.h.as_ref(), &id).await.unwrap().value;
            assert_eq!(row["host"], LINUX);
            assert_eq!(row["status"], "not-run", "{row}");
            assert_eq!(row["reason"], "reserved check name");
            assert!(row["not_run_cause"].is_null());
            assert_eq!(row["published"], true);
        }
    }

    #[tokio::test]
    async fn reserved_checks_do_not_block_the_next_landing_on_either_consumer() {
        for (filter, applies) in [
            ("platforms=['macos']", false),
            ("arch=['aarch64']", false),
            ("platforms=['linux']", true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let repo = dir.path();
            origin(repo);
            let recipe = RECIPE.replace("repo='demo'", "repo='hgl-ai'");
            fs::write(
                repo.join("units/demo/recipe.toml"),
                format!("{recipe}[[step]]\nname='checks-lint'\nrun='false'\n{filter}\n"),
            )
            .unwrap();
            let next = repo.join("units/next");
            fs::create_dir(&next).unwrap();
            fs::write(
                next.join("recipe.toml"),
                recipe.replace("unit='demo'", "unit='next'"),
            )
            .unwrap();
            fs::write(next.join("unit.toml"), "name='next'\n").unwrap();
            fs::write(next.join("tests.toml"), "").unwrap();
            git(repo, &["add", "."]);
            git(repo, &["commit", "-m", "reserved check in one unit"]);
            let head = git(repo, &["rev-parse", "HEAD"]);
            let (memory, _) = fleet();
            let mut linux = Site::new(&memory, LINUX).await;
            let mut mac = Site::new(&memory, MAC).await;
            for site in [&mut linux, &mut mac] {
                site.set_judge(Some("hgl-ai")).await;
                let mut cfg = site.worker.lane.cfg.clone();
                cfg.placement_sources
                    .insert("hgl-ai".into(), repo.to_str().unwrap().into());
                let mut lane = Lane::for_shell(cfg).await.unwrap();
                lane.exec = site.worker.lane.exec.clone();
                lane.arch = site.worker.lane.arch.clone();
                site.worker = Worker::new(lane);
            }
            linux.checkout_for(repo, "hgl-ai", false);
            let mut first = landed(&head);
            first.env.about.as_mut().unwrap().repo = Some("hgl-ai".into());
            first.body["units"][0]["platforms"] = json!(["linux-x86_64"]);
            let mut second = first.clone();
            second.env.id = "next-landing".into();
            second.env.about.as_mut().unwrap().issue = Some(1008);
            second.body["units"][0]["unit"] = "next".into();
            let mut peer = mac.serve().await;
            memory.inject("evt.lander.landed", first.encode());
            memory.inject("evt.lander.landed", second.encode());
            handled(&mut peer).await;
            let mut owner = linux.serve().await;
            handled(&mut owner).await;
            linux.worker.drained().await;
            for (event, unit) in [(&first, "demo"), (&second, "next")] {
                let id = next_id(event, &format!("{unit}-linux-x86_64"));
                let row = get(linux.h.as_ref(), &id).await.unwrap().value;
                assert_eq!(row["host"], LINUX);
                assert_eq!(row["published"], true);
                if unit == "demo" && applies {
                    assert_eq!(row["status"], "not-run", "{row}");
                    assert_eq!(row["reason"], "reserved check name");
                    assert!(row["not_run_cause"].is_null());
                } else {
                    assert_eq!(row["status"], "pass", "{row}");
                }
            }
            peer.stop().await.unwrap();
            owner.stop().await.unwrap();
        }
    }

    #[tokio::test]
    async fn both_event_consumers_wait_for_the_whole_landing_in_either_order() {
        let repo = tempfile::tempdir().unwrap();
        let head = origin(repo.path());
        for mac_first in [false, true] {
            let (memory, _) = fleet();
            let linux = Site::new(&memory, LINUX).await;
            let mac = Site::new(&memory, MAC).await;
            let (a, b) = if mac_first {
                (&mac, &linux)
            } else {
                (&linux, &mac)
            };
            a.checkout(repo.path(), false);
            b.checkout(repo.path(), false);
            let owner_a = a.worker.start(a.h.clone()).await.unwrap();
            let owner_b = b.worker.start(b.h.clone()).await.unwrap();
            let mut first = a.serve().await;
            for (site, id) in [(&linux, FIRST), (&mac, SECOND)] {
                let h = site.h.as_ref();
                let mut r = record(id, "pass");
                r["host"] = h.host().unwrap().into();
                r["issue"] = 1007.into();
                r["started_at"] = "20261201T120000Z".into();
                r["published"] = true.into();
                let r = placed(h, r).await;
                h.doc_create(&key(id), r).await.unwrap();
            }
            let artifacts = async |h: &dyn Hub| {
                let mut rows = records(h).await.unwrap();
                rows.retain(|r| r["purpose"] == "artifact");
                rows
            };
            let mut event = landed(&head);
            event.place = memory.inject("evt.lander.landed", event.encode());
            let of = event.env.about.as_ref().unwrap();
            let about = json!({"repo":"demo","issue":1007,"pr":of.pr,"head":of.head});
            let decision = json!({"env":{"id":"decision","kind":"evt.coordinator.decision","v":2,
                "time":"20261218T172001Z","sender":"coordinator","about":about},
                "body":{"action":"landed","state":"applied","trigger":event.place.seq,"rule":"end","to":null,"reason":"task ended","candidates":[]}});
            memory.inject(
                "evt.coordinator.decision",
                serde_json::to_vec(&decision).unwrap(),
            );
            let peer_platform = b.worker.lane.platform();
            let peer_id = next_id(&event, &format!("demo-{peer_platform}"));
            let peer = memory.gate(&format!("put:{}", key(&peer_id)));
            handled(&mut first).await;
            tokio::join!(a.worker.drained(), peer.reached());
            let rows = artifacts(a.h.as_ref()).await;
            let first_row = rows
                .iter()
                .find(|r| r["host"] == a.h.host().unwrap())
                .unwrap();
            assert_eq!(first_row["status"], "pass", "{first_row}");
            assert!(
                rows.iter()
                    .all(|r| r["id"] != peer_id.as_str() || r["status"] != "pass")
            );
            for site in [a, b] {
                assert!(!site.root.path().join("removed").exists());
            }
            peer.open();
            let mut second = b.serve().await;
            handled(&mut second).await;
            b.worker.drained().await;
            let rows = artifacts(a.h.as_ref()).await;
            assert_eq!(rows.len(), 2);
            for row in &rows {
                assert_eq!(row["status"], "pass", "{row}");
            }
            memory
                .until(|m| {
                    m.writes()
                        .iter()
                        .filter(|w| {
                            w.name.starts_with("doc.builder.retire.") && w.value["done"] == true
                        })
                        .count()
                        == 2
                })
                .await;
            first.stop().await.unwrap();
            second.stop().await.unwrap();
            owner_a.abort();
            owner_b.abort();
            for site in [a, b] {
                site.worker.handle(site.h.clone(), &event).await.unwrap();
                site.worker.reconcile_runs(site.h.clone()).await.unwrap();
                site.worker.drained().await;
                site.ran_once();
                let host = site.h.host().unwrap();
                assert_eq!(
                    fs::read_to_string(site.root.path().join("removed")).unwrap(),
                    format!("{host}=demo=1007\n")
                );
                for r in &rows {
                    let id = r["id"].as_str().unwrap();
                    let owns = r["host"] == host;
                    assert_eq!(
                        owns,
                        r["platform"] == site.worker.lane.exec.platform().as_str()
                    );
                    assert_eq!(
                        site.worker
                            .lane
                            .cfg
                            .root
                            .join("artifacts")
                            .join(id)
                            .is_dir(),
                        owns
                    );
                    assert_eq!(site.worker.lane.log_dir(id).is_ok(), owns);
                }
            }
            assert_eq!(
                memory
                    .stored()
                    .iter()
                    .filter(|s| s.subject == "evt.builder.built")
                    .count(),
                2
            );
            assert!(
                memory
                    .stored()
                    .iter()
                    .all(|s| s.subject != "evt.builder.not_run")
            );
        }
    }

    /// hgl-ai#3507: deploy could never verify the program of such a pass.
    #[tokio::test]
    async fn a_landed_pass_from_before_the_commit_stamp_is_built_again_once() {
        let repo = tempfile::tempdir().unwrap();
        origin(repo.path());
        let recipe = RECIPE.replace("repo='demo'", "repo='hgl-ai'").replace(
            "true",
            "printenv HGL_AI_BUILD_\"\"COMMIT >> $HGL_AI_BUILD_DIR/stamps",
        );
        fs::write(repo.path().join("units/demo/recipe.toml"), &recipe).unwrap();
        git(repo.path(), &["commit", "-am", "recipe"]);
        let version = git(repo.path(), &["rev-parse", "HEAD"]);
        git(repo.path(), &["commit", "--allow-empty", "-m", "landed"]);
        let head = git(repo.path(), &["rev-parse", "HEAD"]);
        let (memory, _) = fleet();
        let site = Site::new(&memory, LINUX).await;
        fs::write(
            site.worker
                .lane
                .cfg
                .installed_recipes("hgl-ai")
                .join("demo"),
            &recipe,
        )
        .unwrap();
        site.checkout_for(repo.path(), "hgl-ai", false);
        let h = site.h.as_ref();
        let mut event = landed(&head);
        event.env.about.as_mut().unwrap().repo = Some("hgl-ai".into());
        event.body["units"][0]["platforms"] = json!(["linux-x86_64"]);
        site.worker.handle(site.h.clone(), &event).await.unwrap();
        site.worker.drained().await;
        let rows = records(h).await.unwrap();
        let [first] = rows.as_slice() else {
            panic!("{rows:?}")
        };
        assert_eq!(first["status"], "pass", "{first}");
        assert_eq!(first["stamp"], version.as_str());

        // Leave it as an older builder did: no stamp in the inputs or the record.
        let old_id = first["id"].as_str().unwrap().to_owned();
        let mut old = first.clone();
        old.as_object_mut().unwrap().remove("stamp");
        old["fingerprint"] = CLAIM.into();
        old["work_key"] = "unstamped".into();
        owner::replace(h, &key(&old_id), old.clone()).await.unwrap();
        owner::replace(
            h,
            first["fingerprint"].as_str().unwrap(),
            json!({"id":THIRD}),
        )
        .await
        .unwrap();
        let mut gone = record(THIRD, "not-run");
        gone["published"] = true.into();
        h.doc_create(&key(THIRD), gone).await.unwrap();
        // The landing alone keeps the saved result.
        site.worker.handle(site.h.clone(), &event).await.unwrap();
        site.worker.drained().await;
        assert_eq!(get(h, &old_id).await.unwrap().value, old);

        // The builder stops between the replacement and the new build.
        let next = site.worker.replace_unstamped(h, &old_id).await;
        let by = next.unwrap().unwrap()["id"].as_str().unwrap().to_owned();
        assert_eq!(get(h, &old_id).await.unwrap().value["replaced"]["by"], by);
        assert!(h.doc_get(&key(&by)).await.unwrap().is_none());
        for _ in 0..2 {
            site.worker.reconcile_runs(site.h.clone()).await.unwrap();
            site.worker.handle(site.h.clone(), &event).await.unwrap();
            site.worker.drained().await;
        }
        let new = get(h, &by).await.unwrap().value;
        assert_eq!(new["status"], "pass", "{new}");
        assert_eq!(new["stamp"], version.as_str());
        assert_eq!(new["asked"], old["asked"]);
        assert_eq!(new["retry_of"], old_id.as_str());
        assert!(new["reused"].is_null(), "{new}");
        let stamps = || fs::read_to_string(site.root.path().join("build/stamps")).unwrap();
        assert_eq!(stamps(), format!("{version}\n{version}\n"));
        assert_eq!(records(h).await.unwrap().len(), 3);

        // Deploy asks for a retry of what it had chosen. It gets the same work.
        let saved = get(h, &old_id).await.unwrap().value;
        let again = site.worker.again(site.h.clone(), &event, &saved, "again");
        let again = again.await.unwrap().value.unwrap();
        site.worker.drained().await;
        let again = get(h, again["id"].as_str().unwrap()).await.unwrap().value;
        assert_eq!(again["reused"]["from"], by, "{again}");
        assert_eq!(again["stamp"], version.as_str());
        let built = memory.stored();
        let built = built.iter().filter(|s| s.subject == "evt.builder.built");
        let bodies: Vec<_> = built.map(|s| s.decode().unwrap().body).collect();
        assert_eq!(bodies.len(), 3);
        assert!(bodies.iter().all(|b| b["stamp"].is_null()));
    }

    /// hgl-ai#4085: deploy and the hub's rights read them there, and no event has them.
    #[tokio::test]
    async fn the_record_of_an_artifact_has_the_files_of_its_landed_commit() {
        let repo = tempfile::tempdir().unwrap();
        origin(repo.path());
        let rights = "\n# Its rights: \u{e9}\nunit = 'demo'\n\n";
        fs::create_dir_all(repo.path().join("contracts/demo")).unwrap();
        fs::write(repo.path().join("contracts/demo/hub.toml"), rights).unwrap();
        git(repo.path(), &["add", "."]);
        git(repo.path(), &["commit", "-m", "landed"]);
        let head = git(repo.path(), &["rev-parse", "HEAD"]);
        let (memory, _) = fleet();
        let site = Site::new(&memory, LINUX).await;
        site.checkout(repo.path(), false);
        let h = site.h.as_ref();
        let mut event = landed(&head);
        event.body["units"][0]["platforms"] = json!(["linux-x86_64"]);
        site.worker.handle(site.h.clone(), &event).await.unwrap();
        site.worker.drained().await;
        let rows = records(h).await.unwrap();
        let [row] = rows.as_slice() else {
            panic!("{rows:?}")
        };
        assert_eq!(row["status"], "pass", "{row}");
        assert_eq!(row["head"], head.as_str());
        let files = json!({"contracts/demo/hub.toml":rights,
            "units/demo/unit.toml":"name='demo'\n"});
        assert_eq!(row["files"], files);
        let mut contracts = Contracts::built().unwrap();
        let errors = contracts.check_value("doc.builder.build.v2", row);
        assert!(errors.iter().all(|e| !e.contains("files")), "{errors:?}");
        let sent = memory.stored();
        let built = sent.iter().find(|s| s.subject == "evt.builder.built");
        assert!(built.unwrap().decode().unwrap().body["files"].is_null());
    }

    /// The gate made it, so its work stays in force for the gate.
    #[tokio::test]
    async fn an_unstamped_restatement_of_a_gate_can_be_retried() {
        let (memory, _) = fleet();
        let site = Site::new(&memory, LINUX).await;
        site.control("draining").await;
        let h = site.h.as_ref();
        let mut gate = record(FIRST, "pass");
        let mut body = ready(SECOND).body;
        body["repo"] = "hgl-ai".into();
        body["purpose"] = "artifact".into();
        let mut old = record(SECOND, "pass");
        for r in [&mut gate, &mut old] {
            r["repo"] = "hgl-ai".into();
            r["published"] = true.into();
        }
        gate["purpose"] = "gate".into();
        old["purpose"] = "artifact".into();
        old["reused"] = json!({"from":FIRST,"host":LINUX,"how":"pass"});
        old["asked"] = json!({"event":{"body":body}});
        h.doc_create(&key(FIRST), gate.clone()).await.unwrap();
        h.doc_create(&key(SECOND), old.clone()).await.unwrap();
        let msg = landed(&"a".repeat(40));
        let refused = site.worker.again(site.h.clone(), &msg, &old, "again").await;
        assert!(refused.unwrap_err().to_string().contains("still in force"));
        for id in [FIRST, SECOND] {
            let next = site.worker.replace_unstamped(h, id).await.unwrap();
            assert_eq!(next.is_some(), id == SECOND);
        }
        assert_eq!(get(h, FIRST).await.unwrap().value, gate);
        let old = get(h, SECOND).await.unwrap().value;
        let again = site.worker.again(site.h.clone(), &msg, &old, "again").await;
        again.unwrap();
        site.worker.quiesce();
        site.worker.drained().await;
    }

    /// A pass from before the commit stamp.
    fn unstamped(id: &str, unit: &str) -> Value {
        let mut body = ready(id).body;
        let mut r = record(id, "pass");
        for part in [&mut body, &mut r] {
            part["repo"] = "hgl-ai".into();
            part["unit"] = unit.into();
            part["purpose"] = "artifact".into();
        }
        r["published"] = true.into();
        r["asked"] = json!({"event":{"body":body}});
        r
    }

    /// hgl-ai#3563: a release packs what passes, so it starts after each producer without a
    /// stamp is replaced, also where an earlier start had saved or queued it.
    #[tokio::test]
    async fn a_restart_starts_each_release_after_the_producers_are_replaced() {
        let (memory, _) = fleet();
        let site = Site::new(&memory, LINUX).await;
        site.control("draining").await;
        let h = site.h.as_ref();
        let saved = "20261218-170000-00000a";
        let mut release = unstamped(FIRST, "release");
        let next = site.worker.initial(h, saved, release["asked"].clone());
        release["replaced"] = json!({"by":saved});
        release["replacement"] = next.clone();
        let mut queued = next;
        queued["id"] = THIRD.into();
        for r in [release, unstamped(SECOND, "demo"), queued] {
            let name = key(r["id"].as_str().unwrap());
            h.doc_create(&name, r).await.unwrap();
        }
        let active = |id: &str| site.worker.active.lock().unwrap().contains_key(id);
        let gate = memory.gate(&format!("create:{}", key(saved)));
        let looked = async {
            gate.reached().await;
            let producer = get(h, SECOND).await.unwrap().value;
            let by = producer["replaced"]["by"].as_str().unwrap();
            assert_eq!(get(h, by).await.unwrap().value["status"], "queued");
            assert!(active(by) && !active(THIRD));
            gate.open();
        };
        let (started, ()) = tokio::join!(site.worker.reconcile_runs(site.h.clone()), looked);
        started.unwrap();
        assert!(active(saved) && active(THIRD));
        site.worker.quiesce();
        site.worker.drained().await;
    }

    /// hgl-ai#3563: the release waits for its producer without a slot.
    #[tokio::test(start_paused = true)]
    async fn a_release_waits_for_the_build_that_replaces_its_input() {
        // The second time the input is replaced while the release waits for activation.
        for late in [false, true] {
            let (memory, _) = fleet();
            let site = Site::new(&memory, LINUX).await;
            let (h, worker) = (site.h.as_ref(), &site.worker);
            let old = unstamped(FIRST, "demo");
            let next = worker.initial(h, SECOND, old["asked"].clone());
            let release = unstamped(THIRD, "release")["asked"].clone();
            for r in [old.clone(), worker.initial(h, THIRD, release)] {
                let name = key(r["id"].as_str().unwrap());
                h.doc_create(&name, r).await.unwrap();
            }
            let replace = async || {
                h.doc_create(&key(SECOND), next.clone()).await.unwrap();
                let mut old = old.clone();
                old["replaced"] = json!({"by":SECOND});
                owner::replace(h, &key(FIRST), old).await.unwrap();
            };
            let free = worker.slots.available_permits();
            let held = if late {
                Some(worker.slots.try_activation().unwrap())
            } else {
                replace().await;
                None
            };
            let mut d = get(h, THIRD).await.unwrap();
            let cancel = Cancel::default();
            let producer = async {
                let mut rows = h.doc_watch(&key(THIRD)).await.unwrap();
                let mut says = async |part: &str| loop {
                    let row = rows.next().await.unwrap().unwrap().value;
                    if row["reason"].as_str().is_some_and(|s| s.contains(part)) {
                        break;
                    }
                    assert_eq!(row["status"], "queued", "{row}");
                };
                if late {
                    says("waits for recipe activation").await;
                    replace().await;
                    drop(held);
                }
                says(SECOND).await;
                assert!(worker.slots.try_activation().is_some());
                assert_eq!(worker.slots.available_permits(), free);
                let mut done = next.clone();
                done["status"] = "pass".into();
                owner::replace(h, &key(SECOND), done).await.unwrap();
            };
            let (claimed, ()) = tokio::join!(worker.claim(h, &mut d, &cancel), producer);
            assert!(claimed.unwrap().is_some());
            assert_eq!(d.value["status"], "running");
        }
    }

    /// hgl-ai#3563: another package of the version will do, whatever the new build does.
    #[tokio::test(start_paused = true)]
    async fn a_release_with_a_package_of_the_version_waits_for_no_replacement() {
        let (memory, _) = fleet();
        let site = Site::new(&memory, LINUX).await;
        let (h, worker) = (site.h.as_ref(), &site.worker);
        let other = "20261218-163400-4c2a18";
        let mut old = unstamped(FIRST, "demo");
        old["status"] = "fail".into();
        old["version"] = "b".repeat(40).into();
        old["replaced"] = json!({"by":SECOND});
        let mut package = unstamped(other, "demo");
        package["version"] = old["version"].clone();
        let next = worker.initial(h, SECOND, old["asked"].clone());
        for r in [old, package, next] {
            let name = key(r["id"].as_str().unwrap());
            h.doc_create(&name, r).await.unwrap();
        }
        let release = unstamped(THIRD, "release")["asked"].clone();
        let release = worker.initial(h, THIRD, release);
        // Its files are gone.
        let waits = worker.replaced_input(h, &release).await.unwrap();
        assert_eq!(waits.unwrap().id, SECOND);
        fs::create_dir_all(worker.lane.cfg.root.join("artifacts").join(other)).unwrap();
        let waits = worker.replaced_input(h, &release).await.unwrap();
        assert!(waits.is_none());
    }

    /// Follow the queued record of the release `THIRD` until it says that it waits for `id`.
    async fn release_waits_for(h: &dyn Hub, id: &str) {
        let mut rows = h.doc_watch(&key(THIRD)).await.unwrap();
        loop {
            let row = rows.next().await.unwrap().unwrap().value;
            assert!(pending(&row), "{row}");
            if row["reason"].as_str().is_some_and(|s| s.contains(id)) {
                return;
            }
        }
    }

    /// hgl-ai#4996: `fresh` marks the old build first, and then submits the new one.
    #[tokio::test(start_paused = true)]
    async fn a_release_waits_for_a_saved_replacement_that_has_no_record() {
        let other = "20261218-170000-00000a";
        // Another build can have taken the ID, and the replacement then gets another one.
        // The mark can be on a gate, whose work the input reused.
        for (taken, gate) in [(false, false), (true, false), (false, true)] {
            let (memory, _) = fleet();
            let site = Site::new(&memory, LINUX).await;
            let (h, worker) = (site.h.as_ref(), &site.worker);
            let input = unstamped(FIRST, "demo");
            let mut next = worker.initial(h, SECOND, input["asked"].clone());
            let mut marked = input.clone();
            if gate {
                let mut input = input;
                input["reused"] = json!({"from":other,"host":LINUX,"how":"pass"});
                h.doc_create(&key(FIRST), input).await.unwrap();
                marked["id"] = other.into();
                marked["purpose"] = "gate".into();
            }
            let from = key(marked["id"].as_str().unwrap());
            marked["replaced"] = json!({"by":SECOND});
            marked["replacement"] = next.clone();
            h.doc_create(&from, marked.clone()).await.unwrap();
            if taken {
                let mut foreign = unstamped(SECOND, "demo");
                foreign["host"] = MAC.into();
                h.doc_create(&key(SECOND), foreign).await.unwrap();
            }
            let release = unstamped(THIRD, "release")["asked"].clone();
            let release = worker.initial(h, THIRD, release);
            h.doc_create(&key(THIRD), release).await.unwrap();
            let mut d = get(h, THIRD).await.unwrap();
            let cancel = Cancel::default();
            let producer = async {
                release_waits_for(h, SECOND).await;
                if taken {
                    next["id"] = other.into();
                    marked["replaced"]["by"] = other.into();
                    marked["replacement"] = next.clone();
                    owner::replace(h, &from, marked).await.unwrap();
                    release_waits_for(h, other).await;
                }
                let id = key(next["id"].as_str().unwrap());
                h.doc_create(&id, next.clone()).await.unwrap();
                // The release looks again, and finds the record.
                let looks = memory.gate(&format!("newest:{PREFIX}"));
                looks.reached().await;
                looks.open();
                assert!(worker.slots.try_activation().is_some());
                next["status"] = "pass".into();
                owner::replace(h, &id, next).await.unwrap();
                id
            };
            let (claimed, id) = tokio::join!(worker.claim(h, &mut d, &cancel), producer);
            assert!(claimed.unwrap().is_some());
            let writes = memory.writes();
            let at = |name: &str, status: &str| {
                let mut all = writes.iter();
                all.position(|w| w.name == name && w.value["status"] == status)
            };
            let (built, started) = (at(&id, "pass"), at(&key(THIRD), "running"));
            assert!(built.is_some() && built < started, "{built:?} {started:?}");
        }
    }

    /// A builder with the package `FIRST` of `demo`. Gives the record of that too, and that
    /// of the release `THIRD`, which is not submitted.
    async fn packing(memory: &MemoryHub, repo: &Path, version: &str) -> (Site, Value, Value) {
        let head = git(repo, &["rev-parse", "HEAD"]);
        let site = Site::new(memory, LINUX).await;
        site.checkout(repo, false);
        let (h, worker) = (site.h.as_ref(), &site.worker);
        worker.lane.refresh_recipe("demo", "release").unwrap();
        let queued = |id: &str, unit: &str| {
            let body = json!({"id":id,"repo":"demo","unit":unit,"head":head,
                "purpose":"artifact","platform":"linux","arch":"x86_64"});
            worker.initial(h, id, json!({"event":{"body":body}}))
        };
        let mut old = queued(FIRST, "demo");
        old["status"] = "pass".into();
        old["published"] = true.into();
        old["version"] = version.into();
        old["package_present"] = true.into();
        fs::create_dir_all(worker.lane.cfg.root.join("artifacts").join(FIRST)).unwrap();
        h.doc_create(&key(FIRST), old.clone()).await.unwrap();
        let release = queued(THIRD, "release");
        (site, old, release)
    }

    /// Submit `release`, and hold it at the write after which its record is `so`.
    async fn submit_and_hold(
        memory: &MemoryHub,
        site: &Site,
        release: Value,
        so: impl Fn(&Value) -> bool,
    ) -> hgl_ai_kit::hub::memory::Gate {
        let wrote = format!("wrote:{}", key(THIRD));
        let mut held = memory.gate(&wrote);
        let sent = site.worker.submit(site.h.clone(), release).await;
        sent.unwrap();
        loop {
            held.reached().await;
            let row = get(site.h.as_ref(), THIRD).await.unwrap().value;
            assert!(pending(&row), "{row}");
            if so(&row) {
                return held;
            }
            let next = memory.gate(&wrote);
            held.open();
            held = next;
        }
    }

    /// Replace the package `FIRST` with the build `SECOND`, without running that. Gives its
    /// record, which is queued, and the revision.
    async fn replace_first(h: &dyn Hub, old: &Value) -> (Value, hgl_ai_kit::hub::Revision) {
        let mut marked = old.clone();
        marked["replaced"] = json!({"by":SECOND});
        owner::replace(h, &key(FIRST), marked).await.unwrap();
        let mut next = old.clone();
        next["id"] = SECOND.into();
        next["status"] = "queued".into();
        let revision = h.doc_create(&key(SECOND), next.clone()).await.unwrap();
        (next, revision)
    }

    /// `SECOND` has passed, and its files are here.
    async fn pass_second(site: &Site, (mut next, revision): (Value, hgl_ai_kit::hub::Revision)) {
        let artifacts = site.worker.lane.cfg.root.join("artifacts");
        fs::create_dir_all(artifacts.join(SECOND)).unwrap();
        next["status"] = "pass".into();
        let written = site.h.doc_update(&key(SECOND), next, revision).await;
        written.unwrap();
    }

    /// The release `THIRD` went back to the queue once and then packed `build`.
    async fn packed_after_all(memory: &MemoryHub, h: &dyn Hub, build: &str) {
        let release = get(h, THIRD).await.unwrap().value;
        assert_eq!(release["packed"][0]["build"], build, "{release}");
        assert_eq!(release["status"], "pass", "{release}");
        let writes = memory.writes();
        let of_release = writes.iter().filter(|w| w.name == key(THIRD));
        let states: Vec<_> = of_release.map(|w| w.value["status"].clone()).collect();
        let went_back = |w: &[Value]| w[0] == "running" && w[1] == "queued";
        let times = states.windows(2).filter(|w| went_back(w)).count();
        assert_eq!(times, 1, "{states:?}");
    }

    /// hgl-ai#4996: with the real order of the writes of `fresh`.
    #[tokio::test]
    async fn a_release_packs_the_build_of_a_fresh_that_it_met_half_done() {
        let repo = tempfile::tempdir().unwrap();
        let version = origin(repo.path());
        let head = add_release(repo.path());
        // The second time the release has left the queue before `fresh` marks its input.
        for late in [false, true] {
            let (memory, _) = fleet();
            let (site, old, release) = packing(&memory, repo.path(), &version).await;
            let (h, worker) = (site.h.as_ref(), &site.worker);
            let held = if late {
                let running = |r: &Value| r["status"] == "running";
                Some(submit_and_hold(&memory, &site, release.clone(), running).await)
            } else {
                None
            };
            let ask = landed(&head);
            let by = next_id(&ask, "fresh");
            let submits = memory.gate(&format!("create:{}", key(&by)));
            let meets = async {
                submits.reached().await;
                assert_eq!(get(h, FIRST).await.unwrap().value["replaced"]["by"], by);
                assert!(h.doc_get(&key(&by)).await.unwrap().is_none());
                match held {
                    Some(held) => held.open(),
                    None => {
                        let sent = worker.submit(site.h.clone(), release).await;
                        sent.unwrap();
                    }
                }
                release_waits_for(h, &by).await;
                submits.open();
            };
            // An error ends the test here: `meets` would wait for the write for ever.
            let fresh = async {
                let made = worker.again(site.h.clone(), &ask, &old, "fresh").await;
                assert_eq!(made.unwrap().value.unwrap()["id"], by.as_str());
            };
            tokio::join!(fresh, meets);
            worker.drained().await;
            let new = get(h, &by).await.unwrap().value;
            assert_eq!(new["status"], "pass", "{new}");
            let release = get(h, THIRD).await.unwrap().value;
            assert_eq!(release["packed"][0]["build"], by.as_str(), "{release}");
            assert_eq!(release["status"], "pass", "{release}");
        }
    }

    /// hgl-ai#4996: a build in another checkout can end between two looks of the release.
    #[tokio::test]
    async fn a_release_packs_a_replacement_that_passes_after_it_found_none() {
        let repo = tempfile::tempdir().unwrap();
        let version = origin(repo.path());
        add_release(repo.path());
        let (memory, _) = fleet();
        let (mut site, old, release) = packing(&memory, repo.path(), &version).await;
        let missing = Arc::new(tokio::sync::Barrier::new(2));
        site.worker.missing_input = Some(missing.clone());
        let (h, worker) = (site.h.as_ref(), &site.worker);
        let scenario = async {
            let takes_tree = |r: &Value| r["taking_tree"] == true;
            let held = submit_and_hold(&memory, &site, release, takes_tree).await;
            let second = replace_first(h, &old).await;
            held.open();
            // Meet the worker after package choice, before it reads history again.
            // Counting history reads can let the replacement pass too soon (hgl-ai#6098).
            tokio::select! {
                _ = missing.wait() => {}
                () = worker.drained() => panic!("release ended before reporting a missing input"),
            }
            pass_second(&site, second).await;
            missing.wait().await;
            worker.drained().await;
        };
        // test-sleeps: exception: hang guard around the release's missing input and completion
        tokio::time::timeout(std::time::Duration::from_secs(60), scenario)
            .await
            .expect("release stalled while choosing or packing its replacement");
        packed_after_all(&memory, h, SECOND).await;
    }

    /// hgl-ai#4996: its inputs change while it waits for the result of an equal release.
    #[tokio::test]
    async fn a_release_that_followed_another_packs_the_replacement() {
        let leader = "20261218-170000-00000a";
        let repo = tempfile::tempdir().unwrap();
        let version = origin(repo.path());
        add_release(repo.path());
        // It takes over the work of the leader, or could take over its result.
        for end in ["not-run", "pass"] {
            let (memory, _) = fleet();
            let (site, old, release) = packing(&memory, repo.path(), &version).await;
            let h = site.h.as_ref();
            let mut leads = release.clone();
            let chosen = |r: &Value| r["fingerprint"].is_string();
            let held = submit_and_hold(&memory, &site, release, chosen).await;
            let row = get(h, THIRD).await.unwrap().value;
            assert_eq!(row["packed"][0]["build"], FIRST, "{row}");
            let claim = row["fingerprint"].as_str().unwrap();
            leads["id"] = leader.into();
            leads["status"] = "running".into();
            leads["published"] = true.into();
            leads["fingerprint"] = claim.into();
            leads["packed"] = row["packed"].clone();
            let revision = h.doc_create(&key(leader), leads.clone()).await.unwrap();
            h.doc_create(claim, json!({"id":leader})).await.unwrap();
            let follows = memory.gate(&format!("get:{}", key(leader)));
            held.open();
            follows.reached().await;
            let second = replace_first(h, &old).await;
            pass_second(&site, second).await;
            // The answer that it holds says that the leader runs.
            follows.open();
            leads["status"] = end.into();
            h.doc_update(&key(leader), leads, revision).await.unwrap();
            site.worker.drained().await;
            packed_after_all(&memory, h, SECOND).await;
            let release = get(h, THIRD).await.unwrap().value;
            assert!(release["reused"].is_null(), "{release}");
            assert_ne!(release["fingerprint"], claim);
            // The claim of the old inputs is the leader's, if that has judged them.
            let claimed = h
                .doc_get(claim)
                .await
                .unwrap()
                .map(|d| d.value["id"].clone());
            assert_eq!(claimed, (end == "pass").then(|| json!(leader)));
        }
    }

    /// hgl-ai#3563: a build that has the ID says nothing of whether this host can build.
    #[tokio::test(start_paused = true)]
    async fn a_fresh_whose_id_is_taken_is_still_refused_where_it_cannot_run() {
        let (memory, _) = fleet();
        let site = Site::new(&memory, LINUX).await;
        site.control("draining").await;
        let h = site.h.as_ref();
        let ask = landed(&"a".repeat(40));
        let taken = next_id(&ask, "fresh");
        let mut old = record(FIRST, "pass");
        old["published"] = true.into();
        old["asked"] = json!({"request":{"env":{},"body":ready(FIRST).body}});
        let mut other = record(&taken, "pass");
        other["host"] = MAC.into();
        h.doc_create(&key(FIRST), old.clone()).await.unwrap();
        h.doc_create(&key(&taken), other).await.unwrap();
        let recipe = site.worker.lane.cfg.installed_recipes("demo").join("demo");
        fs::write(&recipe, format!("{RECIPE}needs=['sdk:compiler']\n")).unwrap();
        let fresh = || site.worker.again(site.h.clone(), &ask, &old, "fresh");
        assert!(fresh().await.is_err());
        assert_eq!(get(h, FIRST).await.unwrap().value, old);

        fs::write(&recipe, RECIPE).unwrap();
        let made = fresh().await.unwrap().value.unwrap();
        assert_ne!(made["id"], taken.as_str());
        let row = get(h, FIRST).await.unwrap().value;
        assert_eq!(row["replaced"]["by"], made["id"]);
        site.worker.quiesce();
        site.worker.drained().await;
    }

    /// hgl-ai#5053: `fresh` corrects `package_present` in the record that it replaces.
    #[tokio::test(start_paused = true)]
    async fn the_first_fresh_replaces_an_artifact_whose_presence_is_wrong() {
        for present in [false, true] {
            let (memory, _) = fleet();
            let site = Site::new(&memory, LINUX).await;
            site.control("draining").await;
            let h = site.h.as_ref();
            let root = &site.worker.lane.cfg.root;
            let head = "a".repeat(40);
            let placement = root.join("placement").join(&head);
            fs::create_dir_all(&placement).unwrap();
            fs::write(placement.join("demo"), RECIPE).unwrap();
            if present {
                fs::create_dir_all(root.join("artifacts").join(FIRST)).unwrap();
            }
            let mut body = ready(FIRST).body;
            body["purpose"] = "artifact".into();
            let mut old = record(FIRST, "pass");
            old["purpose"] = "artifact".into();
            old["published"] = true.into();
            old["package_present"] = (!present).into();
            old["asked"] = json!({"event":{"body":body}});
            h.doc_create(&key(FIRST), old.clone()).await.unwrap();

            let ask = landed(&head);
            let made = site.worker.again(site.h.clone(), &ask, &old, "fresh").await;
            let made = made.unwrap().value.unwrap();
            let row = get(h, FIRST).await.unwrap().value;
            assert_eq!(row["package_present"], present);
            assert_eq!(row["replaced"]["by"], made["id"]);
            assert_eq!(row["replaced"]["override"], ask.env.id.as_str());
            let new = get(h, made["id"].as_str().unwrap()).await.unwrap().value;
            assert_eq!(new["status"], "queued");
            assert_eq!(new["replaces"], FIRST);
            site.worker.quiesce();
            site.worker.drained().await;
        }
    }

    /// hgl-ai#3563: the ID of a replacement is not reserved until its build is submitted.
    #[tokio::test]
    async fn a_replacement_whose_id_another_host_took_gets_another_one() {
        let (memory, _) = fleet();
        let site = Site::new(&memory, LINUX).await;
        site.control("draining").await;
        let h = site.h.as_ref();
        let old = unstamped(FIRST, "demo");
        h.doc_create(&key(FIRST), old.clone()).await.unwrap();
        let next = site.worker.replace_unstamped(h, FIRST).await;
        let next = next.unwrap().unwrap();
        let taken = next["id"].as_str().unwrap();
        let mut other = unstamped(taken, "demo");
        other["host"] = MAC.into();
        h.doc_create(&key(taken), other.clone()).await.unwrap();
        let conflict = get(h, FIRST).await.unwrap().value;
        let submitted = async || {
            let row = get(h, FIRST).await.unwrap().value;
            let by = row["replaced"]["by"].as_str().unwrap().to_owned();
            assert_ne!(by, taken);
            assert_eq!(row["replacement"]["id"], by.as_str());
            let build = get(h, &by).await.unwrap().value;
            assert_eq!(build["host"], LINUX);
            assert_eq!(build["asked"], old["asked"]);
            assert_eq!(get(h, taken).await.unwrap().value, other);
            by
        };
        // The other host was first in the same start.
        let sent = site.worker.submit_replacement(&site.h, FIRST, next.clone());
        sent.await.unwrap();
        submitted().await;

        // The builder stopped before it could submit its own.
        owner::replace(h, &key(FIRST), conflict.clone())
            .await
            .unwrap();
        let mut repaired = Vec::new();
        for _ in 0..2 {
            site.worker.reconcile_runs(site.h.clone()).await.unwrap();
            repaired.push(submitted().await);
        }
        assert_eq!(repaired[0], repaired[1]);

        // The replacement of a `fresh` too. The same `fresh` again then gets that build.
        let ask = landed(&"a".repeat(40));
        let mut fresh = conflict;
        fresh["replaced"]["override"] = ask.env.id.clone().into();
        fresh["replacement"]["replaces"] = FIRST.into();
        owner::replace(h, &key(FIRST), fresh).await.unwrap();
        site.worker.reconcile_runs(site.h.clone()).await.unwrap();
        let by = submitted().await;
        let row = get(h, FIRST).await.unwrap();
        assert_eq!(row.value["replaced"]["override"], ask.env.id.as_str());
        let again = site
            .worker
            .again(site.h.clone(), &ask, &row.value, "fresh")
            .await;
        assert_eq!(again.unwrap().value.unwrap()["id"], by.as_str());

        // An older record does not have the replacement itself.
        let mut bare = row.value;
        bare.as_object_mut().unwrap().remove("replacement");
        for by in [by.as_str(), "20261218-170000-0000ff"] {
            bare["replaced"]["by"] = by.into();
            owner::replace(h, &key(FIRST), bare.clone()).await.unwrap();
            let mut later = Later::default();
            let row = get(h, FIRST).await.unwrap();
            let settled = site.worker.reconcile_run(&site.h, row, &mut later).await;
            settled.unwrap();
            assert!(later.replacements.is_empty(), "{by}");
        }
        site.worker.quiesce();
        site.worker.drained().await;
    }
}
