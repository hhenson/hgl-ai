//! The tester of a placed Ready refused it for its step budget. The pass and its run are on
//! LINUX, and MAC is the other pair, unless a test says otherwise.
use super::*;
use crate::service::{budget::Budget, routing::ready::For};

const GIB: u64 = 1 << 30;

/// The largest limit of its own that runs is of `unit`, 32 GiB, and `later` ties with it.
const TESTS: &str = "repo='demo'\nunit='demo'
[[step]]\nname='lint'\nrun='true'
[[step]]\nname='small'\nrun='true'\nmemcap_gb=8
[[step]]\nname='unit'\nrun='true'\nmemcap_gb=32
[[step]]\nname='later'\nrun='true'\nmemcap_gb=32\non=['pull-request','train']
[[step]]\nname='night'\nrun='true'\nmemcap_gb=64\non=['nightly']
[[step]]\nname='train'\nrun='true'\nmemcap_gb=64\non=['train','main']
[[step]]\nname='windows'\nrun='true'\nmemcap_gb=64\nplatforms=['windows']
[[step]]\nname='elsewhere'\nrun='true'\nmemcap_gb=64\nplatforms=['linux']\narch=['aarch64']\n";

/// The steps of a whole repository, for [`planned`].
const WHOLE: &str = "repo='demo'\nunit='repository'
[[step]]\nname='test'\nrun='true'\nmemcap_gb=48
[[step]]\nname='docs-links'\nrun='true'\nmemcap_gb=64\npaths=['docs/**']\n";

fn refuse(old: &mut Value, run: &mut Value) {
    old["steps"] =
        json!([{"name":"pack","status":"pass","artifacts":["artifacts/pack/tests.toml"]}]);
    run["recipe_rev"] = crate::lane::digest(TESTS.as_bytes()).into();
    run["reason"] = "unit requests more than the step budget".into();
    run["ready_budget"] = json!({"tester":run["host"],"step":"unit",
        "required_bytes":32 * GIB,"pool_bytes":24 * GIB});
}

fn refused_here(old: &mut Value, run: &mut Value) {
    here(old, run);
    refuse(old, run);
}

fn tests_file(site: &Site, build: &str) -> std::path::PathBuf {
    let root = site.worker.lane.cfg.root.join("artifacts");
    root.join(build).join("pack/tests.toml")
}

fn pack(site: &Site, build: &str, text: &str) {
    let file = tests_file(site, build);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, text).unwrap();
}

/// A refusal on LINUX as `change` leaves it, with its recipe there.
async fn refused(change: impl FnOnce(&mut Value, &mut Value)) -> Fenced {
    let f = Fenced::new(|old, run| {
        refused_here(old, run);
        change(old, run);
    })
    .await;
    pack(&f.site, id(&f.old), TESTS);
    f
}

/// What the tester of `host` says of its pool, in GiB.
async fn pool(memory: &MemoryHub, host: &str, gib: Value) {
    let h = memory.connect(&format!("tester.{host}"));
    let name = format!("doc.tester.resources.{host}");
    let mut row = h.doc_get(&name).await.unwrap().unwrap().value;
    row["in_force"]["pool_bytes"] = gib.as_u64().map(|n| n * GIB).into();
    owner::replace(&h, &name, row).await.unwrap();
}

/// The builder of MAC, which starts nothing by itself.
async fn mac(f: &Fenced) -> (Site, queue::Hold) {
    let site = Site::new(&f.memory, MAC).await;
    site.worker.admit();
    let busy = site.worker.slots.acquire().await.unwrap();
    (site, busy)
}

async fn rebuild_at(site: &Site, f: &Fenced) -> Result<bool> {
    let name = format!("{RUNS}{}", id(&f.run));
    site.worker.rebuild_ready(&site.h, &name).await
}

async fn both(f: &Fenced) {
    for host in [LINUX, MAC] {
        offer(&f.memory, host, json!(["demo"]), 0).await;
    }
}

fn offered(m: &Message) -> Vec<&str> {
    let pairs = m.body["candidates"].as_array().unwrap().iter();
    pairs.map(|pair| pair["host"].as_str().unwrap()).collect()
}

#[tokio::test(start_paused = true)]
async fn a_refused_ready_goes_only_to_another_pair_with_room_for_the_step() {
    let f = refused(|_, _| {}).await;
    let by = f.link().await;
    let (mac, _busy) = mac(&f).await;
    both(&f).await;
    // The host that refused is out, also once it has room.
    pool(&f.memory, LINUX, json!(64)).await;
    for gib in [Value::Null, json!(24), json!(31)] {
        pool(&f.memory, MAC, gib).await;
        for site in [&f.site, &mac] {
            let why = rebuild_at(site, &f).await.unwrap_err().to_string();
            assert_eq!(why, routing::NO_PAIR);
        }
        assert!(!f.has(&by).await);
    }
    // Exactly as much is enough.
    pool(&f.memory, MAC, json!(32)).await;
    let (got, asked) = tokio::join!(rebuild_at(&mac, &f), answer(&f.memory, MAC));
    assert!(got.unwrap());
    assert_eq!(offered(&asked), [MAC]);
    let next = f.now(&by).await;
    assert_eq!(next["host"], MAC);
    assert_eq!(next["replaces"], f.old["id"]);
    assert_eq!(next["asked"], f.old["asked"]);
    assert!(f.rebuild(&f.run).await.unwrap());
    assert_eq!(f.builds().await, 2);
}

#[tokio::test(start_paused = true)]
async fn a_tester_without_resources_or_a_live_sign_has_no_room() {
    let f = refused(|_, _| {}).await;
    f.link().await;
    let (mac, _busy) = mac(&f).await;
    let tester = f.memory.connect("tester.host-b");
    for (doc, k, v) in [
        ("resources", "in_force", Value::Null),
        ("resources", "host", json!(LINUX)),
        ("alive", "host", Value::Null),
    ] {
        both(&f).await;
        pool(&f.memory, MAC, json!(64)).await;
        let name = format!("doc.tester.{doc}.{MAC}");
        let mut row = tester.doc_get(&name).await.unwrap().unwrap().value;
        row[k] = v;
        owner::replace(&tester, &name, row).await.unwrap();
        assert!(rebuild_at(&mac, &f).await.is_err(), "{doc} {k}");
    }
}

/// The pool falls between the choice and the start, and the next look chooses again.
#[tokio::test(start_paused = true)]
async fn a_pool_that_shrinks_after_the_choice_holds_the_rebuild_up() {
    let f = refused(|_, _| {}).await;
    let by = f.link().await;
    let (mac, _busy) = mac(&f).await;
    both(&f).await;
    pool(&f.memory, MAC, json!(32)).await;
    let shrinks = async {
        let coordinator = f.memory.connect("coordinator");
        let mut asks = coordinator.requests("coordinator").await.unwrap();
        let ask = asks.next().await.unwrap().unwrap();
        pool(&f.memory, MAC, json!(24)).await;
        let m = ask.message.as_ref().unwrap();
        let choice = Reply::value(json!({"host":MAC,"reason":"room"}));
        coordinator.answer(m, choice.body(&m.env.id)).await.unwrap();
        ask.ack().await.unwrap();
    };
    let (got, ()) = tokio::join!(rebuild_at(&mac, &f), shrinks);
    assert!(got.is_err());
    assert!(!f.has(&by).await);
    pool(&f.memory, MAC, json!(48)).await;
    let (got, _) = tokio::join!(rebuild_at(&mac, &f), answer(&f.memory, MAC));
    assert!(got.unwrap());
    assert_eq!(f.now(&by).await["host"], MAC);
}

/// A report that its run, its pass or its recipe does not bear out is no fence, and no
/// absence either.
#[tokio::test(start_paused = true)]
async fn a_report_that_is_not_borne_out_replaces_nothing() {
    let cases: [(&str, Change); 21] = [
        ("no flag", |_, run| {
            run.as_object_mut().unwrap().remove("ready_rebuild");
        }),
        ("no end", |_, run| {
            run.as_object_mut().unwrap().remove("ended_at");
        }),
        ("no reason", |_, run| {
            run.as_object_mut().unwrap().remove("reason");
        }),
        ("a result", |_, run| run["status"] = "pass".into()),
        ("tests", |_, run| {
            run["tests"] = json!({"passed":1,"failed":0,"ignored":0})
        }),
        ("a step that ran", |_, run| {
            run["steps"] = json!([{"name":"lint","status":"pass"}])
        }),
        ("a skipped step that runs", |_, run| {
            run["steps"] = json!([{"name":"lint","status":"skipped"}])
        }),
        ("a note owed", |_, run| run["note_owed"] = true.into()),
        ("another tester", |_, run| {
            run["ready_budget"]["tester"] = MAC.into()
        }),
        ("room", |_, run| {
            run["ready_budget"]["pool_bytes"] = (32 * GIB).into()
        }),
        ("no object", |_, run| run["ready_budget"] = Value::Null),
        ("no bytes", |_, run| {
            let report = run["ready_budget"].as_object_mut().unwrap();
            report.remove("required_bytes");
        }),
        ("another recipe", |_, run| run["recipe_rev"] = 7.into()),
        ("other bytes", |_, run| {
            run["ready_budget"]["required_bytes"] = (40 * GIB).into()
        }),
        ("the later of two", |_, run| {
            run["ready_budget"]["step"] = "later".into()
        }),
        ("a default limit", |_, run| {
            run["ready_budget"]["step"] = "lint".into()
        }),
        ("a smaller step", |_, run| {
            run["ready_budget"] = json!({"tester":LINUX,"step":"small",
                "required_bytes":8 * GIB,"pool_bytes":4 * GIB})
        }),
        ("a row for a step that has none", |_, run| {
            run["steps"] = json!([{"name":"night","status":"skipped",
                "trigger_skip":"trigger-mismatch"}])
        }),
        ("a row without its train", |_, run| {
            run["steps"] = json!([{"name":"train","status":"skipped",
                "trigger_skip":"trigger-mismatch"}])
        }),
        ("a row twice", |_, run| {
            let row = json!({"name":"train","status":"skipped",
                "trigger_skip":"trigger-mismatch","left_for":"train"});
            run["steps"] = json!([row, row]);
        }),
        ("a step of the night", |_, run| {
            run["ready_budget"]["step"] = "night".into();
            run["ready_budget"]["required_bytes"] = (64 * GIB).into();
        }),
    ];
    for (what, change) in cases {
        let f = refused(change).await;
        assert!(f.rebuild(&f.run).await.unwrap(), "{what}");
        assert_eq!(f.now(id(&f.old)).await, f.old, "{what}");
    }
    // The rows of what the run leaves out may be there.
    let f = refused(|_, run| {
        run["steps"] = json!([{"name":"train","status":"skipped",
            "trigger_skip":"trigger-mismatch","left_for":"train"}]);
    })
    .await;
    f.link().await;
}

/// The link waits for the recipe, and needs it no more once it is there.
#[tokio::test(start_paused = true)]
async fn only_an_unlinked_refusal_waits_for_the_recipe() {
    let f = refused(|_, _| {}).await;
    let file = tests_file(&f.site, id(&f.old));
    fs::remove_file(&file).unwrap();
    assert!(f.rebuild(&f.run).await.is_err());
    assert_eq!(f.now(id(&f.old)).await, f.old);
    fs::write(&file, TESTS).unwrap();
    let by = f.link().await;
    fs::remove_file(&file).unwrap();
    let (mac, _busy) = mac(&f).await;
    both(&f).await;
    pool(&f.memory, MAC, json!(32)).await;
    let (got, _) = tokio::join!(rebuild_at(&mac, &f), answer(&f.memory, MAC));
    assert!(got.unwrap());
    assert_eq!(f.now(&by).await["host"], MAC);
}

/// The pass is of MAC here, and LINUX asks it for the recipe, piece by piece.
#[tokio::test(start_paused = true)]
async fn a_peer_reads_the_recipe_from_the_builder_that_has_the_pack() {
    let long = format!("{TESTS}# {}\n", "x".repeat(70 << 10));
    let f = Fenced::new(|old, run| {
        refuse(old, run);
        run["recipe_rev"] = crate::lane::digest(long.as_bytes()).into();
    })
    .await;
    // Its builder is away.
    assert!(f.rebuild(&f.run).await.is_err());
    assert_eq!(f.now(id(&f.old)).await, f.old);
    let (mac, _busy) = mac(&f).await;
    pack(&mac, id(&f.old), &long);
    let serves = async {
        let mut asks = mac.h.requests("builder").await.unwrap();
        for _ in 0..2 {
            let ask = asks.next().await.unwrap().unwrap();
            let m = ask.message.as_ref().unwrap();
            assert_eq!(m.env.kind, "req.builder.artifact");
            let reply = mac.worker.request(mac.h.clone(), m).await.unwrap();
            mac.h.answer(m, reply.body(&m.env.id)).await.unwrap();
            ask.ack().await.unwrap();
        }
    };
    let (by, ()) = tokio::join!(f.link(), serves);
    offer(&f.memory, LINUX, json!(["demo"]), 0).await;
    pool(&f.memory, LINUX, json!(32)).await;
    let (got, _) = tokio::join!(f.rebuild(&f.run), answer(&f.memory, LINUX));
    assert!(got.unwrap());
    assert_eq!(f.now(&by).await["host"], LINUX);
}

/// A stop that comes while the recipe is read keeps the link away.
#[tokio::test(start_paused = true)]
async fn a_stop_during_the_read_of_the_recipe_leaves_no_link() {
    let f = refused(|_, _| {}).await;
    let held = f.site.worker.pack_access.clone().write_owned().await;
    let stop = async {
        tokio::task::yield_now().await;
        let (lander, pass) = (f.memory.connect("lander"), id(&f.old));
        let mark = json!({"id":pass,"reason":format!("ended: replaced by {}", "a".repeat(40))});
        let name = format!("doc.lander.cancel.{pass}");
        lander.doc_create(&name, mark).await.unwrap();
        drop(held);
    };
    let (got, ()) = tokio::join!(f.rebuild(&f.run), stop);
    assert!(!got.unwrap());
    assert!(f.rebuild(&f.run).await.unwrap());
    assert_eq!(f.now(id(&f.old)).await, f.old);
}

#[tokio::test(start_paused = true)]
async fn the_plan_of_a_repository_decides_which_limit_counts() {
    let report = |step: &str, gib: u64| {
        json!({"tester":LINUX,"step":step,
        "required_bytes":gib * GIB,"pool_bytes":24 * GIB})
    };
    let missing = WHOLE.replace("docs-links", "docs");
    for (what, text, report, counts) in [
        ("the step that runs", WHOLE, report("test", 48), true),
        ("a step left out", WHOLE, report("docs-links", 64), false),
        ("a step without a row", &missing, report("test", 48), false),
    ] {
        let f = Fenced::new(|old, run| {
            refused_here(old, run);
            planned(old, run);
            run["recipe_rev"] = crate::lane::digest(text.as_bytes()).into();
            run["ready_budget"] = report;
            run["steps"] =
                json!([{"name":"docs-links","status":"skipped","selection":"unrelated"}]);
        })
        .await;
        pack(&f.site, id(&f.old), text);
        if counts {
            f.link().await;
            continue;
        }
        assert!(f.rebuild(&f.run).await.unwrap(), "{what}");
        assert_eq!(f.now(id(&f.old)).await, f.old, "{what}");
    }
}

/// Two steps have the largest limit, and the plan can have them in another order than the recipe.
#[tokio::test(start_paused = true)]
async fn of_equal_limits_the_first_in_the_plan_counts() {
    let text = "repo='demo'\nunit='repository'
[[step]]\nname='a'\nrun='true'\nmemcap_gb=32
[[step]]\nname='b'\nrun='true'\nmemcap_gb=32\n";
    for (plan, run_plan, step, counts) in [
        (["b", "a"], ["b", "a"], "b", true),
        (["b", "a"], ["b", "a"], "a", false),
        (["a", "b"], ["a", "b"], "a", true),
        (["a", "b"], ["a", "b"], "b", false),
        // The run has the plan of its build in another order, whichever step it names.
        (["b", "a"], ["a", "b"], "b", false),
        (["b", "a"], ["a", "b"], "a", false),
        // Not the steps of the recipe.
        (["b", "b"], ["b", "b"], "b", false),
    ] {
        let f = Fenced::new(|old, run| {
            refused_here(old, run);
            planned(old, run);
            old["test_plan"] = json!(plan.map(|name| json!({"name":name})));
            run["test_plan"] = json!(run_plan.map(|name| json!({"name":name})));
            run["full"] = true.into();
            run["recipe_rev"] = crate::lane::digest(text.as_bytes()).into();
            run["ready_budget"]["step"] = step.into();
        })
        .await;
        pack(&f.site, id(&f.old), text);
        if counts {
            f.link().await;
            continue;
        }
        let what = format!("{plan:?} {run_plan:?} {step}");
        assert!(f.rebuild(&f.run).await.unwrap(), "{what}");
        assert_eq!(f.now(id(&f.old)).await, f.old, "{what}");
    }
}

/// The record of the run is changed after the link, when the pack is gone. Neither a new start
/// nor the start of the rebuild goes by one that contradicts its plan.
#[tokio::test(start_paused = true)]
async fn a_linked_refusal_is_held_to_its_plan_without_the_pack() {
    let skip = json!({"name":"docs-links","status":"skipped","selection":"unrelated"});
    let train = json!({"name":"train","status":"skipped",
        "trigger_skip":"trigger-mismatch","left_for":"train"});
    // In the form of a step for the train, but it is the one that was refused.
    let mut refused = train.clone();
    refused["name"] = "unit".into();
    for (whole, steps, counts) in [
        (true, json!([skip]), true),
        (true, json!([{"name":"test","status":"skipped"}]), false),
        (
            true,
            json!([{"name":"docs-links","status":"skipped"}]),
            false,
        ),
        (true, json!([skip, skip]), false),
        (false, json!([train]), true),
        (false, json!([{"name":"unit","status":"skipped"}]), false),
        (false, json!([train, train]), false),
        (false, json!([refused]), false),
        (false, json!([train, refused]), false),
    ] {
        let text = if whole { WHOLE } else { TESTS };
        let mut f = Fenced::new(|old, run| {
            refused_here(old, run);
            if whole {
                planned(old, run);
                run["recipe_rev"] = crate::lane::digest(text.as_bytes()).into();
                run["ready_budget"]["step"] = "test".into();
                run["ready_budget"]["required_bytes"] = (48 * GIB).into();
            }
        })
        .await;
        pack(&f.site, id(&f.old), text);
        let by = f.link().await;
        fs::remove_file(tests_file(&f.site, id(&f.old))).unwrap();
        f.run["steps"] = steps.clone();
        f.fence(&f.run).await;
        let (mac, _busy) = mac(&f).await;
        // No pair is there: a fence that stands waits for one, and another is over.
        let got = rebuild_at(&mac, &f).await;
        assert_eq!(got.is_err(), counts, "{steps}");
        assert!(!f.has(&by).await);
        let mut next = next_of(&f, &by, MAC, "queued");
        f.save(&next).await;
        let why = mac.worker.stopped(mac.h.as_ref(), &mut next).await.unwrap();
        let wanted = (!counts).then_some(rebuild::UNPROVEN);
        assert_eq!(why.as_deref(), wanted, "{steps}");
    }
}

/// What the tester refuses in a plan hides no limit, and a pass of other steps has none.
#[tokio::test(start_paused = true)]
async fn a_plan_or_a_recipe_that_the_tester_refuses_links_nothing() {
    let other = json!({"name":"other","trigger_skip":"trigger-mismatch"});
    let train = json!({"name":"other","trigger_skip":"trigger-mismatch","left_for":"train"});
    let path = json!({"name":"other","selection":"unrelated","left_for":"train"});
    let word = json!({"name":"other","trigger_skip":"main-only","left_for":"train"});
    let release = "[release]\npaths=['docs/releases']\nsteps=['test']\n";
    for (on, more, row, counts) in [
        ("", "", &other, false),
        ("on=['pull-request','nightly']", "", &other, false),
        ("on=['nightly']", "", &other, true),
        ("on=['nightly']", "", &train, false),
        ("on=['train']", "", &train, true),
        ("on=['train']", "", &other, false),
        ("on=['train']", "", &path, false),
        ("on=['train']", "", &word, false),
        ("on=['train']", release, &other, true),
        ("on=['train','nightly']", release, &other, false),
    ] {
        let text = format!(
            "repo='demo'\nunit='repository'
[[step]]\nname='test'\nrun='true'\nmemcap_gb=32
[[step]]\nname='other'\nrun='true'\nmemcap_gb=64\n{on}\n{more}"
        );
        let f = Fenced::new(|old, run| {
            refused_here(old, run);
            planned(old, run);
            for r in [old, &mut *run] {
                r["test_plan"] = json!([{"name":"test"}, row]);
            }
            run["full"] = row["selection"].is_null().into();
            run["recipe_rev"] = crate::lane::digest(text.as_bytes()).into();
            run["ready_budget"]["step"] = "test".into();
        })
        .await;
        pack(&f.site, id(&f.old), &text);
        if counts {
            f.link().await;
            continue;
        }
        assert!(f.rebuild(&f.run).await.unwrap(), "{on} {row}");
        assert_eq!(f.now(id(&f.old)).await, f.old, "{on} {row}");
    }
    for (from, to, counts) in [
        ("repo='demo'", "repo='other'", false),
        ("unit='demo'", "unit='other'", false),
        ("unit='demo'\n", "", true),
    ] {
        let text = TESTS.replacen(from, to, 1);
        let f = refused(|_, run| {
            run["recipe_rev"] = crate::lane::digest(text.as_bytes()).into();
        })
        .await;
        pack(&f.site, id(&f.old), &text);
        if counts {
            f.link().await;
            continue;
        }
        assert!(f.rebuild(&f.run).await.unwrap(), "{to}");
        assert_eq!(f.now(id(&f.old)).await, f.old, "{to}");
    }
}

/// A tester with the pool and no slots, and then with slots and a smaller pool, was never fit.
#[tokio::test(start_paused = true)]
async fn a_pair_is_judged_by_one_record_of_its_tester() {
    let f = refused(|_, _| {}).await;
    f.link().await;
    let (mac, _busy) = mac(&f).await;
    both(&f).await;
    let tester = f.memory.connect("tester.host-b");
    let name = format!("doc.tester.resources.{MAC}");
    let slots = async |slots: u32, gib: u64| {
        let mut row = tester.doc_get(&name).await.unwrap().unwrap().value;
        row["in_force"] = json!({"figures":{"slots":slots},"pool_bytes":gib * GIB});
        owner::replace(&tester, &name, row).await.unwrap();
    };
    slots(0, 32).await;
    let gate = f.memory.gate(&format!("get:doc.builder.resources.{MAC}"));
    let changes = async {
        gate.reached().await;
        slots(6, 24).await;
        gate.open();
    };
    let ask = either();
    let budget = Budget::of(&f.run).unwrap();
    let (h, none) = (mac.h.as_ref(), Value::Null);
    let request = ask.to_json();
    let found = (mac.worker).candidates(h, &request, &none, For::Recovery, budget.as_ref());
    let (found, ()) = tokio::join!(found, changes);
    assert!(found.unwrap().is_empty());
}

/// The rebuild `by` of `f.old` on `host`.
fn next_of(f: &Fenced, by: &str, host: &str, status: &str) -> Value {
    let mut next = f.old.clone();
    next["id"] = by.into();
    next["replaces"] = f.old["id"].clone();
    next["status"] = status.into();
    next["steps"] = json!([]);
    next["host"] = host.into();
    if host == MAC {
        next["platform"] = "macos".into();
        next["arch"] = "aarch64".into();
    }
    next
}

/// Who takes over the rebuild or asks for it again is held to the same budget.
#[tokio::test(start_paused = true)]
async fn a_retry_of_the_rebuild_keeps_the_budget() {
    let f = refused(|_, _| {}).await;
    let by = f.link().await;
    let mut next = next_of(&f, &by, MAC, "not-run");
    next["published"] = true.into();
    f.save(&next).await;
    enable(&f.site);
    let (mac, _busy) = mac(&f).await;
    both(&f).await;
    let (h, worker) = (&f.site.h, &f.site.worker);
    let mut again = either();
    again.env.kind = "req.builder.again".into();
    again.body = json!({"id":by});
    pool(&f.memory, LINUX, json!(64)).await;
    pool(&f.memory, MAC, json!(24)).await;
    let refused = worker.request(h.clone(), &again).await.unwrap_err();
    assert_eq!(refused.to_string(), routing::NO_PAIR);
    // Nor does one that names the host get around it.
    let mut pinned = again.clone();
    pinned.env.id = "pinned".into();
    pinned.env.host = Some(LINUX.into());
    let refused = worker.request(h.clone(), &pinned).await.unwrap_err();
    assert!(
        refused.to_string().contains("no longer eligible"),
        "{refused}"
    );

    pool(&f.memory, MAC, json!(32)).await;
    // One that names a fit host stays there, for the builder and for the tester. A delivery
    // that comes again changes nothing.
    pinned.env.host = Some(MAC.into());
    for _ in 0..2 {
        let reply = mac.worker.request(mac.h.clone(), &pinned).await.unwrap();
        let made = reply.value.unwrap()["id"].as_str().unwrap().to_owned();
        let mut row = f.now(&made).await;
        assert_eq!(row["host"], MAC);
        assert_eq!(row["platform"], "macos");
        assert_eq!(row["again_of"], *by);
        assert!(row["ready_placement"].is_string());
        let why = mac.worker.stopped(mac.h.as_ref(), &mut row).await.unwrap();
        assert!(why.is_none(), "{why:?}");
    }
    let reply = worker.request(h.clone(), &again).await.unwrap();
    let retry = reply.value.unwrap()["id"].as_str().unwrap().to_owned();
    let name = key(&retry);
    let (got, asked) = tokio::join!(worker.place_accepted(h, &name), answer(&f.memory, MAC));
    assert!(!got.unwrap());
    assert_eq!(offered(&asked), [MAC]);
    assert!(mac.worker.place_accepted(&mac.h, &name).await.unwrap());
    let mut row = f.now(&retry).await;
    assert_eq!(row["host"], MAC);
    let why = mac.worker.stopped(mac.h.as_ref(), &mut row).await.unwrap();
    assert!(why.is_none());
    // However it came there, it does not start where it was refused.
    row["host"] = LINUX.into();
    let why = worker.stopped(h.as_ref(), &mut row).await.unwrap();
    assert_eq!(why.as_deref(), Some(rebuild::UNPROVEN));
}

#[tokio::test(start_paused = true)]
async fn no_rebuild_counts_on_the_host_that_refused() {
    for (host, counts) in [(LINUX, false), (MAC, true)] {
        let f = refused(|_, _| {}).await;
        let by = f.link().await;
        f.save(&next_of(&f, &by, host, "queued")).await;
        let old = f.now(id(&f.old)).await;
        let linked = f.site.worker.linked(f.site.h.as_ref(), &old).await;
        assert_eq!(linked.is_ok(), counts, "{host}");
        assert_eq!(f.rebuild(&f.run).await.is_ok(), counts, "{host}");
    }
}

/// The builder of the rebuild goes away. Its peer is the one that refused.
#[tokio::test(start_paused = true)]
async fn the_host_that_refused_takes_no_rebuild_over() {
    for refusal in [true, false] {
        let f = Fenced::new(|old, run| {
            refused_here(old, run);
            if !refusal {
                run.as_object_mut().unwrap().remove("ready_budget");
            }
        })
        .await;
        pack(&f.site, id(&f.old), TESTS);
        let by = f.link().await;
        sign(&f.memory.connect("builder.host-b"), MAC).await;
        f.save(&next_of(&f, &by, MAC, "queued")).await;
        f.clock.advance(chrono::Duration::hours(2));
        offer(&f.memory, LINUX, json!(["demo"]), 0).await;
        pool(&f.memory, LINUX, json!(64)).await;
        let mut known = Default::default();
        let look = f.site.worker.look_absent(&f.site.h, &mut known);
        if refusal {
            look.await.unwrap();
        } else {
            tokio::join!(look, answer(&f.memory, LINUX)).0.unwrap();
        }
        let host = if refusal { MAC } else { LINUX };
        assert_eq!(f.now(&by).await["host"], host);
    }
}

/// An absence says nothing of a pool.
#[tokio::test(start_paused = true)]
async fn the_rebuild_after_an_absence_asks_for_no_pool() {
    let f = Fenced::new(here).await;
    let by = f.link().await;
    let next = next_of(&f, &by, MAC, "queued");
    assert!(
        f.site
            .worker
            .budget_for(f.site.h.as_ref(), &next)
            .await
            .unwrap()
            .is_none()
    );
    both(&f).await;
    let found = super::super::ready_placement::pairs(&f.site, &either(), For::Recovery).await;
    assert_eq!(found, [LINUX, MAC]);
}

macro_rules! example {
    ($name:literal) => {
        (
            $name,
            include_str!(concat!(
                "../../../../../../../contracts/tester/doc.tester.run.v2.examples/",
                $name,
                ".json"
            )),
        )
    };
}

/// The examples of the contract, each with the digest of a recipe that is as it says.
#[tokio::test(start_paused = true)]
async fn the_examples_of_the_contract_are_read_as_it_says() {
    let unit = "repo='demo'\nunit='demo'\n[[step]]\nname='smoke'\nrun='true'
[[step]]\nname='unit'\nrun='true'\nmemcap_gb=32\n";
    let whole = "repo='demo'\nunit='repository'
[[step]]\nname='unit'\nrun='true'\nmemcap_gb=32
[[step]]\nname='integration'\nrun='true'\nmemcap_gb=48
[[step]]\nname='docs-links'\nrun='true'\nmemcap_gb=64\npaths=['docs/**']
[[step]]\nname='night'\nrun='true'\nmemcap_gb=64\non=['nightly']\n";
    for (name, text) in [
        example!("ok/ready-fenced-after-budget"),
        example!("ok/ready-budget-repository"),
        example!("reader-bad/ready-budget-after-step"),
        example!("reader-bad/ready-budget-fits"),
        example!("reader-bad/ready-budget-on-pass"),
        example!("reader-bad/ready-budget-smaller-step"),
        example!("reader-bad/ready-budget-with-tests"),
        example!("reader-bad/ready-budget-without-flag"),
        example!("reader-bad/ready-budget-wrong-tester"),
    ] {
        let mut example: Value = serde_json::from_str(text).unwrap();
        let recipe = match example["unit"] == "repository" {
            true => whole,
            false => unit,
        };
        example["recipe_rev"] = crate::lane::digest(recipe.as_bytes()).into();
        let f = Fenced::new(|old, run| {
            refuse(old, run);
            if example["unit"] == "repository" {
                planned(old, run);
                old["test_plan"] = example["test_plan"].clone();
            }
            old["id"] = example["build"].clone();
            old["asked"]["request"]["body"]["id"] = example["build"].clone();
            old["asked"]["request"]["env"]["id"] = example["asked"]["event"]["ask"].clone();
            *run = example.clone();
        })
        .await;
        let (mac, _busy) = mac(&f).await;
        pack(&mac, id(&f.old), recipe);
        let got = rebuild_at(&mac, &f).await;
        let old = f.now(id(&f.old)).await;
        if name.starts_with("ok/") {
            assert_eq!(got.unwrap_err().to_string(), routing::NO_PAIR, "{name}");
            assert_eq!(old["replaced"]["ready_run"], f.run["id"], "{name}");
        } else {
            assert!(got.unwrap(), "{name}");
            assert_eq!(old, f.old, "{name}");
        }
    }
}
