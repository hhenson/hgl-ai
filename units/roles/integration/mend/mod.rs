//! hgl-ai#8803: take the task's branch from the forge's doc.forge.branch.v1,
//! mend a clean mismatched checkout at round end before push, and handle
//! cmd.roles.turn.v5 `request.mend` without a model turn.
use super::*;

const CLAIMED: &str = "v3/q12-task";
const WRONG: &str = "q12-assign";

/// Run the staged real `tree` binary against `f`'s host config and return its parsed JSON.
fn run_tree(f: &Fixture, args: &[&str]) -> (bool, Value) {
    let out = Command::new(f.root.join("bin/tree"))
        .arg("tree")
        .args(args)
        .current_dir(&f.root)
        .env("HGL_AI_HOST_FILE", f.root.join("config/hgl-ai/host.toml"))
        .env("GIT_CONFIG_GLOBAL", f.root.join("gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    let val: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "tree {args:?} invalid json ({e}): stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    });
    (out.status.success(), val)
}

/// Write `doc.forge.branch.demo.12` into `f.root/records/` so the fake bridge serves it.
fn write_branch_doc(f: &Fixture, branch: &str, life: u64, pr: Option<u64>) {
    let dir = f.root.join("records");
    fs::create_dir_all(&dir).unwrap();
    let mut doc = json!({
        "repo": "demo",
        "issue": 12,
        "branch": branch,
        "life": life,
    });
    if let Some(pr) = pr {
        doc["pr"] = json!(pr);
    }
    fs::write(dir.join("doc.forge.branch.demo.12"), doc.to_string()).unwrap();
}

/// Return the branch currently checked out in `f.src`.
fn current_branch(f: &Fixture) -> String {
    f.git
        .run(&f.src, ["symbolic-ref", "--short", "HEAD"])
        .unwrap()
        .trim()
        .to_owned()
}

/// Return the branch registered in `tree list` for `host-a=demo=12`.
fn registered_branch(f: &Fixture) -> String {
    let (ok, list) = run_tree(f, &["list", "--no-size", "--json"]);
    assert!(ok, "{list}");
    list.as_array()
        .unwrap()
        .iter()
        .find(|row| row["key"] == "host-a=demo=12")
        .unwrap_or_else(|| panic!("missing host-a=demo=12 in {list}"))["branch"]
        .as_str()
        .unwrap()
        .to_owned()
}

/// Build a real-tree fixture whose working copy is registered on `WRONG` (`q12-assign`),
/// with `CLAIMED` (`v3/q12-task`) pushed to origin at `base_head` and `work_head` on top of it
/// on `WRONG`.
fn mismatched_fixture() -> (Fixture, String, String) {
    let mut f = Fixture::new();
    // Seed both branches before switching to real tree: CLAIMED at base_head, WRONG one commit ahead.
    let base_head = f.head();
    f.git
        .run(&f.src, ["push", "-q", "origin", &format!("HEAD:{CLAIMED}")])
        .unwrap();
    fs::write(f.src.join("work.txt"), "finished change\n").unwrap();
    f.git.run(&f.src, ["add", "work.txt"]).unwrap();
    f.git
        .run(&f.src, ["commit", "-q", "-m", "work on wrong branch"])
        .unwrap();
    let work_head = f.head();
    f.git
        .run(&f.src, ["push", "-q", "origin", &format!("HEAD:{WRONG}")])
        .unwrap();
    f.use_real_tree();

    // Create the real task tree registered on WRONG at work_head.
    let make = json!({
        "kind": "task",
        "task": {"repo": "demo", "issue": 12},
        "user": {"kind": "turn", "seat": {"kind": "worker", "role": "impl", "repo": "demo", "issue": 12}, "turn": "20270102T090000Z-seed"},
        "create": {"kind": "implement", "title": "Seed", "branch": WRONG, "delivery": {"seq": 1, "stream_created": 1}}
    });
    let make_file = f.root.join("seed-make.json");
    fs::write(&make_file, make.to_string()).unwrap();
    let (ok, made) = run_tree(
        &f,
        &["make", "--request", make_file.to_str().unwrap(), "--json"],
    );
    assert!(ok, "{made}");
    let free = json!({"key": "host-a=demo=12", "user": make["user"]});
    let free_file = f.root.join("seed-free.json");
    fs::write(&free_file, free.to_string()).unwrap();
    let (ok, freed) = run_tree(
        &f,
        &["free", "--request", free_file.to_str().unwrap(), "--json"],
    );
    assert!(ok, "{freed}");

    assert_eq!(current_branch(&f), WRONG);
    assert_eq!(registered_branch(&f), WRONG);
    assert_eq!(f.head(), work_head);
    assert_eq!(f.on_forge(CLAIMED), base_head);
    assert_eq!(f.on_forge(WRONG), work_head);
    (f, base_head, work_head)
}

/// Build a valid `cmd.roles.turn.v5` mend request for `head` with claimed branch `CLAIMED`.
fn mend_request(head: &str, life: Option<u64>) -> Value {
    let mut req =
        contract("roles/cmd.roles.turn.v5.examples/ok/mend-wrong-branch-ready.json")["request"]
            .take();
    req["binding"]["host"] = json!("host-a");
    req["mend"]["ready"]["env"]["about"]["head"] = json!(head);
    req["mend"]["refusal"]["env"]["about"]["head"] = json!(head);
    req["mend"]["ready"]["body"]["branch"] = json!(WRONG);
    req["mend"]["refusal"]["body"]["expected_branch"] = json!(CLAIMED);
    req["mend"]["branch"]["branch"] = json!(CLAIMED);
    match life {
        Some(l) => {
            req["life"] = json!(l);
            req["mend"]["branch"]["life"] = json!(l);
        }
        None => {
            req.as_object_mut().unwrap().remove("life");
            req["mend"]["branch"]["life"] = json!(0);
        }
    }
    req
}

/// Assert that a turn succeeded cleanly, emitted one Ready on `CLAIMED`, and updated the
/// checkout, tree record, handoff and origin ref to `CLAIMED`.
fn assert_claimed_ready(f: &Fixture, result: &Value) {
    assert_eq!(result["outcome"], "clean", "{result}");
    assert_eq!(result["round_end"]["pushed"], true, "{result}");
    let head = result["round_end"]["head"].as_str().unwrap();
    let ready = find(result, "evt.roles.ready").expect("one Ready emitted");
    assert_eq!(ready["body"]["branch"], CLAIMED, "{ready}");
    assert_eq!(result["handoff"]["role"]["branch"], CLAIMED, "{result}");
    assert_eq!(current_branch(f), CLAIMED);
    assert_eq!(registered_branch(f), CLAIMED);
    assert_eq!(f.on_forge(CLAIMED), head);
}

/// Red before the change: a copy on another name (`q12-assign`), work on top of the task's
/// branch (`v3/q12-task`), gets one Ready on `v3/q12-task` at round end with no second turn.
#[test]
fn copy_on_wrong_branch_mends_at_round_end_and_sends_one_ready() {
    let (f, _base, _work) = mismatched_fixture();
    write_branch_doc(&f, CLAIMED, 0, Some(40));

    let mut req = assign();
    req.as_object_mut().unwrap().remove("create");
    // Stack flow publishes evt.roles.ready directly on push so we verify the Ready's branch in one turn.
    req["flow"] = json!({"id": "stack", "rev": 1, "needs": []});
    let (result, _) = f.bound(&req, prepared::accept);
    assert_claimed_ready(&f, &result);
}

/// Red before the change: a wrong-branch Ready refusal is mended without a model turn and
/// re-submitted with the exact same passing tests (`cmd.roles.turn.v5`).
#[test]
fn mend_turn_pushes_switches_registers_and_resubmits_ready_with_same_tests() {
    let (f, _base, work_head) = mismatched_fixture();
    let req = mend_request(&work_head, None);
    let orig_tested = req["mend"]["ready"]["body"]["tested"].clone();
    let orig_rule = req["mend"]["ready"]["body"]["rule"].clone();
    let orig_headline = req["mend"]["ready"]["body"]["headline"].clone();
    let orig_text = req["mend"]["ready"]["body"]["text"].clone();
    let orig_about = req["mend"]["ready"]["env"]["about"].clone();
    let refusal_id = req["mend"]["refusal"]["env"]["id"].clone();

    let (result, prepared) = f.bound(&req, prepared::accept);
    assert_eq!(prepared.unwrap()["writes"], false);
    assert_eq!(result["outcome"], "clean", "{result}");
    assert_no_provider(&result);
    assert_eq!(f.run.runs().len(), 0);
    assert_eq!(result["round_end"]["pushed"], true, "{result}");
    assert_eq!(result["round_end"]["head"], work_head, "{result}");
    assert_eq!(result["record"]["mend"], refusal_id, "{result}");
    assert_eq!(result["record"]["end_head"], work_head, "{result}");
    assert_eq!(result["record"]["forge_has"], true, "{result}");
    assert_eq!(result["handoff"]["role"]["branch"], CLAIMED, "{result}");

    let msgs = result["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 1, "{result}");
    let ready = &msgs[0];
    assert_eq!(ready["kind"], "evt.roles.ready");
    assert_eq!(ready["body"]["branch"], CLAIMED);
    assert_eq!(ready["body"]["tested"], orig_tested);
    assert_eq!(ready["body"]["rule"], orig_rule);
    assert_eq!(ready["body"]["headline"], orig_headline);
    assert_eq!(ready["body"]["text"], orig_text);
    assert_eq!(ready["about"], orig_about);

    assert_eq!(current_branch(&f), CLAIMED);
    assert_eq!(registered_branch(&f), CLAIMED);
    assert_eq!(f.on_forge(CLAIMED), work_head);
}

/// Red before the change: after `tree remove` and `tree reopen` (even when the host's mark
/// still recorded the wrong branch), and after a move to a host without a record whose handoff
/// carries the wrong branch, the forge's claimed branch wins.
#[test]
fn reopen_and_moved_host_use_forges_claimed_branch_over_stale_records() {
    // Case 1: tree remove + tree reopen (mark holds WRONG, forge holds CLAIMED).
    {
        let (f, _base, work_head) = mismatched_fixture();
        // Push work_head to CLAIMED too so `tree reopen` sees no unsaved tip.
        f.git
            .run(&f.src, ["push", "-q", "origin", &format!("HEAD:{CLAIMED}")])
            .unwrap();
        let (ok, removed) = run_tree(&f, &["remove", "host-a=demo=12", "--json"]);
        assert!(ok, "{removed}");
        assert_eq!(removed["branch"], WRONG);
        // Reopen without --branch so the host's local life.json keeps WRONG.
        let (ok, reopened) = run_tree(
            &f,
            &["reopen", "host-a=demo=12", "--reason", "check", "--json"],
        );
        assert!(ok, "{reopened}");
        assert_eq!(reopened["branch"], WRONG);

        write_branch_doc(&f, CLAIMED, 0, Some(40));
        let mut req = assign();
        req.as_object_mut().unwrap().remove("create");
        req["flow"] = json!({"id": "stack", "rev": 1, "needs": []});
        req["target"]["resume_head"] = json!(work_head);
        let (result, _) = f.bound(&req, prepared::accept);
        assert_claimed_ready(&f, &result);
    }

    // Case 2: fresh host without a record, handoff carries WRONG from another host.
    {
        let mut f = Fixture::new();
        f.git
            .run(&f.src, ["push", "-q", "origin", &format!("HEAD:{CLAIMED}")])
            .unwrap();
        fs::write(f.src.join("moved.txt"), "moved work\n").unwrap();
        f.git.run(&f.src, ["add", "moved.txt"]).unwrap();
        f.git.run(&f.src, ["commit", "-q", "-m", "moved"]).unwrap();
        let work_head = f.head();
        f.git
            .run(&f.src, ["push", "-q", "origin", &format!("HEAD:{WRONG}")])
            .unwrap();
        f.use_real_tree();
        write_branch_doc(&f, CLAIMED, 0, Some(40));

        let mut req = assign();
        req.as_object_mut().unwrap().remove("create");
        req["flow"] = json!({"id": "stack", "rev": 1, "needs": []});
        req["binding"]["number"] = json!(2);
        req["turn_id"] = json!("20270102T110000Z-host-a-impl-demo-12-2-1");
        req["target"]["resume_head"] = json!(work_head);
        req["handoff"] = moved(&work_head, WRONG);
        let (result, _) = f.bound(&req, prepared::accept);
        assert_claimed_ready(&f, &result);
    }
}

/// Advance `CLAIMED` on `origin` with a commit not contained in `work_head` and return its SHA.
fn diverge_claimed(f: &Fixture, base_head: &str) -> String {
    let other = f.root.join("other-clone");
    f.git
        .run(
            &f.root,
            [
                "clone",
                "-q",
                f.root.join("demo.git").to_str().unwrap(),
                other.to_str().unwrap(),
            ],
        )
        .unwrap();
    f.git.run(&other, ["checkout", "-q", CLAIMED]).unwrap();
    assert_eq!(
        f.git.run(&other, ["rev-parse", "HEAD"]).unwrap().trim(),
        base_head
    );
    fs::write(other.join("diverged.txt"), "only on claimed\n").unwrap();
    f.git.run(&other, ["add", "diverged.txt"]).unwrap();
    f.git
        .run(&other, ["commit", "-q", "-m", "diverged on claimed"])
        .unwrap();
    let remote_head = f
        .git
        .run(&other, ["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_owned();
    f.git
        .run(&other, ["push", "-q", "origin", &format!("HEAD:{CLAIMED}")])
        .unwrap();
    remote_head
}

/// Red before the change: work that does not contain the task's branch refuses once with both
/// heads, emits no Ready, and leaves the checkout and remote branch untouched.
#[test]
fn work_not_containing_claimed_branch_refuses_once_with_both_heads() {
    let (f, base_head, work_head) = mismatched_fixture();
    let remote_head = diverge_claimed(&f, &base_head);

    // Case A: mend turn refuses once with both heads and no AI turn.
    let req = mend_request(&work_head, None);
    let refusal_id = req["mend"]["refusal"]["env"]["id"].clone();
    let (result, _) = f.bound(&req, prepared::accept);
    assert_eq!(result["outcome"], "failed", "{result}");
    assert_no_provider(&result);
    assert_eq!(result["messages"], json!([]));
    assert_eq!(result["round_end"]["pushed"], true, "{result}");
    assert_eq!(result["round_end"]["head"], work_head, "{result}");
    assert_eq!(result["record"]["mend"], refusal_id, "{result}");
    assert_eq!(result["failure"]["ending"]["kind"], "crashed", "{result}");
    let refused = &result["failure"]["ready_refused"];
    assert_eq!(refused["head"], work_head, "{result}");
    let reason = refused["reason"].as_str().unwrap();
    assert!(
        reason.contains(&work_head) && reason.contains(&remote_head),
        "reason must name both heads: {reason}"
    );
    assert_eq!(current_branch(&f), WRONG);
    assert_eq!(registered_branch(&f), WRONG);
    assert_eq!(f.on_forge(CLAIMED), remote_head);

    // Case B: proactive round end also refuses with both heads and does not switch or push.
    write_branch_doc(&f, CLAIMED, 0, Some(40));
    let mut normal = assign();
    normal.as_object_mut().unwrap().remove("create");
    normal["flow"] = json!({"id": "stack", "rev": 1, "needs": []});
    let (result, _) = f.bound(&normal, prepared::accept);
    assert_eq!(result["outcome"], "failed", "{result}");
    assert!(find(&result, "evt.roles.ready").is_none(), "{result}");
    assert_eq!(result["round_end"]["pushed"], false, "{result}");
    let head = result["round_end"]["head"].as_str().unwrap();
    let why = result["failure"]["why"].as_str().unwrap();
    assert!(
        why.contains(head) && why.contains(&remote_head),
        "failure must name both heads: {why}"
    );
    assert_eq!(current_branch(&f), WRONG);
    assert_eq!(registered_branch(&f), WRONG);
    assert_eq!(f.on_forge(CLAIMED), remote_head);
}

/// Red before the change: a copy with uncommitted changes is never switched or pushed.
#[test]
fn dirty_checkout_switches_nothing_and_pushes_nothing() {
    let (f, base_head, work_head) = mismatched_fixture();
    fs::write(f.src.join("uncommitted.txt"), "local draft\n").unwrap();

    // Case A: mend turn refuses dirty copy, switches nothing, pushes nothing.
    let req = mend_request(&work_head, None);
    let (result, _) = f.bound(&req, prepared::accept);
    assert_eq!(result["outcome"], "failed", "{result}");
    assert_no_provider(&result);
    assert_eq!(result["messages"], json!([]));
    assert_eq!(result["round_end"]["pushed"], false, "{result}");
    assert_eq!(result["round_end"]["head"], work_head, "{result}");
    assert_eq!(result["record"]["end_head"], work_head, "{result}");
    assert!(result["record"].get("forge_has").is_none(), "{result}");
    assert!(result["record"].get("owed_host").is_none(), "{result}");
    assert_eq!(result["failure"]["ending"]["kind"], "crashed", "{result}");
    assert_eq!(result["failure"]["ready_refused"]["head"], work_head);
    assert_eq!(current_branch(&f), WRONG);
    assert_eq!(registered_branch(&f), WRONG);
    assert_eq!(f.on_forge(CLAIMED), base_head);
    assert!(f.src.join("uncommitted.txt").is_file());

    // Case B: normal round end refused by hygiene leaves dirty copy unswitched and unpushed.
    fs::remove_file(f.src.join("uncommitted.txt")).unwrap();
    write_branch_doc(&f, CLAIMED, 0, Some(40));
    f.adaptor("touch \"$9/leftover.pyc\"\nexec run/program \"$@\"");
    let mut normal = assign();
    normal.as_object_mut().unwrap().remove("create");
    normal["flow"] = json!({"id": "stack", "rev": 1, "needs": []});
    let (result, _) = f.bound(&normal, prepared::accept);
    assert_eq!(result["outcome"], "blocked", "{result}");
    assert_eq!(result["round_end"]["pushed"], false, "{result}");
    assert!(find(&result, "evt.roles.ready").is_none(), "{result}");
    assert_eq!(current_branch(&f), WRONG);
    assert_eq!(registered_branch(&f), WRONG);
    assert_eq!(f.on_forge(CLAIMED), base_head);
    assert!(f.src.join("leftover.pyc").is_file());
}

/// Additional `cmd.roles.turn.v5` mend checks: wrong HEAD, set-branch refusal after push,
/// and semantic mismatch (`prep-failed` before touching the tree).
#[test]
fn mend_handles_wrong_head_set_branch_refusal_and_semantic_mismatch() {
    let (f, base_head, work_head) = mismatched_fixture();

    // 1. Semantic mismatch (branch.life != request life): prep-failed, no mutation.
    let mut bad_life = mend_request(&work_head, None);
    bad_life["mend"]["branch"]["life"] = json!(99);
    let (result, prepared) = f.bound(&bad_life, prepared::accept);
    assert_eq!(prepared, None);
    assert_eq!(result["outcome"], "prep-failed", "{result}");
    assert_eq!(result["messages"], json!([]));
    assert_eq!(current_branch(&f), WRONG);
    assert_eq!(f.on_forge(CLAIMED), base_head);

    // 2. Checkout HEAD differs from ready.env.about.head: fails without switching or pushing.
    let other_head = "9".repeat(40);
    let wrong_head = mend_request(&other_head, None);
    let (result, _) = f.bound(&wrong_head, prepared::accept);
    assert_eq!(result["outcome"], "failed", "{result}");
    assert_eq!(result["messages"], json!([]));
    assert_eq!(result["round_end"]["head"], work_head, "{result}");
    assert_eq!(result["round_end"]["pushed"], false, "{result}");
    assert!(result["record"].get("forge_has").is_none(), "{result}");
    assert!(result["record"].get("owed_host").is_none(), "{result}");
    let refused = &result["failure"]["ready_refused"];
    assert_eq!(refused["head"], work_head, "{result}");
    let reason = refused["reason"].as_str().unwrap();
    assert!(
        reason.contains(&work_head) && reason.contains(&other_head),
        "{reason}"
    );
    assert_eq!(current_branch(&f), WRONG);
    assert_eq!(f.on_forge(CLAIMED), base_head);

    // 3. set-branch refusal after push: pushed=true, round_end.refusal set, no Ready.
    fs::write(
        f.root.join("set-branch-answer"),
        r#"{"code":"not-clean","error":"simulated set-branch failure"}"#,
    )
    .unwrap();
    let req = mend_request(&work_head, None);
    let (result, _) = f.bound(&req, prepared::accept);
    assert_eq!(result["outcome"], "failed", "{result}");
    assert_eq!(result["messages"], json!([]));
    assert_eq!(result["round_end"]["pushed"], true, "{result}");
    assert!(
        result["round_end"]["refusal"]
            .as_str()
            .unwrap()
            .contains("simulated set-branch failure"),
        "{result}"
    );
    assert_eq!(result["failure"]["ready_refused"]["head"], work_head);
    assert_eq!(f.on_forge(CLAIMED), work_head);
    fs::remove_file(f.root.join("set-branch-answer")).unwrap();
}

/// Recovery turns (`request.owed.writer`) on an existing mismatched tree retry `tree make`
/// without `create.branch` so setup/refresh runs cleanly and no false refresh-blocked prompt
/// warning is shown after the owed round end mends the branch.
#[test]
fn recovery_turn_on_mismatched_tree_mends_without_bogus_refresh_warning() {
    let (f, _base, work_head) = mismatched_fixture();
    let dead_turn = "20270102T091000Z-dead-writer";
    let dead_make = json!({
        "kind": "task",
        "task": {"repo": "demo", "issue": 12},
        "user": {"kind": "turn", "seat": {"kind": "worker", "role": "impl", "repo": "demo", "issue": 12}, "turn": dead_turn},
        "create": {"kind": "implement", "title": "Dead", "delivery": {"seq": 1, "stream_created": 1}}
    });
    let make_file = f.root.join("dead-make.json");
    fs::write(&make_file, dead_make.to_string()).unwrap();
    let (ok, made) = run_tree(
        &f,
        &["make", "--request", make_file.to_str().unwrap(), "--json"],
    );
    assert!(ok, "{made}");

    // Leave an active writer record and an uncommitted change from the dead turn.
    let work_path = f.src.parent().unwrap().join("work.json");
    let rec = json!({
        "branch": WRONG,
        "pushed": work_head,
        "active": [dead_turn, work_head],
        "stamp": {"seat": "impl-demo#12", "family": "claude", "model": "claude-opus-5-5"}
    });
    fs::write(&work_path, rec.to_string()).unwrap();
    fs::write(f.src.join("recovered.txt"), "from dead turn\n").unwrap();

    write_branch_doc(&f, CLAIMED, 0, Some(40));
    let mut req = assign();
    req.as_object_mut().unwrap().remove("create");
    req["flow"] = json!({"id": "stack", "rev": 1, "needs": []});
    req["owed"] = json!({"turn": "evt-dead-end", "writer": dead_turn});
    let (result, _) = f.bound(&req, prepared::accept);

    assert_eq!(result["owed_end"]["pushed"], true, "{result}");
    assert_claimed_ready(&f, &result);
    let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
    assert!(
        !prompt.contains("is not the tree's own"),
        "bogus refresh warning leaked into prompt: {prompt}"
    );
}

/// When `unsent_turn` refuses because the claimed branch diverged, `WithoutUnsent::commit`
/// removes `unsent` from `work.json` so replaying the order does not loop in `unsent_turn`.
#[test]
fn unsent_ready_refused_on_diverged_branch_clears_unsent_record() {
    let (f, base_head, _work_head) = mismatched_fixture();
    let mut req = assign();
    req.as_object_mut().unwrap().remove("create");
    req["flow"] = json!({"id": "stack", "rev": 1, "needs": []});
    let (first, _) = f.bound(&req, prepared::accept);
    assert_eq!(first["outcome"], "clean", "{first}");
    assert_eq!(f.run.runs().len(), 1);
    let head = first["round_end"]["head"].as_str().unwrap().to_owned();

    // Plant an unsent Ready for this exact order, then diverge CLAIMED and expose doc.forge.branch.
    let work_path = f.src.parent().unwrap().join("work.json");
    let mut journal: Value =
        serde_json::from_str(&fs::read_to_string(&work_path).unwrap()).unwrap();
    let order = journal["order"].clone();
    assert!(order.is_string(), "{journal}");
    journal["unsent"] = json!({
        "order": order,
        "build": {"unit": null, "os": null},
        "said": {"headline": "Saved headline.", "text": "Saved text."}
    });
    fs::write(&work_path, journal.to_string()).unwrap();

    let remote_head = diverge_claimed(&f, &base_head);
    write_branch_doc(&f, CLAIMED, 0, Some(40));

    let mut replay = req;
    replay["turn_id"] = json!("20270102T120000Z-host-a-impl-demo-12-1-2");
    let (result, _) = f.bound(&replay, prepared::accept);

    assert_eq!(result["outcome"], "failed", "{result}");
    assert_eq!(f.run.runs().len(), 1, "unsent_turn must not run a model");
    let refused = &result["failure"]["ready_refused"];
    assert_eq!(refused["head"], head, "{result}");
    let reason = refused["reason"].as_str().unwrap();
    assert!(
        reason.contains(&head) && reason.contains(&remote_head),
        "{reason}"
    );
    let after: Value = serde_json::from_str(&fs::read_to_string(&work_path).unwrap()).unwrap();
    assert!(
        after.get("unsent").is_none(),
        "unsent must be cleared after ready_refused: {after}"
    );
}
