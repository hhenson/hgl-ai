//! Section views (`rules show <section>`) and revision diffs (`rules diff`).
use super::*;
use hgl_ai_kit::command::Usage;

async fn cmd(ctx: &Ctx, args: &[&str]) -> anyhow::Result<hgl_ai_kit::command::Done> {
    let args: Vec<_> = args.iter().map(|a| (*a).to_owned()).collect();
    command::run(ctx.hub.as_ref(), &args, None).await
}

fn rev(reply: &Value) -> u64 {
    reply["revision"].as_u64().unwrap()
}

#[tokio::test]
async fn show_each_section_empty_populated_and_at_revision() {
    let ctx = with_model().await;
    let base = ctx.hub.doc_get(RULES).await.unwrap().unwrap().revision.0;

    for (section, key, empty_value, empty_text) in [
        ("ways", "ways", json!({}), "no ways of working"),
        ("schedules", "schedules", json!({}), "no schedules"),
        ("screen", "screen_rules", json!({}), "no screen rules"),
        ("mix", "mix", json!([]), "no mix rows"),
        ("repos", "repos", json!([]), "no repositories"),
        ("limits", "stall_limits", json!({}), "no stall limits"),
        ("deputy", "deputy", Value::Null, "no deputy"),
        (
            "holds",
            "dispatch_hold",
            json!({"next":0,"holds":[]}),
            "no dispatch hold",
        ),
    ] {
        let shown = cmd(&ctx, &["rules", "show", section]).await.unwrap();
        assert_eq!(shown.text, empty_text, "{section}");
        let mut expected = json!({"revision":base});
        expected[key] = empty_value;
        assert_eq!(shown.value, expected, "{section}");
    }

    let ways = json!({
        "short": {"text": "Short.", "roles": ["deputy", "all"], "thread": "c-1234abcd"}
    });
    ok(&ctx, &set("ways", "ways", ways.clone())).await;

    let schedules = fleet()["schedules"].clone();
    ok(&ctx, &set("schedules", "schedules", schedules.clone())).await;

    let mut r2 = fleet()["screen_rules"]["r2"].clone();
    r2["shadow_reason"] = json!("needs tuning");
    let mut r3 = fleet()["screen_rules"]["r3"].clone();
    r3["retired_at"] = json!("20261218T123000Z");
    let screen_rules = json!({
        "r1": fleet()["screen_rules"]["r1"],
        "r2": r2,
        "r3": r3,
    });
    ok(&ctx, &set("screen", "screen_rules", screen_rules.clone())).await;

    let mix = json!([
        {
            "role": "impl",
            "class": "standard",
            "models": [
                {"model": "m", "accounts": ["a"], "effort": "high"}
            ]
        }
    ]);
    ok(&ctx, &set("mix", "mix", mix.clone())).await;

    let repos = json!(["hgl_spec", "hgl-ai", "hgl_core"]);
    ok(&ctx, &set("repos", "repos", repos.clone())).await;

    let limits = json!({"turn_timeout": "2h", "min_free_gb": 200});
    ok(&ctx, &set("limits", "stall_limits", limits.clone())).await;

    let deputy = json!({
        "host": "host-a",
        "models": {
            "quick": {"model": "m", "accounts": ["a"], "effort": "medium"}
        },
        "default": "quick",
        "limits": {"task": 20},
        "decisions_issue": {"repo": "hgl-ai", "issue": 12}
    });
    ok(&ctx, &set("deputy", "deputy", deputy.clone())).await;

    let hold = json!({
        "id": 1,
        "host": "host-a",
        "reason": "maintenance",
        "by": "op",
        "at": "20261218T160000Z"
    });
    ok(&ctx, &set("hold", "dispatch_hold.1", hold.clone())).await;

    let restart_hold = json!({
        "id": 2,
        "host": "host-a",
        "reason": "kernel update",
        "by": "deploy",
        "at": "20261218T160500Z",
        "restart": true
    });
    let set_restart = set("restart", "dispatch_hold.2", restart_hold.clone());
    let latest = rev(&ok(&ctx, &set_restart).await);

    let ways_out = cmd(&ctx, &["rules", "show", "ways"]).await.unwrap();
    assert_eq!(ways_out.text, "short (deputy, all): Short. [c-1234abcd]");
    assert_eq!(ways_out.value, json!({"revision":latest,"ways":ways}));

    let sched_out = cmd(&ctx, &["rules", "show", "schedules"]).await.unwrap();
    assert_eq!(
        sched_out.text,
        concat!(
            "nightly: cron \"0 2 * * *\" (UTC) not_after=3600s grace=7200s (by owner at 20261206T120000Z)\n",
            "watch: every 300s not_after=300s grace=300s (by seat-ctl at 20261206T120000Z)"
        )
    );
    assert_eq!(
        sched_out.value,
        json!({"revision":latest,"schedules":schedules})
    );

    let screen_out = cmd(&ctx, &["rules", "show", "screen"]).await.unwrap();
    let screen_lines: Vec<_> = screen_out.text.lines().collect();
    assert_eq!(screen_lines.len(), 3);
    let r1_head = "r1 [shadow] review (ready, note; implementor)";
    let r2_head = "r2 [shadow: needs tuning] sendback (receipt, note; reviewer, architect)";
    let r3_head = "r3 [retired 20261218T123000Z] land-ask (receipt, note; reviewer, architect)";
    assert!(screen_lines[0].starts_with(r1_head));
    assert!(screen_lines[1].starts_with(r2_head));
    assert!(screen_lines[2].starts_with(r3_head));
    assert_eq!(
        screen_out.value,
        json!({"revision":latest,"screen_rules":screen_rules})
    );
    let alias = cmd(&ctx, &["rules", "show", "screen_rules"]).await;
    assert_eq!(alias.unwrap(), screen_out);

    let mix_out = cmd(&ctx, &["rules", "show", "mix"]).await.unwrap();
    assert_eq!(mix_out.text, "impl/standard: m@high [a]");
    assert_eq!(mix_out.value, json!({"revision":latest,"mix":mix}));

    let repos_out = cmd(&ctx, &["rules", "show", "repos"]).await.unwrap();
    assert_eq!(repos_out.text, "hgl_spec\nhgl-ai\nhgl_core");
    assert_eq!(repos_out.value, json!({"revision":latest,"repos":repos}));

    let limits_out = cmd(&ctx, &["rules", "show", "limits"]).await.unwrap();
    assert_eq!(limits_out.text, "min_free_gb: 200\nturn_timeout: 2h");
    assert_eq!(
        limits_out.value,
        json!({"revision":latest,"stall_limits":limits})
    );
    let alias = cmd(&ctx, &["rules", "show", "stall_limits"]).await;
    assert_eq!(alias.unwrap(), limits_out);

    let deputy_out = cmd(&ctx, &["rules", "show", "deputy"]).await.unwrap();
    assert_eq!(
        deputy_out.text,
        concat!(
            "deputy on host-a (default quick)\n",
            "  quick: m@medium [a]\n",
            "  limits: task=20\n",
            "  decisions_issue: hgl-ai#12"
        )
    );
    assert_eq!(deputy_out.value, json!({"revision":latest,"deputy":deputy}));

    let holds_out = cmd(&ctx, &["rules", "show", "holds"]).await.unwrap();
    assert_eq!(
        holds_out.text,
        concat!(
            "#1 every seat on host-a (except controller and deputy): maintenance (by op at 20261218T160000Z)\n",
            "#2 every seat on host-a (restart, including controller and deputy): kernel update (by deploy at 20261218T160500Z)"
        )
    );
    assert_eq!(
        holds_out.value,
        json!({"revision":latest,"dispatch_hold":{"next":3,"holds":[hold,restart_hold]}})
    );
    let alias = cmd(&ctx, &["rules", "show", "dispatch_hold"]).await;
    assert_eq!(alias.unwrap(), holds_out);

    // Historical revision view returns the earlier empty sections.
    let base_arg = base.to_string();
    let old_args = ["rules", "show", "repos", "--revision", &base_arg];
    let old_repos = cmd(&ctx, &old_args).await.unwrap();
    assert_eq!(old_repos.text, "no repositories");
    assert_eq!(old_repos.value, json!({"revision":base,"repos":[]}));

    // Whole document output remains unchanged.
    let whole = cmd(&ctx, &["rules", "show"]).await.unwrap();
    assert_eq!(whole.value["revision"], latest);
    assert_eq!(whole.value["document"], current(&ctx).await);

    // Unknown revision and unknown section fail cleanly.
    let bad_args = ["rules", "show", "repos", "--revision", "999"];
    let err = cmd(&ctx, &bad_args).await.unwrap_err();
    assert!(
        format!("{err:#}").contains("unknown rules revision"),
        "{err:#}"
    );
    let usage = cmd(&ctx, &["rules", "show", "bogus"]).await.unwrap_err();
    assert!(usage.is::<Usage>(), "{usage:#}");
}

#[tokio::test]
async fn show_views_escape_terminal_control_sequences() {
    let ctx = with_model().await;
    let mut rule = fleet()["screen_rules"]["r1"].clone();
    rule["when"] = json!("clear \x1b[2J screen");
    rule["shadow_reason"] = json!("reason \x1b[31mred");
    ok(&ctx, &set("screen", "screen_rules.r1", rule)).await;

    let deputy = json!({
        "host": "host-a",
        "models": {
            "quick": {"model": "m", "accounts": ["a"]},
            "bad\x1b[2J": {"model": "m", "accounts": ["a"]}
        },
        "default": "quick"
    });
    // Earlier versions stored such a name. A set refuses it now.
    let mut stored = ctx.hub.doc_get(RULES).await.unwrap().unwrap();
    stored.value["deputy"] = deputy;
    ctx.hub
        .doc_update(RULES, stored.value, stored.revision)
        .await
        .unwrap();

    let screen = cmd(&ctx, &["rules", "show", "screen"]).await.unwrap();
    assert!(!screen.text.contains('\x1b'), "{:?}", screen.text);
    assert!(screen.text.contains(r"\u{1b}[2J"), "{}", screen.text);
    assert!(screen.text.contains(r"\u{1b}[31mred"), "{}", screen.text);

    let deputy_out = cmd(&ctx, &["rules", "show", "deputy"]).await.unwrap();
    assert!(!deputy_out.text.contains('\x1b'), "{:?}", deputy_out.text);
    assert!(
        deputy_out.text.contains(r"bad\u{1b}[2J"),
        "{}",
        deputy_out.text
    );
}

#[tokio::test]
async fn diff_revisions_default_live_identical_and_unknown() {
    let (_, ctx) = fixture();
    store::apply(ctx.hub.as_ref(), store::Input::Initialize)
        .await
        .unwrap();
    let rev1 = ctx.hub.doc_get(RULES).await.unwrap().unwrap().revision.0;
    let rev2 = rev(&ok(&ctx, &set("e1", "tasks_in_hand", json!(4))).await);
    let rev3 = rev(&ok(&ctx, &set("e2", "repos", json!(["hgl-ai", "hgl-compiler"]))).await);
    let mut limits = current(&ctx).await["stall_limits"].clone();
    limits["turn_timeout"] = json!("3h");
    let rev4 = rev(&ok(&ctx, &set("e3", "stall_limits", limits)).await);
    let rev5 = rev(&ok(&ctx, &set("e4", "tasks_in_hand", Value::Null)).await);

    let r1 = rev1.to_string();
    let r2 = rev2.to_string();
    let r3 = rev3.to_string();
    let r4 = rev4.to_string();

    // Explicit FROM and TO across multiple edits.
    let explicit = cmd(&ctx, &["rules", "diff", &r1, &r4]).await.unwrap();
    assert_eq!(
        explicit.value,
        json!({
            "from": rev1,
            "to": rev4,
            "added": [
                {"key": "repos", "path": ["repos"], "value": ["hgl-ai", "hgl-compiler"]},
                {"key": "tasks_in_hand", "path": ["tasks_in_hand"], "value": 4}
            ],
            "removed": [],
            "changed": [
                {
                    "key": "stall_limits.turn_timeout",
                    "path": ["stall_limits", "turn_timeout"],
                    "from": "2h",
                    "to": "3h"
                }
            ]
        })
    );
    let text = &explicit.text;
    assert!(
        text.contains("+ repos: [\"hgl-ai\",\"hgl-compiler\"]"),
        "{text}"
    );
    assert!(text.contains("+ tasks_in_hand: 4"), "{text}");
    assert!(
        text.contains("~ stall_limits.turn_timeout: \"2h\" -> \"3h\""),
        "{text}"
    );

    // Default TO targets the current live revision (rev5).
    let live = cmd(&ctx, &["rules", "diff", &r2]).await.unwrap();
    assert_eq!(
        live.value,
        json!({
            "from": rev2,
            "to": rev5,
            "added": [
                {"key": "repos", "path": ["repos"], "value": ["hgl-ai", "hgl-compiler"]}
            ],
            "removed": [
                {"key": "tasks_in_hand", "path": ["tasks_in_hand"], "value": 4}
            ],
            "changed": [
                {
                    "key": "stall_limits.turn_timeout",
                    "path": ["stall_limits", "turn_timeout"],
                    "from": "2h",
                    "to": "3h"
                }
            ]
        })
    );
    assert!(live.text.contains("- tasks_in_hand: 4"), "{}", live.text);

    // Identical revision produces an empty diff.
    let same = cmd(&ctx, &["rules", "diff", &r3, &r3]).await.unwrap();
    let empty = json!({"from":rev3,"to":rev3,"added":[],"removed":[],"changed":[]});
    assert_eq!(same.value, empty);
    let none = format!("no differences between revision {rev3} and revision {rev3}");
    assert_eq!(same.text, none);

    // Revert back to rev1: distinct revisions with identical documents produce an empty diff.
    let rev6 = rev(&ok(&ctx, &revert("back", &json!(rev1))).await);
    let r6 = rev6.to_string();
    let reverted = cmd(&ctx, &["rules", "diff", &r1, &r6]).await.unwrap();
    let empty = json!({"from":rev1,"to":rev6,"added":[],"removed":[],"changed":[]});
    assert_eq!(reverted.value, empty);
    let none = format!("no differences between revision {rev1} and revision {rev6}");
    assert_eq!(reverted.text, none);

    // Unknown revision numbers fail cleanly for FROM, TO, 0, and identical unknown revisions.
    for args in [
        &["rules", "diff", "999"][..],
        &["rules", "diff", &r1, "999"][..],
        &["rules", "diff", "0"][..],
        &["rules", "diff", "999", "999"][..],
    ] {
        let err = cmd(&ctx, args).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("unknown rules revision"),
            "{args:?}: {err:#}"
        );
    }
}

#[tokio::test]
async fn diff_preserves_path_segments_for_dotted_ids() {
    let (_, ctx) = fixture();
    let init = json!({
        "a": {"text": "old", "roles": ["all"]},
        "a.text": {"text": "dotted", "roles": ["all"]}
    });
    let rev1 = rev(&ok(&ctx, &set("w1", "ways", init)).await);
    ok(
        &ctx,
        &set("w2", "ways.a", json!({"text": "new", "roles": ["all"]})),
    )
    .await;
    let rev2 = rev(&ok(&ctx, &set("w3", "ways.a.text", Value::Null)).await);

    let r1 = rev1.to_string();
    let r2 = rev2.to_string();
    let diff = cmd(&ctx, &["rules", "diff", &r1, &r2]).await.unwrap();
    assert_eq!(
        diff.value["changed"],
        json!([{
            "key": "ways.a.text",
            "path": ["ways", "a", "text"],
            "from": "old",
            "to": "new"
        }])
    );
    assert_eq!(
        diff.value["removed"],
        json!([{
            "key": r"ways.a\.text",
            "path": ["ways", "a.text"],
            "value": {"text": "dotted", "roles": ["all"]}
        }])
    );
    assert!(diff.text.contains(r"- ways.a\.text: "), "{}", diff.text);
    assert!(
        diff.text.contains("~ ways.a.text: \"old\" -> \"new\""),
        "{}",
        diff.text
    );
}

#[tokio::test]
async fn diff_redacts_sensitive_values_and_keys_in_text_and_json() {
    let (_, ctx) = fixture();
    let home = ["/", "home", "/alice/cred.pem"].concat();
    let rev0 = rev(&ok(&ctx, &set("w0", "tasks_in_hand", json!(1))).await);
    let w1 = set(
        "w1",
        "ways",
        json!({
            "a": {"text": "use token=oldsecret123", "roles": ["all"]},
            "github_pat_1234567890abcdef": {"text": "keep", "roles": ["all"]}
        }),
    );
    let rev1 = rev(&ok(&ctx, &w1).await);
    let w2 = set(
        "w2",
        "ways.a",
        json!({"text": "use token=newsecret456", "roles": ["all"]}),
    );
    ok(&ctx, &w2).await;
    let w3 = set(
        "w3",
        "ways.b",
        json!({"text": format!("github_pat_9876543210fedcba {home}"), "roles": ["deputy"]}),
    );
    ok(&ctx, &w3).await;
    let w4 = set(
        "w4",
        "ways.token=keysecret88",
        json!({"text": "keep", "roles": ["all"]}),
    );
    ok(&ctx, &w4).await;
    let w5 = set(
        "w5",
        "ways.token=keysecret99",
        json!({"text": "keep", "roles": ["all"]}),
    );
    let rev2 = rev(&ok(&ctx, &w5).await);
    let rev3 = rev(&ok(&ctx, &set("w6", "ways.a", Value::Null)).await);

    let r0 = rev0.to_string();
    let r1 = rev1.to_string();
    let r2 = rev2.to_string();
    let r3 = rev3.to_string();

    // Adding the entire `ways` section redacts nested secret-bearing keys too.
    let whole = cmd(&ctx, &["rules", "diff", &r0, &r1]).await.unwrap();
    let whole_json = serde_json::to_string(&whole.value).unwrap();
    for leak in ["oldsecret123", "github_pat_"] {
        assert!(!whole.text.contains(leak), "text leaked {leak}");
        assert!(!whole_json.contains(leak), "json leaked {leak}");
    }
    assert_eq!(
        whole.value["added"],
        json!([{
            "key": "ways",
            "path": ["ways"],
            "value": {
                "a": {"text": "use [redacted]", "roles": ["all"]},
                "[redacted]": {"text": "keep", "roles": ["all"]}
            }
        }])
    );

    // Adding a secret-bearing key into an existing map redacts Entry.key and Entry.path.
    let step1 = cmd(&ctx, &["rules", "diff", &r1, &r2]).await.unwrap();
    let step1_json = serde_json::to_string(&step1.value).unwrap();
    for leak in [
        "oldsecret123",
        "newsecret456",
        "github_pat_",
        "keysecret88",
        "keysecret99",
        "alice",
    ] {
        assert!(
            !step1.text.contains(leak),
            "text leaked {leak}: {}",
            step1.text
        );
        assert!(
            !step1_json.contains(leak),
            "json leaked {leak}: {step1_json}"
        );
    }
    assert_eq!(
        step1.value["changed"],
        json!([{
            "key": "ways.a.text",
            "path": ["ways", "a", "text"],
            "from": "use [redacted]",
            "to": "use [redacted]"
        }])
    );
    assert_eq!(
        step1.value["added"],
        json!([
            {
                "key": "ways.b",
                "path": ["ways", "b"],
                "value": {"text": "[redacted] [redacted]", "roles": ["deputy"]}
            },
            {
                "key": "ways.[redacted]#2",
                "path": ["ways", "[redacted]#2"],
                "value": {"text": "keep", "roles": ["all"]}
            },
            {
                "key": "ways.[redacted]#3",
                "path": ["ways", "[redacted]#3"],
                "value": {"text": "keep", "roles": ["all"]}
            }
        ])
    );

    let step2 = cmd(&ctx, &["rules", "diff", &r2, &r3]).await.unwrap();
    let step2_json = serde_json::to_string(&step2.value).unwrap();
    assert!(!step2.text.contains("newsecret456"), "{}", step2.text);
    assert!(!step2_json.contains("newsecret456"), "{step2_json}");
    assert_eq!(
        step2.value["removed"],
        json!([{
            "key": "ways.a",
            "path": ["ways", "a"],
            "value": {"text": "use [redacted]", "roles": ["all"]}
        }])
    );
}
