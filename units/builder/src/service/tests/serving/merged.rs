use super::*;
use crate::lane::scripted::{MAIN, RESTAGED_TIP, Train};
use crate::waits::ReadyMode;
use std::sync::atomic::Ordering;

fn enable(site: &Site) {
    let waits = &site.worker.lane.cfg.waits;
    let mut settings = waits.get();
    settings
        .ready_mode
        .insert("hgl-ai".into(), ReadyMode::Merged);
    waits.set(settings);
}

fn request(site: &Site, unit: &str) -> Value {
    let mut ask = site.ask(FIRST)["asked"].take();
    ask["request"]["env"]["seat_parts"] =
        json!({"kind":"worker","role":"impl","repo":"hgl-ai","issue":12});
    ask["request"]["env"]["about"] = json!({"repo":"hgl-ai","issue":12,"head":HEAD});
    ask["request"]["body"]["unit"] = unit.into();
    site.worker.initial(site.h.as_ref(), FIRST, ask)
}

#[tokio::test(start_paused = true)]
async fn queued_ready_takes_one_main_and_hands_off_the_merged_plan() {
    let unit = crate::unit::REPOSITORY;
    let site = Site::with_unit(unit, "[[step]]\nname='old'\nrun='true'\n", None, |_| {}).await;
    let slot = site.worker.slots.acquire().await.unwrap();
    let (started, finish) = site.hold_step();
    site.script.tree.lock().unwrap().list = Some(json!([{"key":PLACE}]));
    *site.script.main.lock().unwrap() = Some(HEAD);
    let tests = site.root.path().join("task/src/tests.toml");
    fs::write(
        &tests,
        "repo='hgl-ai'\n[[step]]\nname='old-test'\nrun='true'\n",
    )
    .unwrap();
    site.worker
        .submit(site.h.clone(), request(&site, unit))
        .await
        .unwrap();
    assert_eq!(site.saved(FIRST).await["status"], "queued");
    enable(&site);
    *site.script.main.lock().unwrap() = Some(MAIN);
    *site.script.main_recipe.lock().unwrap() = Some(format!(
        "repo='hgl-ai'\nunit='{unit}'\n[[step]]\nname='new'\nrun='true'\n"
    ));
    *site.script.merged_recipe.lock().unwrap() = Some(format!(
        "repo='hgl-ai'\nunit='{unit}'\n[[step]]\nname='candidate'\nrun='true'\n"
    ));
    // Main advances again after the probe but before the merge checkout.
    let script = Arc::downgrade(&site.script);
    *site.script.free.lock().unwrap() = Some(Box::new(move || {
        *script.upgrade().unwrap().main.lock().unwrap() = Some(RESTAGED_TIP);
    }));
    fs::write(
        tests,
        "repo='hgl-ai'\n[[step]]\nname='new-test'\nrun='true'\n",
    )
    .unwrap();
    drop(slot);
    tokio::select! {
        result = started => result.unwrap(),
        row = site.ended(FIRST) => panic!("ended before the first step: {row}"),
    }
    for next in [
        "0000000000000000000000000000000000000000",
        "1111111111111111111111111111111111111111",
        "2222222222222222222222222222222222222222",
        "3333333333333333333333333333333333333333",
        "4444444444444444444444444444444444444444",
        "5555555555555555555555555555555555555555",
        "6666666666666666666666666666666666666666",
        "7777777777777777777777777777777777777777",
        "8888888888888888888888888888888888888888",
        "9999999999999999999999999999999999999999",
    ] {
        *site.script.main.lock().unwrap() = Some(next);
        let mut landing = landed_artifact(SECOND, unit, 1);
        landing["repo"] = "hgl-ai".into();
        landing["head"] = next.into();
        assert_eq!(
            landing::newer(&site.saved(FIRST).await, [&landing].into_iter()),
            None
        );
    }
    finish.send(()).unwrap();
    let row = site.ended(FIRST).await;
    assert_eq!(row["status"], "pass", "{row}");
    *site.script.main.lock().unwrap() = Some(HEAD);
    site.worker.drained().await;
    site.worker
        .submit(site.h.clone(), request(&site, unit))
        .await
        .unwrap();
    assert_eq!(row["checkout_sha"], RESTAGED_TIP);
    assert_eq!(row["base_sha"], MAIN);
    assert_eq!(row["compared"], MAIN);
    assert_eq!(row["head"], HEAD);
    assert!(row["ready_key"].is_string(), "{row}");
    let steps = row["steps"].as_array().unwrap();
    assert!(
        steps
            .iter()
            .any(|s| s["name"] == "new" && s["status"] == "pass")
    );
    assert!(
        !steps
            .iter()
            .any(|s| s["name"] == "old" || s["name"] == "candidate")
    );
    assert_eq!(row["test_plan"], json!([{"name":"new-test"}]));
    let events = site.memory.stored();
    let mut built = events.iter().filter(|s| s.subject == BUILT);
    let event = built.next().unwrap().decode().unwrap();
    assert!(built.next().is_none());
    assert_eq!(event.env.v, 4);
    assert_eq!(event.body["base_sha"], MAIN);
    assert_eq!(event.body["tree"], row["tree"]);
    assert_eq!(event.body["test_plan"], row["test_plan"]);
    assert_eq!(event.body["test"], json!({"release":true}));
    let errors = Contracts::built()
        .unwrap()
        .check("evt.builder.built.v4", &event.to_json());
    assert!(errors.is_empty(), "{errors:?}");
    let tree = site.script.tree.lock().unwrap();
    assert!(tree.makes.iter().any(|m| m["purpose"] == "gate"));
    let merges: Vec<_> = tree.makes.iter().filter_map(|m| m.get("merge")).collect();
    assert_eq!(merges, [&json!({"base":MAIN,"head":HEAD})]);
}

#[tokio::test(start_paused = true)]
async fn merged_tests_cannot_shadow_a_step_of_either_recipe() {
    let unit = crate::unit::REPOSITORY;
    for name in ["landed", "candidate"] {
        let site =
            Site::with_unit(unit, "[[step]]\nname='landed'\nrun='true'\n", None, |_| {}).await;
        enable(&site);
        *site.script.merged_recipe.lock().unwrap() = Some(format!(
            "repo='hgl-ai'\nunit='{unit}'\n[[step]]\nname='candidate'\nrun='true'\n"
        ));
        fs::write(
            site.root.path().join("task/src/tests.toml"),
            format!("repo='hgl-ai'\n[[step]]\nname='{name}'\nrun='true'\n"),
        )
        .unwrap();
        site.worker
            .submit(site.h.clone(), request(&site, unit))
            .await
            .unwrap();
        let row = site.ended(FIRST).await;
        site.worker.drained().await;
        assert_eq!(row["status"], "not-run", "{row}");
        assert!(
            row["reason"]
                .as_str()
                .unwrap()
                .contains(&format!("step {name} is in both")),
            "{row}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn merged_ready_reuses_the_primary_checkout_on_a_build_only_host() {
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    enable(&site);
    for id in [FIRST, SECOND] {
        site.submit(id).await;
        let row = site.ended(id).await;
        site.worker.drained().await;
        assert_eq!(row["status"], "pass", "{row}");
        assert_eq!(row["gate_place"], true, "{row}");
        site.script.tree.lock().unwrap().list = Some(json!([{"key":PLACE}]));
    }
    let tree = site.script.tree.lock().unwrap();
    let merges: Vec<_> = tree
        .makes
        .iter()
        .filter(|m| m["merge"].is_object())
        .collect();
    assert_eq!(merges.len(), 2);
    assert!(merges.iter().all(|m| m["create"]["kind"] == "implement"));
}

#[tokio::test(start_paused = true)]
async fn conflict_ends_before_steps_and_republication_is_idempotent() {
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    enable(&site);
    site.script.conflict.store(true, Ordering::Relaxed);
    site.run(|_, _, _, _| panic!("a conflicting checkout ran a step"));
    let ask = request(&site, "demo");
    site.worker
        .submit(site.h.clone(), ask.clone())
        .await
        .unwrap();
    let row = site.ended(FIRST).await;
    site.worker.drained().await;
    assert_eq!(row["status"], "not-run", "{row}");
    assert_eq!(row["steps"], json!([]));
    site.worker.submit(site.h.clone(), ask).await.unwrap();
    let events = site.memory.stored();
    assert!(!events.iter().any(|e| e.subject == BUILT));
    let mut notices = events.iter().filter(|e| e.subject == "evt.builder.not_run");
    let event = notices.next().unwrap().decode().unwrap();
    assert!(notices.next().is_none());
    assert_eq!(
        event.body["conflict"],
        json!({
            "head":HEAD,"base_sha":MAIN,"files":["a file","z"]
        })
    );
    let errors = Contracts::built()
        .unwrap()
        .check("evt.builder.not_run.v1", &event.to_json());
    assert!(errors.is_empty(), "{errors:?}");
}

#[tokio::test(start_paused = true)]
async fn takeover_keeps_a_pin_even_after_the_setting_and_main_change() {
    let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
    let mut ask = request(&site, "demo");
    ask["ready_main"] = MAIN.into();
    ask["moved"] = json!([{"from":"host-b","at":"20261218T180000Z"}]);
    *site.script.main.lock().unwrap() = Some(HEAD);
    site.worker.submit(site.h.clone(), ask).await.unwrap();
    let row = site.ended(FIRST).await;
    site.worker.drained().await;
    assert_eq!(row["status"], "pass", "{row}");
    assert_eq!(row["base_sha"], MAIN);
    let tree = site.script.tree.lock().unwrap();
    assert_eq!(tree.makes.len(), 1);
    assert_eq!(tree.makes[0]["merge"]["base"], MAIN);
}

#[tokio::test(start_paused = true)]
async fn head_mode_and_batch_tips_keep_the_pushed_checkout() {
    for batch in [false, true] {
        let site = Site::new("[[step]]\nname='lint'\nrun='true'\n").await;
        if batch {
            enable(&site);
            *site.script.train.lock().unwrap() = Train::Single;
        }
        site.submit(FIRST).await;
        let row = site.ended(FIRST).await;
        site.worker.drained().await;
        assert_eq!(row["status"], "pass", "{row}");
        assert_eq!(row["checkout_sha"], HEAD);
        assert!(row["base_sha"].is_null());
        assert!(
            site.script
                .tree
                .lock()
                .unwrap()
                .makes
                .iter()
                .all(|m| m["at"] == HEAD)
        );
    }
}
