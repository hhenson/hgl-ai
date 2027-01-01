//! One protected push for two PRs. Stop at the same Git barriers as for v1.
use super::*;

const LAST: &str = "refs/heads/last";

fn merge(r: &Repo<'_>, tree: &str, base: &str, head: &str, pr: u64) -> String {
    let subject = format!("Batch: merge #{pr} at {head}");
    r.ok(r
        .git("lander")
        .args(["commit-tree", tree, "-p", base, "-p", head, "-m", &subject]))
}

/// PR 1 may come from a fork. PR 2 is always local and adds one file.
async fn train<'a>(forge: &'a Forge, name: &str, fork: bool) -> (Repo<'a>, Value) {
    let mut r = Repo::new(forge, name, fork).await;
    let body = add_last(&mut r).await;
    (r, body)
}

async fn add_last(r: &mut Repo<'_>) -> Value {
    write(&r.work().join("file"), "second\n", 0o600);
    r.ok(r.git("writer").args(["add", "file"]));
    let tree = r.ok(r.git("writer").arg("write-tree"));
    let head = r.ok(r
        .git("writer")
        .args(["commit-tree", &tree, "-p", &r.base, "-m", "second"]));
    let pr = r.open_pull("owner", LAST, &head, "second").await;
    assert_eq!(pr["number"], 2);
    let first = r.land().await;
    let evidence = first.evidence.unwrap();
    let second = r.probe_for(2, Some("")).source.unwrap();
    assert_eq!(second.head, head);
    let first_tree = r.ok(r
        .git("lander")
        .args(["rev-parse", &format!("{}^{{tree}}", r.head)]));
    let prefix = merge(r, &first_tree, &r.base, &r.head, 1);
    r.merge = merge(r, &tree, &prefix, &head, 2);
    let mut hub = evidence.hub;
    hub.retain(|b| b.stream != "EVT");
    for subject in ["evt.roles.receipt", "evt.builder.built"] {
        hub.push(now(&r.forge.hub, "EVT", subject).await);
    }
    json!({
        "v":2, "receiver":r.receiver, "nonce":hgl_ai_kit::hub::new_id(),
        "land":{"by":"rules", "base":r.base, "tip":r.merge, "tree":tree,
            "members":[
                {"pr":1, "head":r.head, "merge":prefix, "issues":[],
                 "visit":first.visit, "facts":evidence.facts},
                {"pr":2, "head":head, "merge":r.merge, "issues":[],
                 "visit":second.visit, "facts":second.facts}
            ],
            "evidence":{"settings":evidence.settings, "hub":hub}
        }
    })
}

fn message(body: &Value) -> String {
    format!("lander mark\n\n{body}\n")
}

fn mark(r: &Repo<'_>, body: &Value) -> String {
    r.mark_message(&r.mark, &message(body))
}

fn refused(r: &Repo<'_>, body: &Value, why: &str) {
    let out = r.output(&mut r.landing(&mark(r, body)));
    assert!(
        !out.status.success() && text(&out).contains(why),
        "{why}: {}",
        text(&out)
    );
    r.assert_unmoved(why);
}

#[tokio::test]
async fn the_first_train_mark_must_be_a_commit_even_with_the_right_message() {
    let forge = Forge::start().await;
    let mut r = Repo::unmarked(&forge, "rootmark", false).await;
    let body = add_last(&mut r).await;
    write(&r.work().join("message"), &message(&body), 0o600);
    let blob = r.ok(r.git("lander").args(["hash-object", "-w", "message"]));
    let out = r.output(&mut r.landing(&blob));
    assert!(
        !out.status.success() && text(&out).contains("expected a commit object"),
        "{}",
        text(&out)
    );
    r.assert_unmoved("blob as first mark");
    let root = mark(&r, &body);
    r.ok(&mut r.landing(&root));
    r.assert_landed(&root);
}

#[tokio::test]
async fn only_the_exact_chain_and_clean_gated_tree_can_land() {
    let forge = Forge::start().await;
    let (mut r, good) = train(&forge, "proof", false).await;
    let land = &good["land"];
    let first = land["members"][0]["merge"].as_str().unwrap();
    let last = land["members"][1]["head"].as_str().unwrap();
    let tree = land["tree"].as_str().unwrap();
    let empty = r.ok(r
        .git("lander")
        .args(["rev-parse", &format!("{first}^{{tree}}")]));
    let mut wrong = good.clone();
    wrong["land"]["tree"] = json!(empty);
    refused(&r, &wrong, "differs from the gated tree");
    let mut missing = good.clone();
    missing["land"]["evidence"]["hub"]
        .as_array_mut()
        .unwrap()
        .retain(|b| b["subject"] != "evt.roles.receipt");
    refused(&r, &missing, "no receipt events");
    r.merge = first.into();
    refused(&r, &good, "move to the train tip");
    let injected = merge(&r, tree, &r.base, &r.head, 1);
    r.merge = merge(&r, tree, &injected, last, 2);
    let mut altered = good.clone();
    altered["land"]["tip"] = json!(r.merge);
    altered["land"]["members"][0]["merge"] = json!(injected);
    altered["land"]["members"][1]["merge"] = json!(r.merge);
    refused(&r, &altered, "not the clean merge tree");
    for (tip, why) in [
        (merge(&r, tree, last, first, 2), "wrong merge parents"),
        (merge(&r, tree, first, last, 3), "wrong merge subject"),
        (
            merge(&r, &empty, first, last, 2),
            "not the clean merge tree",
        ),
    ] {
        r.merge = tip;
        let mut bad = good.clone();
        bad["land"]["tip"] = json!(r.merge);
        bad["land"]["members"][1]["merge"] = json!(r.merge);
        refused(&r, &bad, why);
    }
}

#[tokio::test]
async fn a_later_receipt_bound_cannot_hide_a_change_since_the_first_read() {
    let forge = Forge::start().await;
    let (r, mut body) = train(&forge, "earlier", false).await;
    let subject = "evt.roles.receipt";
    event(&forge.hub, "bridge.host-a", subject).await;
    let later = now(&forge.hub, "EVT", subject).await;
    body["land"]["evidence"]["hub"]
        .as_array_mut()
        .unwrap()
        .push(json!(later));
    refused(&r, &body, "evt.roles.receipt at");
}

#[tokio::test]
async fn a_last_member_change_after_pre_receive_refuses_the_whole_train() {
    let forge = Forge::start().await;
    for case in ["moved", "returned", "review", "receipt"] {
        let (r, mut body) = train(&forge, case, false).await;
        let head = r.at(LAST);
        let reviews = format!("repos/owner/{case}/pulls/2/reviews");
        let mut dismiss = String::new();
        if case == "review" {
            let review = forge
                .api(
                    "owner",
                    "POST",
                    &reviews,
                    json!({"event":"APPROVED","commit_id":head,"body":"approved"}),
                )
                .await;
            dismiss = format!("{reviews}/{}/dismissals", review["id"]);
            let source = r.probe_for(2, Some("")).source.unwrap();
            body["land"]["members"][1]["facts"] = json!(source.facts);
        }
        r.arm("before");
        let mut push = r.spawn("train", &mut r.landing(&mark(&r, &body)));
        r.reached("before", &mut push);
        let why = match case {
            "review" => {
                forge
                    .api("owner", "POST", &dismiss, json!({"message":"withdrawn"}))
                    .await;
                "changed on the forge"
            }
            "receipt" => {
                event(&forge.hub, "bridge.host-a", "evt.roles.receipt").await;
                "evt.roles.receipt at"
            }
            _ => {
                let move_to = |to: &str, from: &str| {
                    let out = r.local(
                        "owner",
                        &[
                            "-c",
                            "core.logAllRefUpdates=true",
                            "update-ref",
                            LAST,
                            to,
                            from,
                        ],
                    );
                    assert!(out.status.success(), "{}", text(&out));
                };
                move_to(&r.base, &head);
                if case == "returned" {
                    move_to(&head, &r.base);
                    assert_eq!(r.at(LAST), head);
                    "since the attempt's visit"
                } else {
                    "the head moved"
                }
            }
        };
        r.open("before", &push);
        let out = r.wait_output("train refused", push);
        assert!(
            !out.status.success() && r.refusals().contains(why),
            "{case}: {} {}",
            text(&out),
            r.refusals()
        );
        r.assert_unmoved(case);
        assert!(!r.bare("owner").join(format!("{TASK}.lock")).exists());
    }
}

fn assert_locked(r: &Repo<'_>) {
    r.assert_unmoved("prepared");
    for (owner, branch) in [(r.source.as_str(), TASK), ("owner", LAST)] {
        let out = r.local(owner, &["update-ref", branch, &r.base]);
        assert!(
            !out.status.success() && text(&out).contains("lock"),
            "{branch}: {}",
            text(&out)
        );
    }
    let out = r.output(
        Command::new("sqlite3")
            .arg(r.forge.path("forge.db"))
            .arg("BEGIN IMMEDIATE;"),
    );
    assert!(text(&out).contains("locked"), "{}", text(&out));
}

#[tokio::test]
async fn a_train_holds_both_repositories_until_main_and_mark_commit() {
    let forge = Forge::start().await;
    let (r, body) = train(&forge, "together", true).await;
    event(&forge.hub, "receiver", REPORT).await;
    let mark = mark(&r, &body);
    r.arm("held");
    let mut push = r.spawn("train", &mut r.landing(&mark));
    r.reached("held", &mut push);
    assert_locked(&r);
    r.open("held", &push);
    let out = r.wait_output("train committed", push);
    assert!(out.status.success(), "{}", text(&out));
    r.assert_landed(&mark);
    assert!(!r.reports().contains("locks were lost"));
}

#[tokio::test]
async fn a_train_stopped_under_both_source_locks_commits_neither_ref() {
    let forge = Forge::start().await;
    let (r, body) = train(&forge, "stopped", false).await;
    let mark = mark(&r, &body);
    r.kill_held_push(&mark, assert_locked);
    for branch in [TASK, LAST] {
        assert!(!r.bare("owner").join(format!("{branch}.lock")).exists());
    }
    let reports = r.reports();
    for pr in [1, 2] {
        assert!(
            reports.contains(&format!("lands pull request {pr} at")),
            "{reports}"
        );
    }
    r.assert_unrecorded(&mark);
}

#[tokio::test]
async fn a_ready_after_the_train_compares_both_versions_of_the_change() {
    let forge = Forge::start().await;
    let r = Repo::unmarked(&forge, "cross", false).await;
    let main = r.commit("owner", &[&r.base]);

    write(&r.work().join("landed"), "version one\n", 0o600);
    r.ok(r.git("writer").args(["add", "landed"]));
    let first_tree = r.ok(r.git("writer").arg("write-tree"));
    let first = r.ok(r.git("writer").args([
        "commit-tree",
        &first_tree,
        "-p",
        &r.base,
        "-m",
        "version one",
    ]));
    let author_merge = merge(&r, &first_tree, &first, &main, 1);
    let train_tip = merge(&r, &first_tree, &main, &first, 1);

    write(&r.work().join("later"), "version two\n", 0o600);
    r.ok(r.git("writer").args(["add", "later"]));
    let second_tree = r.ok(r.git("writer").arg("write-tree"));
    let second = r.ok(r.git("writer").args([
        "commit-tree",
        &second_tree,
        "-p",
        &author_merge,
        "-m",
        "version two",
    ]));
    let bases = r.ok(r
        .git("writer")
        .args(["merge-base", "--all", &train_tip, &second]));
    let mut expected = [main.as_str(), first.as_str()];
    expected.sort_unstable();
    let mut actual: Vec<_> = bases.lines().collect();
    actual.sort_unstable();
    assert_eq!(actual, expected);

    r.ok(&mut r.push_many(
        "writer",
        "owner",
        &[
            &format!("{train_tip}:refs/heads/train"),
            &format!("{second}:refs/heads/version-two"),
        ],
    ));
    let token = forge
        .tokens
        .iter()
        .find(|t| t.0 == "owner")
        .unwrap()
        .1
        .clone();
    let files = hgl_ai_forge::integration_compare_files(
        format!("http://{}/api/v1", forge.at),
        "owner",
        &r.name,
        token,
        &train_tip,
        &second,
    )
    .await
    .unwrap();
    assert_eq!(files, ["landed", "later"]);
}

async fn scoped_repo<'a>(forge: &'a Forge, name: &str) -> Repo<'a> {
    let tests = format!("repo='{name}'\nunit='repository'\n[[step]]\nname='unit'\nrun='true'\n");
    Repo::initial(forge, name, false, Some(&tests))
        .await
        .marked()
}

/// The attempt for PR 1 alone, which the gate proved on its staged merge.
async fn group_of_one(r: &mut Repo<'_>, tree: &str) -> Value {
    r.merge = merge(r, tree, &r.base, &r.head, 1);
    let land = r.land().await;
    let evidence = land.evidence.unwrap();
    json!({
        "v":9, "receiver":r.receiver, "nonce":hgl_ai_kit::hub::new_id(),
        "land":{"by":"rules", "base":r.base, "tip":r.merge, "tree":tree,
            "members":[{"pr":1, "head":r.head, "merge":r.merge, "issues":[],
                "visit":land.visit, "facts":evidence.facts}],
            "evidence":{"settings":evidence.settings, "hub":evidence.hub}
        }
    })
}

/// Stop after pre-receive, then put 200 turns inside the final check, and after
/// each a label on an issue. One case puts the hold label on a member instead,
/// and one writes the rules again. The cases that begin with `one` have a single
/// member and the mark for that.
#[tokio::test]
async fn only_unrelated_events_let_both_refs_advance() {
    let forge = Forge::start().await;
    let hub = &forge.hub;
    let bridge = hub
        .connect("bridge.host-a", Arc::new(UtcClock))
        .await
        .unwrap();
    let labels = hub.connect("forge", Arc::new(UtcClock)).await.unwrap();
    let rules = hub.connect("rules", Arc::new(UtcClock)).await.unwrap();
    for (index, case) in [
        "unrelated",
        "withdraw",
        "unreadable",
        "legacy",
        "held",
        "ruled",
        "one",
        "onewithdraw",
        "oneheld",
        "oneunreadable",
        "onecompile",
    ]
    .into_iter()
    .enumerate()
    {
        let settings = format!(
            "[landing]\noverriders=['operator']\n[github.gate.{case}.units.repository]\nverdicts=['linux-x86_64']\n"
        );
        write(&forge.path("landing.toml"), &settings, 0o600);
        let mut r = scoped_repo(&forge, case).await;
        // Each member must independently change a covered path.
        write(&r.work().join("first"), "one\n", 0o600);
        r.ok(r.git("writer").args(["add", "first"]));
        let tree = r.ok(r.git("writer").arg("write-tree"));
        r.head = r.ok(r
            .git("writer")
            .args(["commit-tree", &tree, "-p", &r.head, "-m", "first"]));
        r.ok(r.push("writer", "owner", &format!("{}:{TASK}", r.head)));
        r.ok(&mut Forge::command(
            r.forge.dir.path(),
            &["manager", "flush-queues"],
        ));
        let one = case.starts_with("one");
        if case == "onecompile" {
            let old = rules.doc_get(RULES).await.unwrap().unwrap();
            let mut value = old.value;
            value["lander"] = json!({"group_proof":{case:"compile"}});
            rules.doc_update(RULES, value, old.revision).await.unwrap();
        }
        let mut body = if one {
            group_of_one(&mut r, &tree).await
        } else {
            add_last(&mut r).await
        };
        let member = if one { 7 } else { 13 };
        let land = &mut body["land"];
        land["repo"] = json!(case);
        land["members"][0]["issue"] = json!(7);
        if !one {
            land["members"][1]["issue"] = json!(13);
        }
        let docs = scoped_documents(hub, land, index, None).await;
        let bounds = land["evidence"]["hub"].as_array_mut().unwrap();
        bounds.retain(|b| b["stream"] != "EVT" && b["stream"] != "KV_doc_builder");
        bounds.extend(docs);
        for subject in hgl_ai_forge::receiver::hub::scoped_events() {
            bounds.push(json!(now(hub, "EVT", subject).await));
        }
        if case != "legacy" {
            land["mode"] = json!("repository");
            body["v"] = json!(if one { 9 } else { 7 });
        }
        if one {
            refused(&r, &body, "repository train admission is not enabled");
            r.set(&format!("repository_train_repositories=['{case}']"));
        }
        if case == "onecompile" {
            refused(&r, &body, "lander.group_proof");
            continue;
        }
        if matches!(case, "unrelated" | "one") {
            let mut wrong = body.clone();
            wrong["land"]["members"][0]["issue"] = json!(99);
            refused(&r, &wrong, "risk task disagrees");
        }
        let next = mark(&r, &body);
        r.arm("before");
        let mut push = r.spawn("push", &mut r.landing(&next));
        r.reached("before", &mut push);
        let mut blocking = None;
        for n in 0..200 {
            if n == 89 && case.ends_with("unreadable") {
                hub.admin()
                    .publish("evt.bridge.turn", "broken".into())
                    .await
                    .unwrap()
                    .await
                    .unwrap();
                continue;
            }
            if n == 89 && case == "ruled" {
                let old = rules.doc_get(RULES).await.unwrap().unwrap();
                let new = rules
                    .doc_update(RULES, old.value, old.revision)
                    .await
                    .unwrap();
                blocking = Some(new.0);
            }
            let withdraw = n == 89 && case.ends_with("withdraw");
            let issue = if withdraw { member } else { 100 + n };
            let turn = json!({
                "id":format!("20261228T120000Z-host-a-review-{n}"), "host":"host-a",
                "seat":{"kind":"worker","repo":case.to_ascii_uppercase(),"issue":issue,"role":"review"},
                "task":{"repo":case,"issue":issue},"role":"reviewer","phase":"ended",
                "started_at":"20261228T120000Z","ended_at":"20261228T120001Z","duration_ms":1000,
                "notes":[{"id":"review"}],"family":"gpt","can_write":false,"outcome":"clean",
                "summary":if withdraw {"I withdraw approval"} else {"Reviewed"}
            });
            let sent = bridge
                .publish(Draft::new("evt.bridge.turn", turn).v(3))
                .await
                .unwrap();
            if withdraw {
                blocking = Some(sent.place.seq);
            }
            if case == "legacy" {
                continue;
            }
            let held = n == 89 && case.ends_with("held");
            let about = hgl_ai_kit::About {
                repo: Some(case.into()),
                ..Default::default()
            };
            let number = if held { member } else { 1000 + n };
            let label = json!({"kind":"issue-labelled","number":number,
                "created_at":"2026-12-30T10:00:00Z","updated_at":"2026-12-30T18:00:00Z",
                "labels":[1],"names":[if held {"hold"} else {"tooling"}]});
            let sent = labels
                .publish(Draft::new("evt.forge.issue", label).about(about))
                .await
                .unwrap();
            if held {
                blocking = Some(sent.place.seq);
            }
        }
        r.open("before", &push);
        let out = r.wait_output("push wait_with_output", push);
        if matches!(case, "unrelated" | "one") {
            assert!(out.status.success(), "{} {}", text(&out), r.refusals());
            r.assert_landed(&next);
        } else {
            assert!(!out.status.success());
            r.assert_unmoved(case);
            let log = r.refusals();
            let prefix = if case == "legacy" {
                "hgl-refused "
            } else {
                "hgl-refused-v2 "
            };
            let line = log
                .lines()
                .find_map(|line| line.split_once(prefix))
                .unwrap_or_else(|| panic!("{log}"))
                .1;
            let refusal: Refusal = serde_json::from_str(line.trim()).unwrap();
            assert_eq!(refusal.nonce.as_deref(), body["nonce"].as_str());
            if case != "legacy" {
                assert_eq!(refusal.hub.map(|h| h.found), blocking, "{}", refusal.reason);
            } else {
                assert_eq!(refusal.hub.unwrap().subject, "evt.bridge.turn");
            }
        }
    }
}

async fn scoped_documents(
    hub: &LaidOut,
    land: &Value,
    index: usize,
    checkout: Option<&str>,
) -> Vec<Value> {
    gate_documents(hub, land, index, checkout, None).await.0
}

async fn gate_documents(
    hub: &LaidOut,
    land: &Value,
    index: usize,
    checkout: Option<&str>,
    flow: Option<(&str, &str)>,
) -> (Vec<Value>, Vec<u64>) {
    let mut bounds = Vec::new();
    let repo = land["repo"].as_str().unwrap();
    let full = format!("owner/{repo}");
    let forge = hub.connect("forge", Arc::new(UtcClock)).await.unwrap();
    for m in land["members"].as_array().unwrap() {
        let mut risk: Value = serde_json::from_str(include_str!(
            "../../../../../contracts/forge/doc.forge.risk.v1.examples/ok/closes-nothing.json"
        ))
        .unwrap();
        risk["repo"] = json!(repo);
        risk["pr"] = m["pr"].clone();
        let read = &mut risk["read"];
        read["head"] = m["head"].clone();
        read["full_repo"] = json!(full);
        for key in ["named", "to"] {
            read["task"][key] = json!({"number":m["issue"],"full_repo":full});
        }
        for (i, key) in ["pr", "issue"].into_iter().enumerate() {
            read["subjects"][i]["number"] = m[key].clone();
            read["subjects"][i]["full_repo"] = json!(full);
        }
        let key = format!("risk.{repo}.{}", m["pr"]);
        let rev = forge
            .doc_create(&format!("doc.forge.{key}"), risk)
            .await
            .unwrap();
        let mut b = now(hub, "KV_doc_forge", &format!("$KV.doc_forge.{key}")).await;
        b.after = rev.0;
        bounds.push(json!(b));
    }
    let mut build: Value = serde_json::from_str::<Value>(include_str!(
        "../../../../../contracts/builder/evt.builder.built.v2.examples/ok/gate.json"
    ))
    .unwrap()["body"]
        .take();
    let mut request: Value = serde_json::from_str(include_str!(
        "../../../../../contracts/builder/req.builder.run.v2.examples/ok/gate.json"
    ))
    .unwrap();
    let mut run: Value = serde_json::from_str(include_str!(
        "../../../../../contracts/tester/doc.tester.run.v2.examples/ok/gate.json"
    ))
    .unwrap();
    let id = format!("20261220-070100-ab{index:04}");
    let run_id = format!("20261220-070200-cd{index:04}");
    for doc in [&mut build, &mut run] {
        doc["repo"] = json!(repo);
        doc["unit"] = json!("repository");
        doc["head"] = land["tip"].clone();
        doc["base_sha"] = land["base"].clone();
        doc["tree"] = land["tree"].clone();
        doc["host"] = json!("host-a");
    }
    if let Some(sha) = checkout {
        build["checkout_sha"] = json!(sha);
    }
    let last = land["members"].as_array().unwrap().last().unwrap();
    request["env"]["about"] =
        json!({"repo":repo,"head":land["tip"],"pr":last["pr"],"issue":last["issue"]});
    request["body"]["issue"] = last["pr"].clone();
    request["body"]["base"] = land["base"].clone();
    build["id"] = json!(id);
    build["compared"] = land["base"].clone();
    for key in ["repo", "head", "unit", "id"] {
        request["body"][key] = build[key].clone();
    }
    build["asked"] = json!({"request":request});
    run["id"] = json!(run_id);
    run["builder"] = json!("host-a");
    run["build"] = json!(id);
    run["asked"]["event"]["build"] = json!(id);
    run["asked"]["event"]["unit"] = json!("repository");
    let mut places = Vec::new();
    if let Some((target, recipe)) = flow {
        for doc in [&mut build, &mut run] {
            doc["unit"] = json!(target);
        }
        build["asked"]["request"]["body"]["unit"] = json!(target);
        run["asked"]["event"]["unit"] = json!(target);
        if target != "repository" {
            build.as_object_mut().unwrap().remove("compared");
            build["steps"]
                .as_array_mut()
                .unwrap()
                .push(json!({"name":"pack","status":"pass"}));
            build["checkout_sha"] = land["tip"].clone();
        }
        let digest = <Sha256 as sha2::Digest>::digest(recipe.as_bytes());
        run["recipe_rev"] = json!(u64::from_be_bytes(digest[..8].try_into().unwrap()) >> 1);
        let about: hgl_ai_kit::About =
            serde_json::from_value(build["asked"]["request"]["env"]["about"].clone()).unwrap();
        for (who, kind, version, doc) in [
            (builder(), "evt.builder.built", 2, &mut build),
            (
                "tester.host-a".to_owned(),
                "evt.tester.verdict",
                1,
                &mut run,
            ),
        ] {
            let writer = hub.connect(&who, Arc::new(UtcClock)).await.unwrap();
            let mut body = doc.clone();
            body.as_object_mut().unwrap().remove("asked");
            let mut draft = if version == 2 {
                Draft::new(kind, body).id(format!("built-gate-{index}"))
            } else {
                body["word"] = json!("pass");
                doc["asked"]["event"]["id"] = json!(format!("built-gate-{index}"));
                Draft::new(kind, body)
            };
            draft = draft.v(version).about(about.clone());
            places.push(writer.publish(draft).await.unwrap().place.seq);
        }
    }
    for (who, unit, key, doc) in [
        (builder(), "builder", format!("build.{id}"), build),
        (
            "tester.host-a".to_owned(),
            "tester",
            format!("run.{run_id}"),
            run,
        ),
    ] {
        let writer = hub.connect(&who, Arc::new(UtcClock)).await.unwrap();
        let rev = writer
            .doc_create(&format!("doc.{unit}.{key}"), doc)
            .await
            .unwrap();
        let mut b = now(
            hub,
            &format!("KV_doc_{unit}"),
            &format!("$KV.doc_{unit}.{key}"),
        )
        .await;
        b.after = rev.0;
        bounds.push(json!(b));
    }
    (bounds, places)
}

#[tokio::test]
async fn a_scoped_single_can_test_a_merge_after_main_diverges() {
    let forge = Forge::start().await;
    let hub = &forge.hub;
    let settings = "[landing]\noverriders=['operator']\n[github.gate.diverged.units.repository]\nverdicts=['linux-x86_64']\n";
    write(&forge.path("landing.toml"), settings, 0o600);
    let mut r = scoped_repo(&forge, "diverged").await;
    let first = r.mark_after(&r.mark, Some(r.land().await));
    r.ok(&mut r.landing(&first));
    r.assert_landed(&first);
    r.mark = first;
    // Branch from the old main, before the first landing.
    write(&r.work().join("file"), "second\n", 0o600);
    r.ok(r.git("writer").args(["add", "file"]));
    let tree = r.ok(r.git("writer").arg("write-tree"));
    let head = r.ok(r
        .git("writer")
        .args(["commit-tree", &tree, "-p", &r.base, "-m", "second"]));
    r.base = r.merge.clone();
    r.merge = merge(&r, &tree, &r.base, &head, 2);
    let checkout = r.ok(r.git("lander").args([
        "commit-tree",
        &tree,
        "-p",
        &r.base,
        "-p",
        &head,
        "-m",
        "gate checkout",
    ]));
    let pr = r.open_pull("owner", LAST, &head, "second").await;
    assert_eq!(pr["number"], 2);
    let source = r.probe_for(2, Some("")).source.unwrap();
    let proof = json!({"repo":"diverged","members":[{"pr":2,"issue":13,"head":head}],
        "base":r.base,"tip":head,"tree":tree});
    let mut bounds = scoped_documents(hub, &proof, 4, Some(&checkout)).await;
    for b in bound(hub).await {
        if b.stream == "KV_doc_rules" || b.stream == "KV_doc_owner" {
            bounds.push(json!(b));
        }
    }
    for subject in hgl_ai_forge::receiver::hub::scoped_events() {
        bounds.push(json!(now(hub, "EVT", subject).await));
    }
    let body = json!({"v":6,"receiver":r.receiver,"nonce":hgl_ai_kit::hub::new_id(),
        "land":{"by":"rules","repo":"diverged","pr":2,"issue":13,"head":head,
            "base":r.base,"visit":source.visit,"evidence":{"issues":[],"facts":source.facts,
                "hub":bounds,"settings":hex::encode(<Sha256 as sha2::Digest>::digest(settings.as_bytes()))}}});
    let next = mark(&r, &body);
    r.ok(&mut r.landing(&next));
    r.assert_landed(&next);
}

/// The row removes the gate. Only the first PR has a waiver, and even
/// that PR must still be a clean, correctly addressed merge.
#[tokio::test]
async fn flow_reads_the_locked_revision_and_cannot_downgrade() {
    let forge = Forge::start().await;
    let hub = &forge.hub;
    let writer = hub.connect("rules", Arc::new(UtcClock)).await.unwrap();
    let settings = "[landing]\noverriders=['operator']\n[github.gate.restore.units.repository]\nverdicts=['linux-x86_64']\n";
    write(&forge.path("landing.toml"), settings, 0o600);
    let (r, mut body) = train(&forge, "restore", false).await;
    let waiver = json!({"repo":"restore","issue":7,"proof":"pull-request","head":r.head,
        "until":"20990101T000000Z","set":{"by":"operator","rev":1,"at":"20261229T110000Z","reason":"restore service"}});
    let rules = json!({"flow":[{"id":"restore","when":{"repo":["restore"]},
        "steps":{"land":{"needs":["pull-request","merges"]}}}],"waivers":{"once":waiver}});
    let old = writer.doc_get(RULES).await.unwrap().unwrap();
    let revision = writer
        .doc_update(RULES, rules.clone(), old.revision)
        .await
        .unwrap();
    let bound = now(hub, "KV_doc_rules", "$KV.doc_rules.rules").await;
    for b in body["land"]["evidence"]["hub"].as_array_mut().unwrap() {
        if b["stream"] == "KV_doc_rules" {
            *b = json!(bound)
        }
    }
    refused(&r, &body, "require a v5 mark");
    body["v"] = json!(5);
    let land = &mut body["land"];
    land["repo"] = json!("restore");
    land["rules_rev"] = json!(revision.0);
    for (i, m) in land["members"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .enumerate()
    {
        m["issue"] = json!([7, 13][i]);
        m["judged"] = json!({"row":{"id":"restore","rev":0},
            "needs":[{"name":"pull-request","proof":{"places":[],"bounds":[0]}},
                {"name":"merges","proof":{"places":[],"bounds":[]}}],
            "omitted":[{"name":"reviewed"},{"name":"signed"},{"name":"no-finding"},{"name":"no-hold"},{"name":"tested"}]});
    }
    land["members"][0]["judged"]["needs"][0] =
        json!({"name":"pull-request","waiver":{"id":"once","value":waiver}});
    let mut bounds = vec![json!(now(hub, "EVT", "evt.forge.pr").await), json!(bound)];
    bounds.extend(
        scoped_documents(hub, land, 5, None)
            .await
            .into_iter()
            .filter(|b| b["stream"] == "KV_doc_forge"),
    );
    land["evidence"]["hub"] = json!(bounds);
    let mut wrong = body.clone();
    wrong["land"]["members"][1]["judged"]["needs"][1]["name"] = json!("tested");
    refused(&r, &wrong, "tested");
    let away = tokio::net::TcpSocket::new_v4().unwrap();
    away.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let file = r.state().join("receiver.toml");
    let cfg = std::fs::read_to_string(&file).unwrap();
    write(
        &file,
        &cfg.replace(hub.url(), &format!("nats://{}", away.local_addr().unwrap())),
        0o600,
    );
    refused(&r, &body, "the hub cannot be reached");
    write(&file, &cfg, 0o600);

    let first = mark(&r, &body);
    r.arm("before");
    let mut push = r.spawn("push", &mut r.landing(&first));
    r.reached("before", &mut push);
    let updated = writer.doc_update(RULES, rules, revision).await.unwrap();
    r.open("before", &push);
    assert!(
        !r.wait_output("push wait_with_output", push)
            .status
            .success()
    );
    r.assert_unmoved("rules changed under the push");
    body["land"]["rules_rev"] = json!(updated.0);
    body["land"]["evidence"]["hub"][1]["after"] = json!(updated.0);
    let next = mark(&r, &body);
    r.ok(&mut r.landing(&next));
    r.assert_landed(&next);
}

// Mirror the adaptor's create-only delivery receipt, independent of EVT retention.
async fn recorded(hub: &dyn Hub, event: Draft) -> u64 {
    let sent = hub.publish(event).await.unwrap();
    hub.doc_create(
        &format!("doc.forge.seen.{}", sent.id),
        json!(sent.place.seq),
    )
    .await
    .unwrap();
    sent.place.seq
}

#[tokio::test]
async fn flow_checks_default_and_single_omission_gates_under_lock() {
    use hgl_ai_kit::About;
    let forge = Forge::start().await;
    let hub = &forge.hub;
    let events = hub.connect("forge", Arc::new(UtcClock)).await.unwrap();
    let owner = hub.connect("owner", Arc::new(UtcClock)).await.unwrap();
    let writer = hub.connect("rules", Arc::new(UtcClock)).await.unwrap();
    owner
        .doc_create(
            "doc.owner.thread.q-0123abcd",
            json!({
                "kind":"question","id":"q-0123abcd","issue":"operator-maintenance",
                "title":"Schedule","state":"open","seat":"operator","seq":1,
                "created_at":"20261229T100000Z","updated_at":"20261229T100000Z"
            }),
        )
        .await
        .unwrap();
    for (i, (name, units, omit)) in [
        ("whole", false, false),
        ("component", true, false),
        ("wholerow", false, true),
        ("componentrow", true, true),
        ("coldrow", false, true),
    ]
    .into_iter()
    .enumerate()
    {
        let target = if units { "alpha" } else { "repository" };
        let settings = format!(
            "[landing]\noverriders=['operator']\n[github.gate.{name}.units.{target}]\nverdicts=['linux-x86_64']\n"
        );
        write(&forge.path("landing.toml"), &settings, 0o600);
        let recipe = |step: &str| {
            format!("repo='{name}'\nunit='{target}'\n[[step]]\nname='{step}'\nrun='true'\n")
        };
        let tests = recipe("unit");
        let build = recipe("compile");
        let mut r = if units {
            Repo::with_files(
                &forge,
                name,
                false,
                &[
                    (
                        "units/alpha/unit.toml",
                        "name='alpha'\njob='Builds.'\nplatforms=['linux-x86_64']",
                    ),
                    ("units/alpha/recipe.toml", &build),
                    ("units/alpha/tests.toml", &tests),
                ],
            )
            .await
            .marked()
        } else {
            Repo::initial(&forge, name, false, Some(&tests))
                .await
                .marked()
        };
        if units {
            r.set(&format!(
                "unit_train_repositories=['{name}']\njudge_repository='judge'"
            ))
        }
        let file = if units {
            "units/alpha/change"
        } else {
            "change"
        };
        write(&r.work().join(file), "one\n", 0o600);
        r.ok(r.git("writer").args(["add", file]));
        let tree = r.ok(r.git("writer").arg("write-tree"));
        r.head = r.commit_tree("writer", &tree, &[&r.head]);
        r.ok(r.push("writer", "owner", &format!("{}:{TASK}", r.head)));
        r.ok(&mut Forge::command(
            r.forge.dir.path(),
            &["manager", "flush-queues"],
        ));
        r.merge = merge(&r, &tree, &r.base, &r.head, 1);
        let a = r.land().await;
        let evidence = a.evidence.unwrap();
        let rules = if omit {
            json!({"flow":[{"id":"no-sign","when":{"repo":[name]},
            "steps":{"land":{"needs":["pull-request","reviewed","no-finding","merges","no-hold","tested"]}}}]})
        } else {
            json!({})
        };
        let old = writer.doc_get(RULES).await.unwrap().unwrap();
        let rev = writer.doc_update(RULES, rules, old.revision).await.unwrap();
        let mut land = json!({"repo":name,"by":"rules","base":r.base,"tip":r.merge,"tree":tree,
            "rules_rev":rev.0,"hold_labels":["hold"],"members":[{"pr":1,"issue":7,"head":r.head,
            "visit":a.visit,"facts":evidence.facts,"issues":[],"merge":r.merge}]});
        let about = About {
            repo: Some(name.into()),
            pr: Some(1),
            head: Some(r.head.clone()),
            ..Default::default()
        };
        if i == 1 {
            // A fresh receiver on an established hub never saw sequence one.
            let first = now(hub, "EVT", "evt.forge.pr").await.after + 1;
            assert!(first > 1);
            hub.admin()
                .get_stream("EVT")
                .await
                .unwrap()
                .purge()
                .sequence(first)
                .await
                .unwrap();
        }
        recorded(
            &events,
            Draft::new("evt.forge.pr", json!({"kind":"pull-request-opened"})).about(about.clone()),
        )
        .await;
        let review = recorded(
            &events,
            Draft::new(
                "evt.forge.review",
                json!({"kind":"review","review":1,"verdict":"approved","owner":true,"blocking":0}),
            )
            .about(about.clone()),
        )
        .await;
        // Same-head comparison supplements keep the current visit.
        recorded(
            &events,
            Draft::new(
                "evt.forge.pr",
                json!({"kind":"pull-request-opened","files":[],"whole":true}),
            )
            .about(about.clone()),
        )
        .await;
        let (docs, places) = gate_documents(hub, &land, i, None, Some((target, &tests))).await;
        if units {
            land["gate"] = json!([{"unit":target,"platform":"linux-x86_64","build":places[0],"verdict":places[1]}])
        }
        if i == 3 {
            // Both admission and the holder use the standard two-second hub limit.
            for pr in 2..=2050 {
                let other = About {
                    repo: Some("elsewhere".into()),
                    pr: Some(pr),
                    head: Some(r.head.clone()),
                    ..Default::default()
                };
                events
                    .publish(
                        Draft::new(
                            "evt.forge.review",
                            json!({"kind":"review-threads","blocking":1}),
                        )
                        .about(other),
                    )
                    .await
                    .unwrap();
            }
        }
        let mut bounds = Vec::new();
        for subject in [
            "evt.roles.ready",
            "evt.roles.receipt",
            "evt.roles.signoff",
            "evt.bridge.turn",
            "evt.forge.comment",
            "evt.forge.issue",
            "evt.forge.pr",
            "evt.forge.review",
            "evt.builder.built",
            "evt.builder.not_run",
            "evt.tester.verdict",
            "evt.tester.not_run",
        ] {
            bounds.push(json!(now(hub, "EVT", subject).await));
        }
        bounds.push(json!(now(hub, "KV_doc_rules", "$KV.doc_rules.rules").await));
        bounds.extend(docs);
        bounds.push(json!(
            now(hub, "KV_doc_owner", "$KV.doc_owner.thread.>").await
        ));
        let mut judged = json!({"needs":[
            {"name":"pull-request","proof":{"places":[],"bounds":[6]}},
            {"name":"reviewed","proof":{"places":[review],"bounds":[0,1,3,4,5,6,7,12,13]}},
            {"name":"signed","proof":{"places":[review],"bounds":[0,2,3,6,7,12,13]}},
            {"name":"no-finding","proof":{"places":[review],"bounds":[1,3,4,5,6,7]}},
            {"name":"merges","proof":{"places":[],"bounds":[]}},
            {"name":"no-hold","proof":{"places":[],"bounds":[5,6,12,13,16]}},
            {"name":"tested","proof":{"places":places,"bounds":[8,9,10,11,14,15]}}
        ],"omitted":[]});
        if omit {
            judged["row"] = json!({"id":"no-sign","rev":0});
            judged["needs"].as_array_mut().unwrap().remove(2);
            judged["omitted"] = json!([{"name":"signed"}]);
            bounds.remove(2);
            for n in judged["needs"].as_array_mut().unwrap() {
                for index in n["proof"]["bounds"].as_array_mut().unwrap() {
                    let old = index.as_u64().unwrap();
                    if old > 2 {
                        *index = json!(old - 1)
                    }
                }
            }
        }
        land["members"][0]["judged"] = judged;
        land["evidence"] = json!({"settings":evidence.settings,"hub":bounds});
        let mut body =
            json!({"v":5,"nonce":hgl_ai_kit::hub::new_id(),"receiver":r.receiver,"land":land});
        if i == 3 {
            let mut wrong = body.clone();
            wrong["land"]["members"][0]["judged"]["needs"][2]["proof"]["places"] =
                json!([places[0]]);
            refused(&r, &wrong, "expected latest snapshot");
        }
        if i >= 3 {
            // Only the warm case has attempted a landing before this purge.
            let cold = i == 4;
            let stream = hub.admin().get_stream("EVT").await.unwrap();
            let old = stream.get_raw_message(review).await.unwrap();
            stream.purge().sequence(places[0]).await.unwrap();
            recorded(
                &events,
                Draft::new(
                    "evt.forge.pr",
                    json!({"kind":"pull-request-synchronized","push":19}),
                )
                .about(about.clone()),
            )
            .await;
            let key = format!("doc.forge.risk.{name}.1");
            let mut risk = events.doc_get(&key).await.unwrap().unwrap();
            risk.value["read"]["visit"] = json!({"by":"push","push":19});
            let revision = events
                .doc_update(&key, risk.value, risk.revision)
                .await
                .unwrap();
            let snapshot = |blocking: u64| {
                Draft::new(
                    "evt.forge.review",
                    json!({"kind":"review-threads","blocking":blocking}),
                )
                .about(about.clone())
            };
            let latest = recorded(&events, snapshot(u64::from(cold))).await;
            // A delayed copy of the expired review must not supersede the
            // new original. Bypass the publisher's short deduplication window.
            hub.admin()
                .publish("evt.forge.review", old.payload)
                .await
                .unwrap()
                .await
                .unwrap();
            let through = now(hub, "EVT", "evt.forge.review").await.after;
            assert!(through > latest);
            for b in body["land"]["evidence"]["hub"].as_array_mut().unwrap() {
                if b["stream"] == "EVT" {
                    b["after"] = json!(through);
                } else if b["stream"] == "KV_doc_forge" {
                    b["after"] = json!(revision.0);
                }
            }
            body["land"]["members"][0]["judged"]["needs"][1]["proof"]["places"] = json!([latest]);
            if cold {
                // The local minimum for the old ID is the delayed copy.
                // It must not override the blocking snapshot from push 19.
                body["land"]["members"][0]["judged"]["needs"][2]["proof"]["places"] =
                    json!([through]);
            }
            refused(&r, &body, &format!("expected latest snapshot {latest}"));
            if cold {
                // A push can race the adaptor between publishing and recording.
                let fresh = events.publish(snapshot(0)).await.unwrap();
                for b in body["land"]["evidence"]["hub"].as_array_mut().unwrap() {
                    if b["stream"] == "EVT" {
                        b["after"] = json!(fresh.place.seq);
                    }
                }
                body["land"]["members"][0]["judged"]["needs"][2]["proof"]["places"] =
                    json!([fresh.place.seq]);
                refused(&r, &body, "missing Forge delivery receipt");
                events
                    .doc_create(
                        &format!("doc.forge.seen.{}", fresh.id),
                        json!(fresh.place.seq),
                    )
                    .await
                    .unwrap();
            } else {
                body["land"]["members"][0]["judged"]["needs"][2]["proof"]["places"] =
                    json!([latest]);
            }
        }
        let next = mark(&r, &body);
        r.ok(&mut r.landing(&next));
        r.assert_landed(&next);
    }
}
