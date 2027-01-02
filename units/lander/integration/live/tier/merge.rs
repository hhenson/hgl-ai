use super::*;

async fn scoped_attempt(
    r: &Rig,
    journal: &mut Journal,
    peers: &Peers,
    scope: &[&str],
) -> Result<()> {
    let mut gate = peers.gate();
    gate.scope = scope;
    journal
        .attempt(
            &r.remote,
            r.staged.clone(),
            r.mark.clone(),
            &gate,
            async || Ok(peers.events.len() as u64),
        )
        .await
}

async fn leaf(ws: &GitWorkspace, file: &str, content: &str) -> Result<String> {
    let blob = ws
        .run_checked(
            &["hash-object", "-w", "--stdin"],
            None,
            Some(content.as_bytes()),
        )
        .await?;
    let tree = ws
        .run_checked(
            &["mktree"],
            None,
            Some(format!("100644 blob {}\t{file}\n", blob.trim()).as_bytes()),
        )
        .await?;
    Ok(tree.trim().to_owned())
}

#[derive(Clone, Copy)]
enum Sibling {
    Unrelated,
    ToContracts,
    WithinDemo,
}

async fn subtree(ws: &GitWorkspace, name: &str, child: &str) -> Result<String> {
    let tree = ws
        .run_checked(
            &["mktree"],
            None,
            Some(format!("040000 tree {child}\t{name}\n").as_bytes()),
        )
        .await?;
    Ok(tree.trim().to_owned())
}

async fn sibling(r: &Rig, how: Sibling) -> Result<Staged> {
    let ws = &r.primary;
    let original = leaf(ws, "base.rs", "1\n2\n3\n4\n5\n6\n7\n8\n9\n").await?;
    let edited = leaf(ws, "base.rs", "1\n2\n3\n4\n5\n6\n7\n8\nchanged\n").await?;
    let demo_original = subtree(ws, "demo", &original).await?;
    let demo_edited = subtree(ws, "demo", &edited).await?;
    let base = directory(ws, &r.staged.main, "units", &demo_original).await?;
    let head = directory(ws, &base, "units", &demo_edited).await?;
    let main = match how {
        Sibling::ToContracts => directory(ws, &base, "contracts", &original).await?,
        Sibling::WithinDemo => {
            let moved = subtree(ws, "moved", &original).await?;
            let demo_moved = subtree(ws, "demo", &moved).await?;
            directory(ws, &base, "units", &demo_moved).await?
        }
        Sibling::Unrelated => {
            let extra = leaf(ws, "other.rs", "unrelated\n").await?;
            let tree = ws
                .run_checked(
                    &["mktree"],
                    None,
                    Some(
                        format!(
                            "040000 tree {extra}\tcontracts\n040000 tree {demo_original}\tunits\n"
                        )
                        .as_bytes(),
                    ),
                )
                .await?;
            ws.commit_tree(
                tree.trim(),
                &[&base],
                "unrelated addition",
                &CommitIdentity {
                    name: "test".into(),
                    email: "test@example.invalid".into(),
                },
                Time::UNIX_EPOCH,
            )
            .await?
        }
    };
    ws.run_checked(&["update-ref", MAIN, &main], None, None)
        .await?;
    ws.run_checked(&["update-ref", "refs/pull/34/head", &head], None, None)
        .await?;
    ws.run_checked(&["update-ref", SOURCE, &head], None, None)
        .await?;
    let stage = r.remote.stage(34, &main, &head, Time::UNIX_EPOCH).await?;
    let diff = async |from: &str, to: &str| {
        r.remote
            .ws
            .run_checked(
                &["diff", "--no-renames", "--name-status", from, to, "--"],
                None,
                None,
            )
            .await
    };
    assert_eq!(diff(&base, &head).await?, "M\tunits/demo/base.rs\n");
    assert_eq!(
        diff(&main, &stage.merge).await?,
        match how {
            Sibling::ToContracts => "M\tcontracts/base.rs\n",
            Sibling::WithinDemo => "M\tunits/demo/moved/base.rs\n",
            Sibling::Unrelated => "M\tunits/demo/base.rs\n",
        }
    );
    Ok(stage)
}

async fn assess(r: &Rig, stage: &Staged, scope: &[&str], label: &str) -> Result<Assessment> {
    let target = Target {
        repo: "hgl-ai",
        pr: stage.pr,
        issue: 2385,
        head: &stage.head,
        main: &stage.main,
    };
    let mut log = events(target);
    log[1].body["names"] = json!([label]);
    log[2].body["files"] = json!(["units/demo/base.rs"]);
    log[3].body["unresolved"] = json!(0);
    let file = tempfile::NamedTempFile::new()?;
    fs::write(
        file.path(),
        r#"
[landing]
overriders = []
[github.gate.hgl-ai]
tier3_paths = ["contracts/"]
signoff_paths = ["contracts/"]
owner_bar = true
tiers.2.review_receipt = false
tiers.3.review_receipt = true
"#,
    )?;
    r.remote
        .landing_tier(
            target,
            &r.mark,
            &log,
            file.path(),
            scope,
            (FULL, &risk(target, &log)),
            async || Ok(4),
        )
        .await
}

#[tokio::test]
async fn main_renames_the_edited_file_across_the_assignment_boundary() -> Result<()> {
    let r = Rig::new().await?;
    let stage = sibling(&r, Sibling::ToContracts).await?;
    for scope in [["units/"], ["contracts/"]] {
        assert!(
            assess(&r, &stage, &scope, "tier-2")
                .await
                .unwrap_err()
                .to_string()
                .contains("outside landing path scope")
        );
    }
    let both = ["units/", "contracts/"];
    assert!(
        assess(&r, &stage, &both, "tier-2")
            .await
            .unwrap_err()
            .to_string()
            .contains("minimum 3")
    );
    assert_eq!(
        assess(&r, &stage, &both, "tier-3").await?,
        Assessment {
            tier: 3,
            review_receipt: true,
            bar: Some(Bar::Architect)
        }
    );
    Ok(())
}

#[tokio::test]
async fn unrelated_main_paths_do_not_raise_the_tier_or_expand_scope() -> Result<()> {
    let r = Rig::new().await?;
    let stage = sibling(&r, Sibling::Unrelated).await?;
    assert_eq!(
        assess(&r, &stage, &["units/"], "tier-2").await?,
        Assessment {
            tier: 2,
            review_receipt: false,
            bar: None
        }
    );
    Ok(())
}

#[tokio::test]
async fn an_unproved_mirror_merge_cannot_supply_landing_paths() -> Result<()> {
    let r = Rig::new().await?;
    let stage = sibling(&r, Sibling::Unrelated).await?;
    let ws = &r.remote.ws;
    let reference = "refs/landing/34";
    let mut previous = stage.merge.clone();
    // Matching tree with reversed parents, then matching parents with a
    // different tree. Both objects exist locally and on the mirror.
    for (main, head, tree) in [
        (&stage.head, &stage.main, stage.tree.clone()),
        (&stage.main, &stage.head, ws.tree_of(&stage.main).await?),
    ] {
        let wrong = ws
            .commit_tree(
                &tree,
                &[main, head],
                "mismatched merge",
                &CommitIdentity {
                    name: "test".into(),
                    email: "test@example.invalid".into(),
                },
                Time::UNIX_EPOCH,
            )
            .await?;
        ws.push_ref(&r.remote.mirror, &wrong, reference, Some(&previous))
            .await?;
        assert!(
            assess(&r, &stage, &["units/"], "tier-2")
                .await
                .unwrap_err()
                .to_string()
                .contains("staged merge changed")
        );
        previous = wrong;
    }
    ws.delete_ref(&r.remote.mirror, reference, &previous)
        .await?;
    assert!(
        assess(&r, &stage, &["units/"], "tier-2")
            .await
            .unwrap_err()
            .to_string()
            .contains("missing staged merge")
    );
    Ok(())
}

#[tokio::test]
async fn carried_authors_still_exclude_a_review_when_main_has_the_base() -> Result<()> {
    let mut r = Rig::new().await?;
    r.staged = sibling(&r, Sibling::Unrelated).await?;
    let base = r.remote.ws.parents_of(&r.staged.head).await?.remove(0);
    assert!(r.remote.ws.is_ancestor(&base, &r.staged.main).await?);
    let (hub, _) = MemoryHub::scripted();
    let (msg, _, mut peers) = dispatch_inputs(&r, &hub).await?;
    hub.connect("rules")
        .doc_create("doc.rules.rules", serde_json::from_str(DEC14)?)
        .await?;
    let h = Arc::new(hub.connect("lander"));
    let mut journal = Journal::acquire(h, "demo", "first", TTL).await?;
    journal.enqueue(&msg, Time::UNIX_EPOCH).await?;
    peers.events[2].body["files"] = json!(["units/demo/base.rs"]);
    let mut start = Message::decode(
        include_bytes!(
            "../../../../../contracts/bridge/evt.bridge.turn.v2.examples/ok/started.json"
        ),
        Place::new("EVT", 5),
    )
    .unwrap();
    start.body["start_head"] = json!(base);
    start.body["carried"] = json!(base);
    start.body["wrote"] = json!(["gemini"]);
    let mut end = std::mem::replace(&mut peers.events[4], start);
    end.place.seq = 10;
    end.body["family"] = json!("claude");
    end.body["start_head"] = json!(base);

    // The start alone cannot cover the missing end. After late delivery
    // both the original v2 writer and the completing family count.
    for through in [9, 10] {
        if through == 10 {
            peers.events.push(end.clone());
        }
        let mut gate = peers.gate();
        gate.scope = &["units/"];
        let error = journal
            .attempt(
                &r.remote,
                r.staged.clone(),
                r.mark.clone(),
                &gate,
                async || Ok(through),
            )
            .await
            .unwrap_err();
        if through == 9 {
            assert_eq!(error.to_string(), base);
        } else {
            let conflict = error
                .downcast_ref::<hgl_ai_lander::evidence::WriterConflict>()
                .unwrap();
            assert_eq!(json!(conflict), json!({"wrote":["claude","gemini"]}));
        }
        assert!(journal.record().is_none());
        assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);
        assert_eq!(r.primary.resolve_commit(MARK).await?, r.mark);
    }
    Ok(())
}

#[tokio::test]
async fn dispatch_proves_writer_roots_and_delta_bases_against_advanced_main() -> Result<()> {
    // A review by the writer's family needs the same proof where the stage counts it.
    for (delta, own) in [(false, false), (true, false), (true, true)] {
        let mut r = Rig::new().await?;
        let outside = r.staged.head.clone();
        r.staged = sibling(&r, Sibling::Unrelated).await?;
        let base = r.remote.ws.parents_of(&r.staged.head).await?.remove(0);
        assert_ne!(base, r.staged.main);
        assert!(r.remote.ws.commit_exists(&outside).await?);
        assert!(!r.remote.ws.is_ancestor(&outside, &r.staged.main).await?);

        let (hub, _) = MemoryHub::scripted();
        let (msg, _, mut peers) = dispatch_inputs(&r, &hub).await?;
        let mut policy: Value = serde_json::from_str(DEC14)?;
        if delta {
            policy["review"]["rule"][0]["path"][0]["stage"][0]["carry"] = json!(["delta"]);
            policy["review"]["rule"][0]["path"][0]["stage"][0]["writer_family_counts"] = json!(own);
        }
        hub.connect("rules")
            .doc_create("doc.rules.rules", policy)
            .await?;
        let h = Arc::new(hub.connect("lander"));
        let mut journal = Journal::acquire(h.clone(), "demo", "first", TTL).await?;
        journal.enqueue(&msg, Time::UNIX_EPOCH).await?;
        peers.events[2].body["files"] = json!(["units/demo/base.rs"]);
        let (index, field) = if delta {
            (5, "review_base")
        } else {
            // The required task and worker seat identify this writer even
            // without the optional envelope about. Git must prove its root.
            peers.events[4].env.about = None;
            (4, "start_head")
        };
        if own {
            peers.events[5].body["family"] = json!("gpt");
        }
        peers.events[index].body[field] = json!(outside);
        let mut gate = peers.gate();
        gate.scope = &["units/"];
        let err = journal
            .attempt(
                &r.remote,
                r.staged.clone(),
                r.mark.clone(),
                &gate,
                async || Ok(9),
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(if delta {
                "review base is not on main"
            } else {
                &outside
            }),
            "{err}"
        );
        assert!(journal.record().is_none());
        assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);
        peers.events[index].body[field] = json!(base);
        let mut gate = peers.gate();
        gate.scope = &["units/"];
        journal
            .attempt(
                &r.remote,
                r.staged.clone(),
                r.mark.clone(),
                &gate,
                async || Ok(9),
            )
            .await?;
        let id = journal.record().unwrap().landed_id();
        journal.finish(&r.remote).await?;
        assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.merge);
        let event = h.fetch(&id).await?.unwrap();
        assert_eq!(
            event.body["review"]["stages"][0]["carry"],
            if delta { "delta" } else { "exact" }
        );
    }
    Ok(())
}

#[tokio::test]
async fn dispatch_checks_each_original_against_the_main_it_reviewed() -> Result<()> {
    let mut r = Rig::new().await?;
    let outside = r.staged.head.clone();
    r.staged = sibling(&r, Sibling::Unrelated).await?;
    let base = r.remote.ws.parents_of(&r.staged.head).await?.remove(0);
    let (hub, _) = MemoryHub::scripted();
    let (msg, _, mut peers) = dispatch_inputs(&r, &hub).await?;
    let rules = hub.connect("rules");
    let revision = rules
        .doc_create("doc.rules.rules", serde_json::from_str(DEC14)?)
        .await?;
    let h = Arc::new(hub.connect("lander"));
    let mut journal = Journal::acquire(h.clone(), "demo", "first", TTL).await?;
    journal.enqueue(&msg, Time::UNIX_EPOCH).await?;

    peers.events[2].body["files"] = json!(["units/demo/base.rs"]);
    peers.events[4].body["start_head"] = json!(base);
    let reviewed = |m: &mut Message, main: &str| {
        m.body["main"] = json!(main);
        m.body["receipt_checkout"]["main"] = json!(main);
    };
    reviewed(&mut peers.events[5], &base);

    // Dec 14 asks for current main even when the changes are disjoint.
    let err = scoped_attempt(&r, &mut journal, &peers, &["units/"])
        .await
        .unwrap_err();
    assert!(err.to_string().contains("needs current"), "{err}");
    let revision = rules
        .doc_update("doc.rules.rules", serde_json::from_str(DEC19)?, revision)
        .await?;
    let mut carbon = peers.events[5].clone();
    carbon.place.seq = 10;
    carbon.env.id = "final".into();
    carbon.env.account = Some("review-b".into());
    carbon.env.model = Some("gemini-4-carbon".into());
    carbon.body["model"] = json!("gemini-4-carbon");
    carbon.body["reviewer"]["role"] = json!("review-final");
    carbon.env.seat_parts = Some(serde_json::from_value(carbon.body["reviewer"].clone())?);
    carbon.body["receipt_checkout"]["request"] = json!(21);
    peers.events.push(carbon);

    // Disjointness for one answer cannot establish it for the other.
    for (index, stage) in [(5, "first"), (9, "final")] {
        reviewed(&mut peers.events[index], &outside);
        let err = scoped_attempt(&r, &mut journal, &peers, &["units/"])
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(&format!("{stage} missing")) && err.contains("not on main"),
            "{err}"
        );
        reviewed(&mut peers.events[index], &base);
    }
    let path = peers.settings.path();
    let initial = fs::read_to_string(path)?;
    fs::write(
        path,
        initial.replace(
            "tier3_paths=[]",
            "tier3_paths=[]\nglobal_paths=['contracts/']",
        ),
    )?;
    let err = scoped_attempt(&r, &mut journal, &peers, &["units/"])
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("main changed contracts/other.rs"),
        "{err}"
    );
    assert!(journal.record().is_none());
    assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);
    assert_eq!(r.primary.resolve_commit(MARK).await?, r.mark);

    // #3512: another rule counts any review by the writer's family. A stage of the
    // matched rule counts one too, but only of a model that gave none here.
    let mut doc: Value = serde_json::from_str(DEC19)?;
    let open = json!({"id":"own","proof":["bridge"],"main":"any","carry":["delta"],
        "writer_family_counts":true});
    let mut narrow = open.clone();
    narrow["reviewer"] = json!({"model":["another-model"]});
    let list = doc["review"]["rule"].as_array_mut().unwrap();
    for rule in list.iter_mut() {
        let paths = rule["path"].as_array_mut().unwrap();
        paths.push(json!({"id":"own","stage":[narrow]}));
    }
    list.insert(
        0,
        json!({"id":"other","when":{"repo":["other"]},"path":[{"id":"own","stage":[open]}]}),
    );
    rules.doc_update("doc.rules.rules", doc, revision).await?;

    // Neither an unused writer-family receipt nor a mismatched stamp earns a
    // Git comparison. Attempting to read this tree as a commit would fail.
    for i in [11, 12, 13] {
        let mut invalid = peers.events[5].clone();
        invalid.env.id = format!("invalid-{i}");
        invalid.place.seq = i;
        invalid.body["receipt_checkout"]["request"] = json!(i);
        reviewed(&mut invalid, &r.staged.tree);
        if i != 12 {
            invalid.body["family"] = json!("gpt");
            if i == 13 {
                invalid.body["review_base"] = json!(r.staged.tree);
            }
        } else {
            invalid.env.model = Some("mismatched".into());
        }
        peers.events.push(invalid);
    }
    fs::write(path, initial)?;
    scoped_attempt(&r, &mut journal, &peers, &["units/"]).await?;
    let id = journal.record().unwrap().landed_id();
    journal.finish(&r.remote).await?;
    let landed = h.fetch(&id).await?.unwrap();
    assert_eq!(landed.body["review"]["stages"][0]["seq"], 6);
    assert_eq!(landed.body["review"]["stages"][1]["seq"], 10);
    assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.merge);
    Ok(())
}

/// #3512, #3526: a writer-family delta on an older main cannot fill the stage. Its base is
/// read only where it says whether an open finding waits for the next review.
#[tokio::test]
async fn a_finding_reads_the_base_of_a_later_writer_family_delta_only_to_wait() -> Result<()> {
    let mut r = Rig::new().await?;
    let outside = r.staged.head.clone();
    r.staged = sibling(&r, Sibling::Unrelated).await?;
    let base = r.remote.ws.parents_of(&r.staged.head).await?.remove(0);
    let (hub, _) = MemoryHub::scripted();
    let (msg, _, mut peers) = dispatch_inputs(&r, &hub).await?;
    let mut doc = earlier_credit_rules()?;
    let stage = &mut doc["review"]["rule"][0]["path"][0]["stage"][0];
    stage["writer_family_counts"] = json!(true);
    stage["carry"] = json!(["delta"]);
    hub.connect("rules")
        .doc_create("doc.rules.rules", doc)
        .await?;
    let h = Arc::new(hub.connect("lander"));
    let mut journal = Journal::acquire(h, "demo", "first", TTL).await?;
    journal.enqueue(&msg, Time::UNIX_EPOCH).await?;
    peers.events[2].body["files"] = json!(["units/demo/base.rs"]);
    // The writer starts at the staged main, so nothing else proves `base`.

    let clean = peers.events[5].clone();
    let own = |seq, role: &str, review_base: &str| -> Result<Message> {
        let mut m = second_review(&clean, "own", 22, "clean")?;
        m.place.seq = seq;
        m.env.model = Some("gpt-writer".into());
        m.body["model"] = json!("gpt-writer");
        m.body["family"] = json!("gpt");
        m.body["reviewer"]["role"] = json!(role);
        m.env.seat_parts = Some(serde_json::from_value(m.body["reviewer"].clone())?);
        m.body["main"] = json!(base);
        m.body["receipt_checkout"]["main"] = json!(base);
        m.body["review_base"] = json!(review_base);
        Ok(m)
    };

    // Without a finding the base is not read, and the refusal does not call it wrong.
    peers.events[5] = own(6, "review", &base)?;
    let err = scoped_attempt(&r, &mut journal, &peers, &["units/"])
        .await
        .unwrap_err();
    assert!(err.to_string().contains("review base not checked"), "{err}");

    peers.events[5] = clean.clone();
    let mut finding = second_review(&clean, "finding", 21, "findings")?;
    finding.place.seq = 10;
    peers.events.push(finding);
    // To read the tree as a commit would fail. No stage has the role `review-alt`.
    for (role, review_base, waits) in [
        ("review", &base, true),
        ("review", &outside, false),
        ("review-alt", &r.staged.tree, false),
    ] {
        peers.events.truncate(10);
        peers.events.push(own(11, role, review_base)?);
        let err = scoped_attempt(&r, &mut journal, &peers, &["units/"])
            .await
            .unwrap_err();
        // An ask that waits first states the review that it waits for (#3551).
        let why = if waits {
            "missing: a clean review of the current main after the findings at EVT 10"
        } else {
            "review findings at EVT 10"
        };
        assert_eq!(err.to_string(), why, "{role}");
        // Only a refusal that ends the ask has this type.
        let ends = err.downcast_ref::<hgl_ai_lander::standing::Unmet>();
        assert_eq!(ends.is_none(), waits, "{role} {review_base}");
        assert!(journal.record().is_none());
    }
    Ok(())
}

#[tokio::test]
async fn idle_merges_need_the_same_diff_at_every_push_and_a_new_gate() -> Result<()> {
    fn insert_review(peers: &mut Peers, seq: u64, mut review: Message) {
        review.place.seq = seq;
        peers.events.insert(seq as usize - 1, review);
        for event in &mut peers.events[seq as usize..] {
            event.place.seq += 1;
        }
        let work = peers.work.values_mut().next().unwrap();
        work.build += 1;
        work.verdict += 1;
        peers.asked.trail[2].1 += 1;
        peers.asked.after += 1;
        peers.asked.began += 1;
    }

    enum Case {
        BothOnSource,
        MiddleAnswers,
        CurrentAnswers,
        ChangedDiff,
    }
    use Case::*;
    for case in [BothOnSource, MiddleAnswers, CurrentAnswers, ChangedDiff] {
        let rename = matches!(case, ChangedDiff);
        let middle = matches!(case, MiddleAnswers | CurrentAnswers);
        let exact_final = matches!(case, CurrentAnswers);
        let mut r = Rig::new().await?;
        let old = sibling(
            &r,
            if rename {
                Sibling::WithinDemo
            } else {
                Sibling::Unrelated
            },
        )
        .await?;
        let ws = &r.primary;
        let base = ws.parents_of(&old.head).await?.remove(0);
        let author = CommitIdentity {
            name: "test".into(),
            email: "test@example.invalid".into(),
        };
        let mut head = old.head.clone();
        // The branch is based on M0, the reviewer saw M1 and the first
        // push coalesced two landings into a merge of M2.
        let mut main = ws
            .commit_tree(
                &ws.tree_of(&old.main).await?,
                &[&old.main],
                "coalesced main",
                &author,
                Time::UNIX_EPOCH,
            )
            .await?;
        let mut pushed = Vec::new();
        for step in 0..2 {
            if step == 1 {
                // A second landing, with no intervening writer turn.
                main = ws
                    .commit_tree(
                        &ws.tree_of(&main).await?,
                        &[&main],
                        "next main",
                        &author,
                        Time::UNIX_EPOCH,
                    )
                    .await?;
            }
            let tree = ws.merge_tree(&head, &main).await?.unwrap();
            head = ws
                .commit_tree(&tree, &[&head, &main], "follow", &author, Time::UNIX_EPOCH)
                .await?;
            pushed.push(head.clone());
        }
        for (name, sha) in [(MAIN, &main), (SOURCE, &head), ("refs/pull/34/head", &head)] {
            ws.run_checked(&["update-ref", name, sha], None, None)
                .await?;
        }
        r.staged = r.remote.stage(34, &main, &head, Time::UNIX_EPOCH).await?;
        let (hub, _) = MemoryHub::scripted();
        let (msg, _, mut peers) = dispatch_inputs(&r, &hub).await?;
        let mut policy: Value = serde_json::from_str(DEC14)?;
        let stage = &mut policy["review"]["rule"][0]["path"][0]["stage"][0];
        stage["main"] = json!("disjoint");
        let rules = hub.connect("rules");
        let revision = rules.doc_create("doc.rules.rules", policy.clone()).await?;
        let h = Arc::new(hub.connect("lander"));
        let mut journal = Journal::acquire(h.clone(), "demo", "first", TTL).await?;
        journal.enqueue(&msg, Time::UNIX_EPOCH).await?;

        let mut gates = peers.events.split_off(6);
        for i in [1, 2, 3, 5] {
            peers.events[i].env.about.as_mut().unwrap().head = Some(old.head.clone());
        }
        peers.events[2].body["files"] = json!(["units/demo/base.rs"]);
        peers.events[4].body["start_head"] = json!(base);
        peers.events[4].body["end_head"] = json!(old.head);
        peers.events[5].body["head"] = json!(old.head);
        peers.events[5].body["main"] = json!(old.main);
        peers.events[5].body["receipt_checkout"]["main"] = json!(old.main);
        let file = if rename {
            "units/demo/moved/base.rs"
        } else {
            "units/demo/base.rs"
        };
        for (i, sha) in pushed.iter().enumerate() {
            let mut ready = Message::decode(
                include_bytes!(
                    "../../../../../contracts/roles/evt.roles.ready.v1.examples/ok/v3-no-authors.json"
                ),
                Place::new("EVT", 7),
            ).unwrap();
            ready.env.id = format!("ready-{i}");
            ready.env.about = msg.env.about.clone();
            let mut sync = peers.events[2].clone();
            sync.env.id = format!("sync-{i}");
            sync.body["kind"] = json!("pull-request-synchronized");
            sync.body["push"] = json!(71 + i);
            sync.body["files"] = json!([file]);
            let mut read = peers.events[3].clone();
            read.env.id = format!("read-{i}");
            for mut event in [ready, sync, read] {
                event.env.about.as_mut().unwrap().head = Some(sha.clone());
                event.place.seq = peers.events.len() as u64 + 1;
                peers.events.push(event);
            }
        }
        for event in &mut gates {
            event.place.seq += 6;
        }
        peers.events.extend(gates);
        let work = peers.work.values_mut().next().unwrap();
        work.build = 13;
        work.verdict = 14;
        let scope = &["units/", "contracts/"];
        peers.asked.trail = vec![
            (old.head.clone(), 4),
            (pushed[0].clone(), 8),
            (head.clone(), 11),
        ];
        peers.asked.after = 11;
        peers.asked.began = 12;
        // Even an identical diff needs explicit policy permission.
        let err = scoped_attempt(&r, &mut journal, &peers, scope)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("first missing"), "{err}");
        assert!(journal.record().is_none());
        policy["review"]["rule"][0]["path"][0]["stage"][0]["carry"] = json!(["merge"]);
        let revision = rules
            .doc_update("doc.rules.rules", policy.clone(), revision)
            .await?;
        if rename {
            let err = scoped_attempt(&r, &mut journal, &peers, scope)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("first missing"), "{err}");
            assert!(journal.record().is_none());
        } else {
            // A receiver-only return either cuts off the original receipt
            // or loses the path to this destination.
            let trail = peers.asked.trail.clone();
            for visits in [
                vec![(old.head.clone(), 6), (head.clone(), 11)],
                vec![(head.clone(), 11)],
            ] {
                peers.asked.trail = visits;
                let err = scoped_attempt(&r, &mut journal, &peers, scope)
                    .await
                    .unwrap_err();
                assert!(err.to_string().contains("first missing"), "{err}");
            }
            peers.asked.trail = trail;
            let mut revoked = peers.gate();
            revoked.scope = &["units/", "contracts/"];
            revoked.revoked = &|_, seq| seq == 6;
            let err = journal
                .attempt(
                    &r.remote,
                    r.staged.clone(),
                    r.mark.clone(),
                    &revoked,
                    async || Ok(15),
                )
                .await
                .unwrap_err();
            assert!(err.to_string().contains("first missing"), "{err}");
            assert!(journal.record().is_none());
            let tree = peers.events[12].body["tree"].take();
            peers.events[12].body["tree"] = json!(ws.tree_of(&old.head).await?);
            assert!(
                scoped_attempt(&r, &mut journal, &peers, scope)
                    .await
                    .is_err()
            );
            assert!(journal.record().is_none());
            peers.events[12].body["tree"] = tree;
            if middle {
                // B can supply the review for C, but a finding on A
                // received while C waits still needs a later answer.
                let mut clean = second_review(&peers.events[5], "middle", 25, "clean")?;
                clean.env.about.as_mut().unwrap().head = Some(pushed[0].clone());
                clean.body["head"] = json!(pushed[0]);
                let base = ws.parents_of(&pushed[0]).await?[1].clone();
                clean.body["main"] = json!(base);
                clean.body["receipt_checkout"]["main"] = json!(base);
                insert_review(&mut peers, 10, clean);
            }
            // A disputed source cannot contribute even if the finding
            // only arrives after both pushes.
            let mut delayed = second_review(&peers.events[5], "delayed", 23, "findings")?;
            delayed.place.seq = peers.events.len() as u64 + 1;
            peers.events.push(delayed);
            let err = scoped_attempt(&r, &mut journal, &peers, scope)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("first missing"), "{err}");
            assert!(journal.record().is_none());
            if !exact_final {
                let mut finding = peers.events.pop().unwrap();
                if middle {
                    // The same finding before B's clean review is answered.
                    finding.place.seq = 6;
                    peers.events[5] = finding;
                }
            }
        }
        if rename || exact_final {
            // In the mixed case C's exact final review answers A's delayed
            // finding after B supplied the first stage from a different seat.
            let mut fresh = peers.events[5].clone();
            fresh.env.id = "fresh".into();
            fresh.place.seq = peers.events.len() as u64 + 1;
            fresh.env.about = msg.env.about.clone();
            fresh.body["head"] = json!(head);
            fresh.body["main"] = json!(main);
            fresh.body["receipt_checkout"] = json!({"main":main,"base":"main","request":21});
            peers.events.push(fresh);
        }
        if matches!(case, BothOnSource) {
            // The receiver saw the move before Forge reported it.
            peers.asked.trail[1].1 = 6;
            let finding = second_review(&peers.events[5], "finding", 22, "findings")?;
            insert_review(&mut peers, 7, finding);
            let err = scoped_attempt(&r, &mut journal, &peers, scope)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("first missing"), "{err}");
            // On a visit long enough for a clean answer, the first stage
            // may keep its earlier review only when its own rule allows it.
            let answer = second_review(&peers.events[5], "answer", 24, "clean")?;
            insert_review(&mut peers, 8, answer);
            peers.asked.trail[1].1 = 10;
        }
        if matches!(case, BothOnSource | CurrentAnswers) {
            let stages = &mut policy["review"]["rule"][0]["path"][0]["stage"];
            let mut last = stages[0].clone();
            last["id"] = json!("final");
            last["after"] = json!(["first"]);
            last["seat_not_in"] = json!(["contributors", "stage:first"]);
            stages.as_array_mut().unwrap().push(last);
            let revision = rules
                .doc_update("doc.rules.rules", policy.clone(), revision)
                .await?;
            let err = scoped_attempt(&r, &mut journal, &peers, scope)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("missing"), "{err}");
            policy["review"]["rule"][0]["path"][0]["stage"][0]["after_findings"] = json!(false);
            rules
                .doc_update("doc.rules.rules", policy, revision)
                .await?;
        }
        scoped_attempt(&r, &mut journal, &peers, scope).await?;
        let id = journal.record().unwrap().landed_id();
        journal.finish(&r.remote).await?;
        let landed = h.fetch(&id).await?.unwrap();
        let receipt = &landed.body["review"]["stages"][0];
        assert_eq!(receipt["carry"], if rename { "exact" } else { "merge" });
        assert_eq!(
            receipt["seq"],
            if rename {
                16
            } else if middle {
                10
            } else {
                6
            }
        );
        if exact_final {
            let last = &landed.body["review"]["stages"][1];
            assert_eq!(last["seq"], 18);
            assert_eq!(last["carry"], "exact");
        } else if matches!(case, BothOnSource) {
            assert_eq!(landed.body["review"]["stages"][1]["seq"], 8);
        }
    }
    Ok(())
}

/// #9094: a real commit of the author after small findings lands with the earlier review.
/// So does one with a merge of main that Git makes again. A merge alone mends nothing, and
/// an edited one or a contract needs a review of its own.
#[tokio::test]
async fn small_findings_that_the_author_mended_need_no_second_review() -> Result<()> {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Case {
        Small,
        Serious,
        Unsaid,
        MainTakenIn,
        MendedAndMerged,
        EditedMerge,
        Contract,
        NoCommit,
    }
    use Case::*;
    for case in [
        Small,
        Serious,
        Unsaid,
        MainTakenIn,
        MendedAndMerged,
        EditedMerge,
        Contract,
        NoCommit,
    ] {
        let mut r = Rig::new().await?;
        let old = sibling(&r, Sibling::Unrelated).await?;
        let ws = &r.primary;
        let base = ws.parents_of(&old.head).await?.remove(0);
        let author = CommitIdentity {
            name: "test".into(),
            email: "test@example.invalid".into(),
        };
        let mended = leaf(ws, "base.rs", "1\n2\n3\n4\n5\n6\n7\n8\nmended\n").await?;
        let units = subtree(ws, "units", &subtree(ws, "demo", &mended).await?).await?;
        let mut files = vec!["units/demo/base.rs"];
        let mend = ws
            .commit_tree(&units, &[&old.head], "mend", &author, Time::UNIX_EPOCH)
            .await?;
        let mut parents = vec![old.head.as_str()];
        let tree = match case {
            MainTakenIn => {
                parents.push(&old.main);
                ws.merge_tree(&old.head, &old.main).await?.unwrap()
            }
            MendedAndMerged => {
                parents = vec![&mend, &old.main];
                ws.merge_tree(&mend, &old.main).await?.unwrap()
            }
            // The merge takes the mending out again.
            EditedMerge => {
                parents = vec![&mend, &old.main];
                ws.merge_tree(&old.head, &old.main).await?.unwrap()
            }
            Contract => {
                files.insert(0, "contracts/base.rs");
                let entries = format!(
                    "{}\n040000 tree {mended}\tcontracts\n",
                    ws.run_checked(&["ls-tree", &units], None, None)
                        .await?
                        .trim()
                );
                let tree = ws
                    .run_checked(&["mktree"], None, Some(entries.as_bytes()))
                    .await?;
                tree.trim().to_owned()
            }
            _ => units,
        };
        let head = if case == NoCommit {
            old.head.clone()
        } else {
            ws.commit_tree(&tree, &parents, "mend", &author, Time::UNIX_EPOCH)
                .await?
        };
        for (name, sha) in [
            (MAIN, &old.main),
            (SOURCE, &head),
            ("refs/pull/34/head", &head),
        ] {
            ws.run_checked(&["update-ref", name, sha], None, None)
                .await?;
        }
        r.staged = r
            .remote
            .stage(34, &old.main, &head, Time::UNIX_EPOCH)
            .await?;
        let (hub, _) = MemoryHub::scripted();
        let (msg, _, mut peers) = dispatch_inputs(&r, &hub).await?;
        let mut policy: Value = serde_json::from_str(DEC14)?;
        policy["review"]["rule"][0]["path"][0]["stage"][0]["carry"] = json!(["merge"]);
        hub.connect("rules")
            .doc_create("doc.rules.rules", policy)
            .await?;
        let h = Arc::new(hub.connect("lander"));
        let mut journal = Journal::acquire(h.clone(), "demo", "first", TTL).await?;
        journal.enqueue(&msg, Time::UNIX_EPOCH).await?;

        let mut gates = peers.events.split_off(6);
        for i in [1, 2, 3, 5] {
            peers.events[i].env.about.as_mut().unwrap().head = Some(old.head.clone());
        }
        peers.events[2].body["files"] = json!(["units/demo/base.rs"]);
        peers.events[4].body["start_head"] = json!(base);
        peers.events[4].body["end_head"] = json!(old.head);
        let found = &mut peers.events[5].body;
        found["head"] = json!(old.head);
        found["verdict"] = json!("findings");
        match case {
            Serious => found["worst"] = json!("P1"),
            Unsaid => {}
            _ => found["worst"] = json!("P2"),
        }
        peers.asked.trail = vec![(old.head.clone(), 4)];
        peers.asked.after = 4;
        peers.asked.began = 5;
        if case != NoCommit {
            let mut turn = peers.events[4].clone();
            turn.env.id = "mend".into();
            turn.body["id"] = json!("20261219T090000Z-host-a-impl-demo-12-2-1");
            turn.body["start_head"] = json!(old.head);
            turn.body["end_head"] = json!(head);
            let mut sync = peers.events[2].clone();
            sync.env.id = "sync".into();
            sync.body["kind"] = json!("pull-request-synchronized");
            sync.body["push"] = json!(71);
            sync.body["files"] = json!(files);
            let mut read = peers.events[3].clone();
            read.env.id = "read".into();
            for event in [&mut sync, &mut read] {
                event.env.about.as_mut().unwrap().head = Some(head.clone());
            }
            for mut event in [turn, sync, read] {
                event.place.seq = peers.events.len() as u64 + 1;
                peers.events.push(event);
            }
            for event in &mut gates {
                event.place.seq += 3;
            }
            let work = peers.work.values_mut().next().unwrap();
            work.build += 3;
            work.verdict += 3;
            peers.asked.trail.push((head.clone(), 7));
            peers.asked.after = 7;
            peers.asked.began = 8;
        }
        peers.events.extend(gates);
        let attempt = scoped_attempt(&r, &mut journal, &peers, &["units/", "contracts/"]).await;
        if !matches!(case, Small | MendedAndMerged) {
            let err = attempt.unwrap_err().to_string();
            assert!(err.contains("first missing"), "{case:?}: {err}");
            assert!(journal.record().is_none());
            continue;
        }
        attempt?;
        let id = journal.record().unwrap().landed_id();
        journal.finish(&r.remote).await?;
        let landed = h.fetch(&id).await?.unwrap();
        let stage = &landed.body["review"]["stages"][0];
        let carry = if case == Small { "exact" } else { "merge" };
        assert_eq!((&stage["seq"], &stage["carry"]), (&json!(6), &json!(carry)));
        assert!(stage.get("mended").is_none());
    }
    Ok(())
}
