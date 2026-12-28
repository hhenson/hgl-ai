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
    let empty = r.ok(r
        .git("lander")
        .args(["rev-parse", &format!("{}^{{tree}}", r.base)]));
    let prefix = merge(r, &empty, &r.base, &r.head, 1);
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
