//! `hgl-ai review policy` against a live hub (hgl-ai#2526, comment 90732 section 6).

use super::*;
use hgl_ai_proto::review_facts::Fact;
use hgl_ai_proto::review_policy::{KEY, PolicyDoc, revision_key};

const ONE: &str = "[[rule]]\nid = \"any\"\n[[rule.path]]\nid = \"one\"\n\
                   [[rule.path.stage]]\nid = \"review\"\nproof = [\"stamp\"]\nmain = \"any\"\n";

fn text(proof: &str) -> String {
    ONE.replace("\"stamp\"", &format!("\"{proof}\""))
}

fn policy_file(hub: &Hub, name: &str, text: &str) -> String {
    let f = hub.dir.0.join(name);
    std::fs::write(&f, text).unwrap();
    f.display().to_string()
}

fn set(hub: &Hub, file: &str, reason: &str, extra: &[&str]) -> Command {
    let mut c = hub.cmd(&[
        "review", "policy", "set", "--file", file, "--reason", reason, "--author", "owner",
    ]);
    c.args(extra).stdin(Stdio::null());
    c
}

async fn current(bus: &Bus) -> Option<PolicyDoc> {
    let e = bus.state_get(KEY).await.unwrap()?;
    Some(PolicyDoc::parse(&e.value).unwrap())
}

async fn decisions(bus: &Bus, revision: u64) -> usize {
    let log = bus
        .state_get(KEY_DECISIONS)
        .await
        .unwrap()
        .map(|e| e.value)
        .unwrap_or_default();
    let tag = format!("{KEY} r{revision} ");
    log.lines().filter(|l| l.starts_with(&tag)).count()
}

/// Only the credential that writes `controller.runbook` writes the policy; the hub
/// refuses the seat, the controller and the console, on both hub layouts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_policy_set_is_refused_to_every_role_but_the_runbook_writer() {
    for accounts in [false, true] {
        let mut registry = Registry::default();
        let admin = registry.issue("test-admin", HubRole::Admin, false).unwrap();
        let lander = registry
            .issue("test-lander", HubRole::Lander, false)
            .unwrap();
        let seat = registry.issue("test-seat", HubRole::Seat, false).unwrap();
        let controller = registry
            .issue("test-controller", HubRole::Controller, false)
            .unwrap();
        let console = registry
            .issue("test-console", HubRole::Console, false)
            .unwrap();
        let auth = if accounts {
            Auth::Accounts(&registry)
        } else {
            Auth::Users(&registry)
        };
        let Some(hub) = Hub::start_users("review-policy", &seat, &auth) else {
            return;
        };
        let cred = |name: &str, credential: &str| {
            let f = hub.dir.0.join(format!("{name}.cred"));
            std::fs::write(&f, credential).unwrap();
            f
        };
        let admin_cred = cred("admin", &admin);
        ok(&hub
            .cmd(&["init"])
            .env("HGL_AI_HUB_CREDENTIAL", &admin_cred)
            .output()
            .unwrap());
        let admin_bus = Bus::connect_with(&hub.url, parse_credential(&admin).unwrap())
            .await
            .unwrap();
        let file = policy_file(&hub, "policy.toml", ONE);
        for (name, credential) in [
            ("seat", &seat),
            ("controller", &controller),
            ("console", &console),
        ] {
            let o = set(&hub, &file, "not mine", &[])
                .env("HGL_AI_HUB_CREDENTIAL", cred(name, credential))
                .output()
                .unwrap();
            assert!(!o.status.success(), "{accounts} {name}: {}", out(&o));
            assert!(
                err(&o).contains("may not publish"),
                "{accounts} {name}: {}",
                err(&o)
            );
            assert!(
                current(&admin_bus).await.is_none(),
                "{accounts} {name} wrote the policy"
            );
            assert!(
                admin_bus
                    .state_get(&revision_key(1))
                    .await
                    .unwrap()
                    .is_none()
            );
            assert_eq!(decisions(&admin_bus, 1).await, 0, "{accounts} {name}");
        }
        let lander_cred = cred("lander", &lander);
        let o = set(&hub, &file, "first policy", &["--thread", "q-2526"])
            .env("HGL_AI_HUB_CREDENTIAL", &lander_cred)
            .output()
            .unwrap();
        assert_eq!(ok(&o).trim(), "published revision 1", "{accounts}");
        let doc = current(&admin_bus).await.unwrap();
        assert_eq!(
            (doc.revision, doc.text.as_str(), doc.thread.as_deref()),
            (1, ONE, Some("q-2526"))
        );
        assert_eq!(
            admin_bus
                .state_get(&revision_key(1))
                .await
                .unwrap()
                .unwrap()
                .value,
            doc.to_json()
        );
        assert_eq!(decisions(&admin_bus, 1).await, 1, "{accounts}");
        // Every role that judges reads it.
        let shown = ok(&hub
            .cmd(&["review", "policy", "show"])
            .env("HGL_AI_HUB_CREDENTIAL", cred("seat", &seat))
            .output()
            .unwrap());
        assert!(shown.contains("in force: yes"), "{shown}");
        assert!(shown.contains("thread: q-2526"), "{shown}");
    }
}

/// PC-11: two `set`s at one revision race; one wins and the other is refused by revision.
/// PC-10: a write stopped between its archive and the current key is finished by the
/// same `set`. `show`, `log` and `revert` on three revisions; a current document unlike
/// its archive is not readable.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn of_two_review_policy_sets_at_one_revision_one_wins() {
    let Some(hub) = Hub::start("review-policy-race") else {
        return;
    };
    ok(&hub.run(&["init"]));
    let bus = Bus::connect_url(&hub.url, Some(hub.token())).await.unwrap();
    let one = policy_file(&hub, "one.toml", ONE);
    ok(&set(&hub, &one, "first", &[]).output().unwrap());
    assert_eq!(
        out(&set(&hub, &one, "again", &[]).output().unwrap()).trim(),
        "unchanged: revision 1 already has this text"
    );
    let bad = policy_file(&hub, "bad.toml", "[[rule]]\nid = \"empty\"\n");
    let o = set(&hub, &bad, "no review", &[]).output().unwrap();
    assert_eq!(o.status.code(), Some(1), "{}", err(&o));
    assert!(err(&o).contains("has 1 to 8 paths"), "{}", err(&o));

    let texts = [text("key"), text("sender")];
    let files = [
        policy_file(&hub, "a.toml", &texts[0]),
        policy_file(&hub, "b.toml", &texts[1]),
    ];
    let racers: Vec<Child> = files
        .iter()
        .map(|f| {
            set(&hub, f, "race", &["--if-revision", "1"])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    let outputs: Vec<Output> = racers
        .into_iter()
        .map(|c| c.wait_with_output().unwrap())
        .collect();
    let codes: Vec<_> = outputs.iter().map(|o| o.status.code()).collect();
    let winner = codes.iter().position(|c| *c == Some(0)).unwrap_or_else(|| {
        panic!(
            "no winner: {:?}",
            outputs.iter().map(err).collect::<Vec<_>>()
        )
    });
    let lost = err(&outputs[1 - winner]);
    assert_eq!(codes[1 - winner], Some(3), "{lost}");
    assert!(lost.contains("revision"), "{lost}");
    let doc = current(&bus).await.unwrap();
    assert_eq!((doc.revision, &doc.text), (2, &texts[winner]));
    assert_eq!(
        bus.state_get(&revision_key(2))
            .await
            .unwrap()
            .unwrap()
            .value,
        doc.to_json()
    );
    assert!(bus.state_get(&revision_key(3)).await.unwrap().is_none());
    assert_eq!(decisions(&bus, 2).await, 1);
    // The loser, again: refused by name.
    let o = set(&hub, &files[1 - winner], "race", &["--if-revision", "1"])
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(3));
    assert!(
        err(&o).contains("review.policy is at revision 2, not 1"),
        "{}",
        err(&o)
    );

    // Revert republishes an earlier text as the next revision.
    let o = hub.run(&[
        "review", "policy", "revert", "1", "--reason", "back", "--author", "owner",
    ]);
    assert_eq!(ok(&o).trim(), "published revision 3");
    let doc = current(&bus).await.unwrap();
    assert_eq!(
        (doc.revision, doc.text.as_str(), doc.reason.as_str()),
        (3, ONE, "back")
    );
    let log = ok(&hub.run(&["review", "policy", "log"]));
    let revs: Vec<&str> = log.lines().map(|l| l.split(' ').next().unwrap()).collect();
    assert_eq!(revs, ["r3", "r2", "r1"], "{log}");

    // A dry run validates and writes nothing.
    let o = set(&hub, &files[0], "try", &["--dry-run"])
        .output()
        .unwrap();
    assert_eq!(
        ok(&o).trim(),
        "dry run: would write revision 4 (published); wrote nothing"
    );
    assert_eq!(current(&bus).await.unwrap().revision, 3);
    assert!(bus.state_get(&revision_key(4)).await.unwrap().is_none());

    // A write stopped between its archive and the current key: revision 3 stays in
    // force, and only the same text finishes revision 4.
    let mut next = doc.clone();
    next.revision = 4;
    next.text = texts[0].clone();
    next.reason = "stopped".into();
    let identity = bus.state_identity().await.unwrap();
    bus.review_policy_cas(&revision_key(4), &next.to_json(), 0, identity)
        .await
        .unwrap();
    let shown = ok(&hub.run(&["review", "policy", "show"]));
    assert!(
        shown.starts_with("revision 3 ") && shown.contains("in force: yes"),
        "{shown}"
    );
    let o = set(&hub, &one, "other", &[]).output().unwrap();
    assert_eq!(o.status.code(), Some(3));
    assert!(
        err(&o).contains("revision 4 is archived but not current"),
        "{}",
        err(&o)
    );
    // A pinned writer with the same text and another reason did not write revision 4:
    // it is refused by revision, and nothing moves.
    let o = set(&hub, &files[0], "pinned", &["--if-revision", "3"])
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(3), "{}", err(&o));
    assert!(
        err(&o).contains("review.policy revision 4 is archived by another set"),
        "{}",
        err(&o)
    );
    assert_eq!(current(&bus).await.unwrap().revision, 3);
    assert_eq!(decisions(&bus, 4).await, 0);
    let o = set(&hub, &files[0], "resume", &[]).output().unwrap();
    assert_eq!(ok(&o).trim(), "finished revision 4");
    assert_eq!(current(&bus).await.unwrap(), next);
    assert_eq!(decisions(&bus, 4).await, 1);
    assert!(ok(&hub.run(&["review", "policy", "show"])).contains("in force: yes"));
    let r2 = ok(&hub.run(&["--json", "review", "policy", "show", "--revision", "2"]));
    assert_eq!(PolicyDoc::parse(r2.trim()).unwrap().text, texts[winner]);

    // A current document that differs from its archive is not readable: `show` says so,
    // the judge reads `missing`, and `set` refuses the base.
    let mut edited = next.clone();
    edited.reason = "edited in place".into();
    bus.state_put(KEY, &edited.to_json()).await.unwrap();
    let shown = ok(&hub.run(&["review", "policy", "show"]));
    assert!(
        shown.contains("in force: no (review.policy revision 4 differs from review.policy.r4)"),
        "{shown}"
    );
    let value = bus.state_get(KEY).await.unwrap().unwrap().value;
    let kept = bus
        .state_get(&revision_key(4))
        .await
        .unwrap()
        .map(|e| e.value);
    let served = hgl_ai_proto::review_policy::served(Some(&value), |_| kept);
    let change = hgl_ai_proto::review_facts::Change {
        repo: Fact::Known("hgl-ai".into()),
        authors: Fact::Known(vec!["claude".into()]),
        contributors: Fact::Known(vec!["w1".into()]),
        signers: Fact::Known(vec![]),
        class: Fact::Known("standard".into()),
        risk: Fact::Known("low".into()),
        last_finding: Fact::Known(None),
    };
    let j =
        hgl_ai_proto::review_judge::judge(served.as_ref().map_err(String::as_str), &change, &[]);
    assert_eq!(
        j.to_string(),
        "missing: review policy not readable (review.policy revision 4 differs from review.policy.r4)"
    );
    let o = set(&hub, &one, "on a bad base", &[]).output().unwrap();
    assert_eq!(o.status.code(), Some(3));
    assert!(err(&o).contains("differs from its archive"), "{}", err(&o));

    // A history key holding another revision's document is unreadable to every read.
    bus.review_policy_cas(&revision_key(6), &next.to_json(), 0, identity)
        .await
        .unwrap();
    let o = hub.run(&["review", "policy", "show", "--revision", "6"]);
    assert_ne!(o.status.code(), Some(0));
    assert!(
        err(&o).contains("review.policy.r6 holds revision 4, not 6"),
        "{}",
        err(&o)
    );
    let o = hub.run(&["review", "policy", "log"]);
    assert_eq!(o.status.code(), Some(1), "{}", err(&o));
    let log = out(&o);
    assert!(
        log.starts_with("r6 unreadable: review.policy.r6 holds revision 4, not 6\nr4 "),
        "{log}"
    );
    // In JSON every line is a record; the unreadable one names its revision and why.
    let o = hub.run(&["--json", "review", "policy", "log"]);
    assert_eq!(o.status.code(), Some(1), "{}", err(&o));
    let records: Vec<serde_json::Value> = out(&o)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{l}: {e}")))
        .collect();
    assert_eq!(
        records[0],
        serde_json::json!({"revision": 6,
            "unreadable": "review.policy.r6 holds revision 4, not 6"})
    );
    let revs: Vec<u64> = records
        .iter()
        .map(|r| r["revision"].as_u64().unwrap())
        .collect();
    assert_eq!(revs, [6, 4, 3, 2, 1]);
    assert!(
        records[1..].iter().all(|r| r["author"] == "owner"),
        "{records:?}"
    );
    // Revision 0 names no history: a revision 1 document there is not read.
    let mut zero = next.clone();
    zero.revision = 1;
    bus.state_put("review.policy.r0", &zero.to_json())
        .await
        .unwrap();
    for args in [
        &["review", "policy", "show", "--revision", "0"][..],
        &[
            "review", "policy", "revert", "0", "--reason", "back", "--author", "owner",
        ],
    ] {
        let o = hub.run(args);
        assert_eq!(o.status.code(), Some(2), "{args:?}: {}", err(&o));
    }
    assert_eq!(current(&bus).await.unwrap().revision, 4);
    let o = hub.run(&[
        "review", "policy", "revert", "6", "--reason", "back", "--author", "owner",
    ]);
    assert_ne!(o.status.code(), Some(0));
    assert!(err(&o).contains("holds revision 4, not 6"), "{}", err(&o));
}
