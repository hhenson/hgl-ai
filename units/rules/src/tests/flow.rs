use super::*;
use futures::StreamExt;

/// Play the active lander for one check of the rules. The request that it got.
async fn lander(bus: &MemoryHub, reply: Reply) -> Message {
    let hub = bus.connect("lander");
    let got = hub.requests("lander").await.unwrap().next().await;
    let got = got.unwrap().unwrap();
    let m = got.message.as_ref().unwrap().clone();
    assert_eq!(m.env.kind, "req.lander.check-rules");
    assert!(
        schema::accepts("req.lander.check-rules.v1", &m.body),
        "{}",
        m.body
    );
    hub.answer(&m, reply.body(&m.env.id)).await.unwrap();
    got.ack().await.unwrap();
    m
}
/// The reply to `m` and what the lander was asked for it. An edit that ends without an
/// ask fails the test at once.
async fn checked(bus: &MemoryHub, ctx: &Ctx, m: &Message, reply: Reply) -> (Reply, Message) {
    let edit = Rules.request(ctx, m);
    tokio::pin!(edit);
    let asked = tokio::select! {
        biased;
        asked = lander(bus, reply) => asked,
        early = &mut edit => panic!("the lander was not asked: {early:?}"),
    };
    (edit.await, asked)
}
fn nothing_affected() -> Reply {
    Reply::value(json!({"scope":[],"repositories":[]}))
}
fn result(repo: &str, field: &str, why: &str) -> Value {
    let mut row = json!({"repo":repo,"existing":[],"introduced":[],"resolved":[],"unavailable":[]});
    row[field] = json!([why]);
    row
}
fn wide() -> Value {
    json!([{"id":"wide","when":{"repo":["hgl-*"]},"steps":{"land":{"needs":["tested"]}}}])
}

#[tokio::test]
async fn a_wider_landing_policy_is_not_published_while_the_lander_is_down() {
    let (bus, clock) = MemoryHub::scripted();
    let ctx = context(&bus);
    let before = ok(&ctx, &set("base", "tasks_in_hand", json!(2))).await;
    let m = set("wide", "flow", wide());
    let mut asked = Rules.request(&ctx, &m);
    assert!((&mut asked).now_or_never().is_none(), "nobody was asked");
    clock.advance(chrono::Duration::minutes(2));
    let reply = asked.await;
    assert_eq!(reply.state, State::Refused);
    assert!(reply.reason.unwrap().contains("it gave no answer"));
    let doc = ctx.hub.doc_get(RULES).await.unwrap().unwrap();
    assert_eq!(before["revision"], doc.revision.0);
    assert!(doc.value.get("flow").is_none());
}

#[tokio::test]
async fn the_landers_answer_decides_a_wider_landing_policy() {
    let (bus, ctx) = fixture();
    let start = json!({
        "lander":{"group_proof":{"hgl-a":"compile"}},
        "rules":{"max_warnings":1},
    });
    ctx.hub.doc_create(RULES, start.clone()).await.unwrap();
    let answer = |rows: Value| {
        let scope: Vec<_> = rows
            .as_array()
            .unwrap()
            .iter()
            .map(|r| &r["repo"])
            .collect();
        Reply::value(json!({"scope":scope,"repositories":rows}))
    };
    for (i, (reply, why)) in [
        (Reply::refused("no active defaults"), "no active defaults"),
        (
            answer(json!([result(
                "hgl-a",
                "introduced",
                "compile conflicts with land"
            )])),
            "for hgl-a: compile conflicts with land",
        ),
        (
            answer(json!([result("hgl-a", "unavailable", "no landed plan")])),
            "for hgl-a: no landed plan",
        ),
        (nothing_affected(), "its scope lacks hgl-a"),
        (
            Reply::value(json!({"scope":["hgl-a"],"repositories":[]})),
            "do not match its scope",
        ),
        (Reply::done(), "breaks check-rules-answer.v1"),
        (
            answer(json!([result("hgl-a", "resolved", "")])),
            "breaks check-rules-answer.v1",
        ),
        (
            answer(json!([
                result("hgl-a", "existing", "no train"),
                {"repo":"bad/name","existing":[],"introduced":[],"resolved":[],"unavailable":[]}
            ])),
            "breaks check-rules-answer.v1",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let m = set(&format!("no-{i}"), "flow", wide());
        let (refused, asked) = checked(&bus, &ctx, &m, reply).await;
        assert_eq!(refused.state, State::Refused, "{why}");
        let reason = refused.reason.unwrap();
        assert!(reason.contains(why), "{reason}, not {why}");
        assert_eq!(asked.body["current"], json!({"lander":start["lander"]}));
        assert_eq!(asked.body["proposed"]["lander"], start["lander"]);
        assert_eq!(asked.body["proposed"]["flow"][0]["id"], "wide");
        assert_eq!(current(&ctx).await, start);
    }

    let known = answer(json!([
        result("hgl-a", "existing", "no train"),
        result("hgl-b", "existing", "no plan"),
    ]));
    let m = set("yes", "flow", wide());
    let (reply, _) = checked(&bus, &ctx, &m, known).await;
    assert_eq!(reply.state, State::Done, "{reply:?}");
    let changed = reply.value.unwrap();
    // Each fault is told, whatever the limit for the offers of the mix.
    for (i, (repo, why)) in [("hgl-a", "no train"), ("hgl-b", "no plan")]
        .iter()
        .enumerate()
    {
        let line = changed["warnings"][i].as_str().unwrap();
        assert!(line.contains(repo) && line.contains(why), "{line}");
    }
    assert_eq!(ok(&ctx, &m).await, changed);

    // Faults of any size and number refuse no edit.
    ok(&ctx, &set("narrow", "flow", Value::Null)).await;
    for (i, existing) in [json!(["\\".repeat(300 * 1024)]), json!(vec!["x"; 100_000])]
        .into_iter()
        .enumerate()
    {
        let mut row = result("hgl-a", "existing", "");
        row["existing"] = existing;
        let m = set(&format!("big-{i}"), "flow", wide());
        let (reply, _) = checked(&bus, &ctx, &m, answer(json!([row]))).await;
        assert_eq!(reply.state, State::Done, "{:?}", reply.reason);
        let value = reply.value.unwrap();
        let first = value["warnings"][0].as_str().unwrap();
        assert!(first.starts_with("landing of hgl-a") && first.len() <= 200);
        ok(&ctx, &set(&format!("undo-{i}"), "flow", Value::Null)).await;
    }

    // Less coverage needs no answer. A revert that widens it again does.
    ok(&ctx, &set("clear", "flow", Value::Null)).await;
    let back = revert("back", &changed["revision"]);
    let conflict = answer(json!([result("hgl-a", "introduced", "conflict")]));
    let (refused, _) = checked(&bus, &ctx, &back, conflict).await;
    assert_eq!(refused.state, State::Refused);
    assert!(current(&ctx).await.get("flow").is_none());
}

#[tokio::test]
async fn row_metadata_survives_reorder_and_unrelated_edits_and_tracks_reverts() {
    let (_, ctx) = fixture();
    let base = ok(&ctx, &set("base", "tasks_in_hand", json!(2))).await;
    let mut rows = json!([
        {"id":"fast","when":{"repo":["compiler"]},"steps":{"ready":{"needs":[]}},"set":"ignored"},
        {"id":"other","when":{"repo":["other"]},"steps":{}}
    ]);
    let first = ok(&ctx, &set("first", "flow", rows.clone())).await;
    let saved = current(&ctx).await["flow"].clone();
    assert_eq!(saved[0]["set"]["rev"], base["revision"]);
    assert_eq!(saved[0]["set"]["by"], "op");
    assert_eq!(saved[0]["set"]["reason"], "adjust");
    assert_eq!(saved[0]["set"], saved[1]["set"]);
    assert!(
        first["warnings"][0]
            .as_str()
            .unwrap()
            .contains("tested-alone")
    );

    rows.as_array_mut().unwrap().swap(0, 1);
    let moved = ok(&ctx, &set("move", "flow", rows.clone())).await;
    assert_eq!(current(&ctx).await["flow"], json!([saved[1], saved[0]]));
    let replay = ok(&ctx, &set("same", "flow", rows.clone())).await;
    assert_eq!(replay["state"], "unchanged");
    assert_eq!(replay["revision"], moved["revision"]);

    let batch = ok(&ctx, &set("batch", "lander.batch.compiler", json!(0))).await;
    assert_eq!(current(&ctx).await["lander"]["batch"]["compiler"], 0);
    assert_eq!(current(&ctx).await["flow"], json!([saved[1], saved[0]]));
    rows[1]["steps"]["ready"]["needs"] = json!(["tested-alone"]);
    let edited = ok(&ctx, &set("edit", "flow", rows)).await;
    let after = current(&ctx).await;
    assert_eq!(after["flow"][0], saved[1]);
    assert_eq!(after["flow"][1]["set"]["rev"], batch["revision"]);

    let denied = controller(revert("denied-undo", &first["revision"]));
    refuse(&ctx, &denied).await;
    ok(&ctx, &revert("operator-undo", &first["revision"])).await;
    let after = current(&ctx).await;
    assert_eq!(after["flow"][0]["set"]["rev"], edited["revision"]);
    assert_eq!(after["flow"][1], saved[1]);
}

#[tokio::test]
async fn rejects_malformed_rows_and_proofs_that_the_step_cannot_read() {
    let (_, ctx) = fixture();
    for (i, (row, why)) in [
        (json!({"id":"f","steps":{"ready":{}}}), "invalid flow"),
        (
            json!({"id":"f","steps":{},"when":{"branch":["main"]}}),
            "unread condition branch",
        ),
        (
            json!({"id":"f","steps":{"ready":{"needs":[]}},"when":{"labels":["urgent"]}}),
            "unread condition labels",
        ),
        (
            json!({"id":"f","steps":{"publish":{"needs":[]}}}),
            "unread step publish",
        ),
        (
            json!({"id":"f","steps":{"land":{"needs":["benchmarked"]}}}),
            "cannot read proof benchmarked",
        ),
        (
            json!({"id":"f","steps":{"ready":{"needs":["tested"]}}}),
            "cannot read proof tested",
        ),
        (
            json!({"id":"f","steps":{"join":{"needs":["signed","signed"]}}}),
            "repeats proof signed",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let reply = Rules
            .request(&ctx, &set(&format!("bad-{i}"), "flow", json!([row])))
            .await;
        assert_eq!(reply.state, State::Refused);
        assert!(reply.reason.unwrap().contains(why));
        assert!(ctx.hub.doc_get(RULES).await.unwrap().is_none());
    }
    for (i, (key, value)) in [
        ("flow.row", json!({})),
        ("lander.batch.compiler", json!(65)),
        ("lander.batch.bad/repo", json!(2)),
    ]
    .into_iter()
    .enumerate()
    {
        refuse(&ctx, &set(&format!("invalid-{i}"), key, value)).await;
    }
}

#[tokio::test]
async fn group_conflict_is_set_and_cleared_per_repository_beside_batch() {
    let (_, ctx) = fixture();
    let key = "lander.group_conflict.demo";
    // Clearing what was never set adds no section.
    ok(&ctx, &set("base", "tasks_in_hand", json!(2))).await;
    let absent = ok(&ctx, &set("absent", key, Value::Null)).await;
    assert_eq!(absent["state"], "unchanged");
    assert!(current(&ctx).await.get("lander").is_none());

    ok(&ctx, &set("batch", "lander.batch.demo", json!(5))).await;
    let turn = ok(&ctx, &set("turn", key, json!("turn"))).await;
    let other = set("other", "lander.group_conflict.a.b", json!("wait"));
    ok(&ctx, &tapped(other)).await;
    let both = json!({"batch":{"demo":5},"group_conflict":{"demo":"turn","a.b":"wait"}});
    assert_eq!(current(&ctx).await["lander"], both);

    for (i, (key, value, why)) in [
        (key, json!("later"), "group_conflict wait or turn"),
        (key, json!(true), "group_conflict wait or turn"),
        (key, json!({"mode":"turn"}), "group_conflict wait or turn"),
        (
            "lander.group_conflict.bad/repo",
            json!("turn"),
            "invalid req.rules.set.v1",
        ),
        (
            "lander.group_conflict.a=b",
            json!("turn"),
            "invalid repository in lander.group_conflict",
        ),
        (
            "lander.group_conflict",
            json!({"demo":"wait"}),
            "use lander.batch.REPO or lander.group_conflict.REPO",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let m = set(&format!("bad-{i}"), key, value);
        let reply = Rules.request(&ctx, &m).await;
        assert_eq!(reply.state, State::Refused, "{key}");
        let reason = reply.reason.unwrap();
        assert!(reason.contains(why), "{key}: {reason}");
        assert_eq!(current(&ctx).await["lander"], both);
    }
    refuse(&ctx, &controller(set("controller", key, json!("wait")))).await;
    let untapped = message(
        "owner",
        "untapped",
        json!({"key":key,"value":"wait","by":"op","reason":"adjust"}),
    );
    refuse(&ctx, &untapped).await;

    ok(&ctx, &set("more", "lander.batch.demo", json!(6))).await;
    ok(&ctx, &set("clear", key, Value::Null)).await;
    assert_eq!(
        current(&ctx).await["lander"],
        json!({"batch":{"demo":6},"group_conflict":{"a.b":"wait"}})
    );
    ok(&ctx, &revert("undo", &turn["revision"])).await;
    assert_eq!(
        current(&ctx).await["lander"],
        json!({"batch":{"demo":5},"group_conflict":{"demo":"turn"}})
    );
}

#[tokio::test]
async fn each_lander_figure_is_set_within_its_limits_and_cleared() {
    let (_, ctx) = fixture();
    // Clearing what was never set adds no section.
    ok(&ctx, &set("base", "tasks_in_hand", json!(2))).await;
    let red = "lander.figures.red_builds";
    let absent = ok(&ctx, &set("absent", red, Value::Null)).await;
    assert_eq!(absent["state"], "unchanged");
    assert!(current(&ctx).await.get("lander").is_none());

    ok(&ctx, &set("batch", "lander.batch.demo", json!(5))).await;
    let shape = &crate::schema::sections()["lander"]["properties"]["figures"]["properties"];
    let fields = shape.as_object().unwrap();
    assert!(fields.contains_key("red_builds"));
    let mut expected = json!({});
    for (field, limits) in fields {
        let key = format!("lander.figures.{field}");
        let low = limits["minimum"].as_i64().unwrap();
        let high = limits["maximum"].as_i64().unwrap();
        for n in [low, high] {
            ok(&ctx, &set(&format!("{field}-{n}"), &key, json!(n))).await;
            expected[field] = json!(n);
            assert_eq!(current(&ctx).await["lander"]["figures"], expected, "{key}");
        }
        for (i, bad) in [json!(low - 1), json!(high + 1), json!("1"), json!(true)]
            .into_iter()
            .enumerate()
        {
            let m = set(&format!("{field}-bad-{i}"), &key, bad);
            let reply = Rules.request(&ctx, &m).await;
            assert_eq!(reply.state, State::Refused, "{key}");
            let why = format!("{key} takes an integer from {low} to {high}");
            let reason = reply.reason.unwrap();
            assert!(reason.contains(&why), "{key}: {reason}");
        }
        assert_eq!(current(&ctx).await["lander"]["figures"], expected, "{key}");
    }

    for (id, value) in [("unknown", json!(1)), ("unknown-clear", Value::Null)] {
        let m = set(id, "lander.figures.red_build", value);
        let reply = Rules.request(&ctx, &m).await;
        assert_eq!(reply.state, State::Refused);
        let reason = reply.reason.unwrap();
        assert!(
            reason.contains("unknown field in lander.figures: red_build"),
            "{reason}"
        );
    }
    refuse(&ctx, &set("whole", "lander.figures", json!({}))).await;
    refuse(&ctx, &controller(set("controller", red, json!(3)))).await;
    ok(&ctx, &tapped(set("tapped", red, json!(3)))).await;
    expected["red_builds"] = json!(3);

    for field in fields.keys() {
        let key = format!("lander.figures.{field}");
        ok(&ctx, &set(&format!("{field}-clear"), &key, Value::Null)).await;
        expected.as_object_mut().unwrap().remove(field);
        assert_eq!(current(&ctx).await["lander"]["figures"], expected, "{key}");
    }
    assert_eq!(current(&ctx).await["lander"]["batch"], json!({"demo":5}));
}

#[tokio::test]
async fn the_command_that_the_lander_prints_for_a_held_train_sets_the_figure() {
    let held: Value = serde_json::from_str(include_str!(
        "../../../../contracts/lander/doc.lander.held.v1.examples/ok/hold.json"
    ))
    .unwrap();
    let printed = held["command"].as_str().unwrap();
    let args: Vec<_> = printed.split(' ').map(String::from).collect();
    let (program, args) = args.split_first().unwrap();
    assert_eq!(program, "hgl-ai");

    let (bus, ctx) = fixture();
    bus.only("req.rules.set", &["operator"]);
    let service = start(Arc::new(bus.connect("rules"))).await.unwrap();
    let done = command::run(&bus.connect("operator"), args, None)
        .await
        .unwrap();
    assert_eq!(done.value["state"], "changed");
    let enough = held["spent"].as_u64().unwrap() + held["next"].as_u64().unwrap();
    assert_eq!(
        current(&ctx).await["lander"],
        json!({"figures":{"red_builds":enough}})
    );
    service.stop().await.unwrap();
}

#[tokio::test]
async fn a_stored_group_conflict_of_no_repository_is_not_published_again() {
    let bad: Value = serde_json::from_str(include_str!(
        "../../../../contracts/rules/doc.rules.v2.examples/reader-bad/lander-group-conflict-invalid-repo.json"
    ))
    .unwrap();
    let why = "invalid repository in lander.group_conflict";

    // An edit beside it, and a revert to it.
    let (_, ctx) = fixture();
    let stored = ctx.hub.doc_create(RULES, bad.clone()).await.unwrap();
    for m in [
        set("beside", "tasks_in_hand", json!(2)),
        revert("back", &json!(stored)),
    ] {
        let reply = Rules.request(&ctx, &m).await;
        assert_eq!(reply.state, State::Refused);
        assert!(reply.reason.unwrap().contains(why));
        assert_eq!(current(&ctx).await, bad);
    }

    // Startup restores the last archived revision where the document is gone.
    let (_, ctx) = fixture();
    let archive = json!({"document":bad,"event":{
        "revision":1,"request":"old","by":"op","reason":"adjust","keys":["lander"],
        "verb":"set","stamp":"20261218T000000Z"
    }});
    let key = crate::runbook::revision_key(1);
    ctx.hub.doc_create(&key, archive).await.unwrap();
    let err = store::apply(ctx.hub.as_ref(), store::Input::Initialize)
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains(why), "{err:#}");
    assert!(ctx.hub.doc_get(RULES).await.unwrap().is_none());
}

#[tokio::test]
async fn default_document_has_no_flow_and_show_reports_active_omissions() {
    let (bus, ctx) = fixture();
    store::apply(ctx.hub.as_ref(), store::Input::Initialize)
        .await
        .unwrap();
    let show = ["rules", "show", "flow"].map(String::from);
    let empty = command::run(ctx.hub.as_ref(), &show, None).await.unwrap();
    assert_eq!(empty.value["flow"], json!([]));
    assert!(empty.value.get("warnings").is_none());
    assert!(current(&ctx).await.get("flow").is_none());
    assert!(current(&ctx).await.get("lander").is_none());

    let policy = set(
        "policy",
        "flow",
        json!([
            {"id":"broad","when":{"repo":["hgl-*"]},"steps":{"land":{"needs":["tested"]}}},
            {"id":"narrow","when":{"repo":["hgl-compiler*"]},"steps":{}}
        ]),
    );
    let (reply, _) = checked(&bus, &ctx, &policy, nothing_affected()).await;
    assert_eq!(reply.state, State::Done, "{reply:?}");
    let active = reply.value.unwrap();
    let shown = command::run(ctx.hub.as_ref(), &show, None).await.unwrap();
    assert_eq!(shown.value["flow"], current(&ctx).await["flow"]);
    assert_eq!(shown.value["warnings"], active["warnings"]);
    assert_eq!(active["warnings"].as_array().unwrap().len(), 7);
    assert!(shown.text.contains("narrow is never reached"));
    assert!(shown.text.contains("no-hold"));
    assert!(!shown.text.contains("omits tested"));
    let unrelated = ok(&ctx, &set("unrelated", "tasks_in_hand", json!(3))).await;
    assert_eq!(unrelated["warnings"], active["warnings"]);

    ok(&ctx, &set("clear", "flow", Value::Null)).await;
    let cleared = command::run(ctx.hub.as_ref(), &show, None).await.unwrap();
    assert_eq!(cleared.value["flow"], empty.value["flow"]);
    assert!(cleared.value.get("warnings").is_none());
}

#[tokio::test]
async fn a_repository_outside_the_configured_flow_keeps_the_default_proofs() {
    let (bus, ctx) = fixture();
    let policy = set(
        "policy",
        "flow",
        json!([{
            "id":"compiler",
            "when":{"repo":["hgl-compiler*"]},
            "steps":{"ready":{"needs":[]},"join":{"needs":[]},"land":{"needs":[]}}
        }]),
    );
    let (reply, _) = checked(&bus, &ctx, &policy, nothing_affected()).await;
    assert_eq!(reply.state, State::Done, "{reply:?}");

    // This unit writes the policy. Exercise the contract's selection and
    // fallback against what a consumer reads from the stored document.
    let doc = current(&ctx).await;
    let needs = |repo: &str, step: &str| {
        let chosen = doc["flow"].as_array().unwrap().iter().find(|row| {
            let patterns: Vec<_> = row["when"]["repo"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
            crate::glob::covers(&patterns, repo, &mut crate::glob::Budget::new(1_000_000))
                == Some(true)
        });
        chosen
            .and_then(|row| row["steps"][step].get("needs"))
            .cloned()
            .unwrap_or_else(|| json!(crate::flow::proofs(step).unwrap().collect::<Vec<_>>()))
    };
    let baseline: Value = serde_json::from_str(include_str!(
        "../../../../contracts/rules/doc.rules.v2.examples/ok/flow-as-today.json"
    ))
    .unwrap();
    for step in ["ready", "join", "land"] {
        assert_eq!(needs("hgl-compiler-next", step), json!([]));
        assert_eq!(
            needs("hgl-ai", step),
            baseline["flow"][0]["steps"][step]["needs"]
        );
    }
}

#[tokio::test]
async fn landing_faults_and_other_warnings_fit_one_answer_together() {
    let (bus, ctx) = fixture();
    let accounts: Vec<_> = (0..10).map(|i| format!("a{i}")).collect();
    let mut old = json!({"accounts":{},"models":{},"rules":{"max_warnings":1_000_000}});
    for account in &accounts {
        old["accounts"][account] = json!({"host":"host-a","runtime":"claude","user":account});
    }
    let models: Vec<_> = (0..600).map(|i| format!("m{i:0>90}")).collect();
    for model in &models {
        old["models"][model] = json!({"family":"gpt"});
    }
    let offers: Vec<_> = models
        .iter()
        .map(|model| json!({"model":model,"accounts":accounts}))
        .collect();
    let mut wider = old.clone();
    wider["mix"] = json!([{"role":"impl","class":"complex","models":offers}]);
    wider["flow"] = wide();
    let h = ctx.hub.as_ref();
    let first = h.doc_create(RULES, wider).await.unwrap();
    h.doc_update(RULES, old, first).await.unwrap();

    let mut row = result("hgl-a", "existing", "");
    row["existing"] = json!(vec!["x".repeat(100); 5_000]);
    let found = Reply::value(json!({"scope":["hgl-a"],"repositories":[row]}));
    let m = revert("back", &json!(first));
    let (reply, _) = checked(&bus, &ctx, &m, found).await;
    assert_eq!(reply.state, State::Done, "{:?}", reply.reason);
    let value = reply.value.clone().unwrap();
    let (landing, other): (Vec<_>, Vec<_>) = value["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .partition(|line| line.as_str().unwrap().contains("landing"));
    assert!(json!(other).to_string().len() > 800 * 1024);
    assert!(landing.len() > 100, "{}", landing.len());
    let receipt = h.doc_get(&store::receipt("back")).await.unwrap().unwrap();
    for sent in [reply.body("back"), receipt.value] {
        // Room for the envelope of the reply.
        let size = sent.to_string().len() + 8 * 1024;
        assert!(size <= hub::nats::MAX_MESSAGE_BYTES, "{size}");
    }
}

#[tokio::test]
async fn review_wait_is_set_cleared_and_reverted_per_repository() {
    let (_, ctx) = fixture();
    let key = "lander.review_wait.demo";
    ok(&ctx, &set("base", "tasks_in_hand", json!(2))).await;
    let absent = ok(&ctx, &set("absent", key, Value::Null)).await;
    assert_eq!(absent["state"], "unchanged");
    assert!(current(&ctx).await.get("lander").is_none());

    let first = ok(&ctx, &set("first", key, json!(15))).await;
    let other = set("other", "lander.review_wait.a.b", json!(0));
    ok(&ctx, &tapped(other)).await;
    assert_eq!(
        current(&ctx).await["lander"],
        json!({"review_wait":{"demo":15,"a.b":0}})
    );

    for (i, value) in [json!(-1), json!(1.5), json!("1"), json!(true)]
        .into_iter()
        .enumerate()
    {
        let reply = Rules
            .request(&ctx, &set(&format!("bad-{i}"), key, value))
            .await;
        assert_eq!(reply.state, State::Refused);
        assert!(
            reply
                .reason
                .unwrap()
                .contains("review_wait takes non-negative integer minutes")
        );
    }
    refuse(&ctx, &set("bad-repo", "lander.review_wait.a=b", json!(1))).await;
    refuse(&ctx, &controller(set("controller", key, json!(20)))).await;
    let untapped = message(
        "owner",
        "untapped",
        json!({"key":key,"value":20,"by":"owner","reason":"adjust"}),
    );
    refuse(&ctx, &untapped).await;

    let replacement = json!({"batch":{"demo":5},"review_wait":{"demo":30}});
    ok(&ctx, &set("replace", "lander", replacement.clone())).await;
    assert_eq!(current(&ctx).await["lander"], replacement);
    refuse(
        &ctx,
        &set("bad-section", "lander", json!({"review_wait":{"a=b":1}})),
    )
    .await;
    ok(&ctx, &set("clear", key, Value::Null)).await;
    assert_eq!(
        current(&ctx).await["lander"],
        json!({"batch":{"demo":5},"review_wait":{}})
    );

    ok(&ctx, &tapped(revert("undo", &first["revision"]))).await;
    assert_eq!(
        current(&ctx).await["lander"],
        json!({"review_wait":{"demo":15}})
    );
}

#[tokio::test]
async fn whole_lander_writes_check_fields_and_train_settings() {
    let (_, ctx) = fixture();
    refuse(
        &ctx,
        &set(
            "train",
            "lander",
            json!({"train_repositories":{"demo":false}}),
        ),
    )
    .await;

    let (_, ctx) = fixture();
    let guarded = json!({"lander":{
        "train_repositories":{"demo":true},
        "compile_ahead":{"demo":{
            "at_once":1,"length":1,"keep_seconds":60,"timeout_seconds":60,"checks":true
        }},
        "group_proof":{"demo":"full"},
        "review_wait":{"demo":15}
    }});
    ctx.hub.doc_create(RULES, guarded.clone()).await.unwrap();
    assert_eq!(current(&ctx).await["lander"], guarded["lander"]);

    let typo = set("typo", "lander", json!({"review_wiat":{"demo":30}}));
    let reply = Rules.request(&ctx, &typo).await;
    assert_eq!(reply.state, State::Refused);
    assert!(reply.reason.unwrap().contains("review_wiat"));
    for (id, value) in [
        ("omit", json!({"review_wait":{"demo":30}})),
        ("drop", Value::Null),
    ] {
        refuse(&ctx, &set(id, "lander", value)).await;
    }
    let mut unknown = guarded["lander"].clone();
    unknown["compile_ahead"]["demo"]["unknown"] = json!(true);
    refuse(&ctx, &set("unknown", "lander", unknown)).await;
    assert_eq!(current(&ctx).await["lander"], guarded["lander"]);

    let mut changed = guarded["lander"].clone();
    changed["review_wait"]["demo"] = json!(30);
    ok(&ctx, &set("valid", "lander", changed.clone())).await;
    assert_eq!(current(&ctx).await["lander"], changed);
}

#[test]
fn a_revert_cannot_change_settings_that_need_a_lander_answer() {
    let old = json!({"lander":{
        "train_repositories":{"demo":true},
        "compile_ahead":{"demo":{
            "at_once":1,"length":1,"keep_seconds":60,"timeout_seconds":60,"checks":true
        }},
        "group_proof":{"demo":"full"},
        "review_wait":{"demo":15}
    }});
    for field in ["train_repositories", "compile_ahead", "group_proof"] {
        let mut restored = old.clone();
        restored["lander"].as_object_mut().unwrap().remove(field);
        let err = edit::plan(&old, &revert("undo", &json!(1)), Some(restored)).unwrap_err();
        assert!(err.to_string().contains("active lander"), "{field}: {err}");
    }
}

#[tokio::test]
async fn compile_ahead_can_be_stopped_without_the_lander() {
    let entry = json!({
        "at_once":1,"length":1,"keep_seconds":60,"timeout_seconds":60,"checks":true
    });
    let other_entry = json!({
        "at_once":2,"length":4,"keep_seconds":120,"timeout_seconds":300,"checks":false
    });

    // Clearing what was never set adds no section. Setting explicit "off" from an empty
    // section works without the lander, for operator and tapped owner alone.
    let (_, ctx) = fixture();
    let key = "lander.compile_ahead.demo";
    let base = ok(&ctx, &set("base", "tasks_in_hand", json!(2))).await;
    let absent = ok(&ctx, &set("absent", key, Value::Null)).await;
    assert_eq!(absent["state"], "unchanged");
    assert!(current(&ctx).await.get("lander").is_none());

    refuse(&ctx, &controller(set("controller", key, json!("off")))).await;
    let untapped = message(
        "owner",
        "untapped",
        json!({"key":key,"value":"off","by":"owner","reason":"stop"}),
    );
    refuse(&ctx, &untapped).await;

    ok(&ctx, &set("stop-demo", key, json!("off"))).await;
    assert_eq!(
        current(&ctx).await["lander"]["compile_ahead"]["demo"],
        "off"
    );
    ok(
        &ctx,
        &tapped(set("stop-dotted", "lander.compile_ahead.a.b", json!("off"))),
    )
    .await;
    assert_eq!(
        current(&ctx).await["lander"]["compile_ahead"],
        json!({"demo":"off","a.b":"off"})
    );

    // Removing explicit "off" exposes the service default, so it needs the lander.
    for m in [
        set("clear-off", key, Value::Null),
        revert("revert-to-empty", &base["revision"]),
    ] {
        let reply = Rules.request(&ctx, &m).await;
        assert_eq!(reply.state, State::Refused);
        let reason = reply.reason.unwrap();
        assert!(reason.contains("active lander"), "{reason}");
    }
    // Setting an enabled entry needs the lander; malformed values and bad keys are refused.
    let mut extra = entry.clone();
    extra["extra"] = json!(true);
    for (id, k, value, why) in [
        ("enable", key, entry.clone(), "active lander"),
        ("extra", key, extra, "unknown field"),
        ("partial", key, json!({"at_once":2}), "compile_ahead"),
        ("invalid", key, json!("on"), "compile_ahead"),
        (
            "bad-repo",
            "lander.compile_ahead.a=b",
            json!("off"),
            "invalid repository in lander.compile_ahead",
        ),
        (
            "whole-map",
            "lander.compile_ahead",
            json!({"demo":"off"}),
            "use lander.batch.REPO",
        ),
    ] {
        let reply = Rules.request(&ctx, &set(id, k, value)).await;
        assert_eq!(reply.state, State::Refused, "{id}");
        let reason = reply.reason.unwrap();
        assert!(reason.contains(why), "{id}: {reason}");
    }

    // Reverting only demo's compile_ahead from enabled to explicit "off" succeeds with no
    // lander running, keeping other guarded entries intact.
    let (_, ctx) = fixture();
    let h = ctx.hub.as_ref();
    let rev_off_doc = json!({"lander":{
        "train_repositories":{"demo":true,"other":true},
        "compile_ahead":{"demo":"off","other":other_entry},
        "group_proof":{"demo":"full"}
    }});
    let rev_on_doc = json!({"lander":{
        "train_repositories":{"demo":true,"other":true},
        "compile_ahead":{"demo":entry,"other":other_entry},
        "group_proof":{"demo":"full"}
    }});
    let rev_off = h.doc_create(RULES, rev_off_doc.clone()).await.unwrap();
    let rev_on = h
        .doc_update(RULES, rev_on_doc.clone(), rev_off)
        .await
        .unwrap();
    ok(&ctx, &revert("revert-off", &json!(rev_off))).await;
    assert_eq!(current(&ctx).await, rev_off_doc);

    // Reverting back to enabled is still refused without the lander.
    let reply = Rules
        .request(&ctx, &revert("revert-on", &json!(rev_on)))
        .await;
    assert_eq!(reply.state, State::Refused);
    assert!(reply.reason.unwrap().contains("active lander"));

    // Stopping via individual key and whole-section replacement from an enabled entry both work.
    let (_, ctx) = fixture();
    ctx.hub.doc_create(RULES, rev_on_doc.clone()).await.unwrap();
    ok(&ctx, &set("key-stop", key, json!("off"))).await;
    assert_eq!(current(&ctx).await, rev_off_doc);

    let (_, ctx) = fixture();
    ctx.hub.doc_create(RULES, rev_on_doc.clone()).await.unwrap();
    ok(
        &ctx,
        &set("section-stop", "lander", rev_off_doc["lander"].clone()),
    )
    .await;
    assert_eq!(current(&ctx).await, rev_off_doc);

    // Stopping compile_ahead stays writable even over a stored train/group_proof fault.
    let (_, ctx) = fixture();
    let broken = json!({"lander":{
        "train_repositories":{"demo":false},
        "compile_ahead":{"demo":entry},
        "group_proof":{"demo":"compile"}
    }});
    ctx.hub.doc_create(RULES, broken).await.unwrap();
    ok(&ctx, &set("stop-during-fault", key, json!("off"))).await;
    assert_eq!(
        current(&ctx).await["lander"]["compile_ahead"]["demo"],
        "off"
    );

    // Mixed edits remain refused: dropping another repo or changing train_repositories/group_proof.
    let (_, ctx) = fixture();
    ctx.hub.doc_create(RULES, rev_on_doc.clone()).await.unwrap();
    for (id, value) in [
        (
            "drop-other",
            json!({
                "train_repositories":{"demo":true,"other":true},
                "compile_ahead":{"demo":"off"},
                "group_proof":{"demo":"full"}
            }),
        ),
        (
            "mix-train",
            json!({
                "train_repositories":{"demo":false,"other":true},
                "compile_ahead":{"demo":"off","other":other_entry},
                "group_proof":{"demo":"full"}
            }),
        ),
        (
            "mix-proof",
            json!({
                "train_repositories":{"demo":true,"other":true},
                "compile_ahead":{"demo":"off","other":other_entry},
                "group_proof":{"demo":"compile"}
            }),
        ),
    ] {
        let reply = Rules.request(&ctx, &set(id, "lander", value)).await;
        assert_eq!(reply.state, State::Refused, "{id}");
        assert!(reply.reason.unwrap().contains("active lander"), "{id}");
    }

    // A revert that stops compile_ahead AND widens flow still asks the active lander.
    let (bus, ctx) = fixture();
    let h = ctx.hub.as_ref();
    let mut wider_off = rev_off_doc;
    wider_off["flow"] = wide();
    let rev_wider = h.doc_create(RULES, wider_off).await.unwrap();
    h.doc_update(RULES, rev_on_doc, rev_wider).await.unwrap();
    let conflict = Reply::value(json!({
        "scope":["demo","hgl-a"],
        "repositories":[
            result("demo", "resolved", "stopped"),
            result("hgl-a", "introduced", "conflict")
        ]
    }));
    let (refused, _) = checked(
        &bus,
        &ctx,
        &revert("mixed-flow", &json!(rev_wider)),
        conflict,
    )
    .await;
    assert_eq!(refused.state, State::Refused);
    assert!(refused.reason.unwrap().contains("for hgl-a: conflict"));
}
