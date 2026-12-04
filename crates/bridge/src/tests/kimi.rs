use super::*;

fn kimi_harness() -> H {
    let mut h = harness();
    let home = h.root.join(".kimi-code");
    std::fs::create_dir_all(home.join("credentials")).unwrap();
    std::fs::write(
        home.join("config.toml"),
        "[providers.\"managed:kimi-code\".oauth]\nstorage = \"file\"\nkey = \"oauth/kimi-code\"\n",
    )
    .unwrap();
    // Authentication preflight succeeds. Usage collection has no access token and
    // exits before making any request.
    std::fs::write(
        home.join("credentials/kimi-code.json"),
        r#"{"refresh_token":"fixture"}"#,
    )
    .unwrap();
    let kimi = hgl_ai_config::usage::KimiUsage {
        managed: "managed:kimi-code".into(),
        default_region: "mainland".into(),
        regions: vec![hgl_ai_config::usage::KimiRegion {
            name: "mainland".into(),
            base: "https://api.kimi.example.test/coding/v1".into(),
            oauth_host: None,
        }],
    };
    h.cfg.usage.kimi = Some(kimi.clone());
    // The harness rebuilt the usage sources before this test attached the
    // configuration: carry it into the bridge's credential preflight too.
    h.opts.usage_sources = h.opts.usage_sources.clone().with_kimi(Some(kimi));
    h.cfg.seats[0].binding = Binding {
        profile: None,
        runtime: Runtime::Kimi,
        family: None,
        tier: Some(Tier::Frontier),
        model: None,
        effort: Some("high".into()),
    };
    h
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn kimi_print_turn_resumes_after_bridge_restart() {
    let h = kimi_harness();
    h.script(
        "kimi",
        &format!(
            r#"
test "$KIMI_MODEL_THINKING_EFFORT" = high || exit 8
test ! -s "$d/stdin" || exit 8
for arg; do
    case "$arg" in
        --prompt=*) printf '%s' "${{arg#--prompt=}}" > "$d/prompt" ;;
    esac
done
test -s "$d/prompt" || exit 8
if [ "$n" = 1 ]; then
    while [ ! -f "$C/release" ]; do sleep 0.02; done
fi
cat '{}'
"#,
            fixture("kimi-ok.jsonl")
        ),
    );
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 12, "[claude] Assign: demo#12 Twelve"),
    );
    let task = h.work().join("w1/demo-12");
    eventually("Kimi process has read its prompt", || {
        h.calls.join("kimi/1/prompt").exists()
    })
    .await;
    assert!(FileLock::turn(&task.join("turn.lock")).unwrap().is_none());
    std::fs::write(h.calls.join("kimi/release"), "").unwrap();
    eventually("Kimi assign acked", || h.bus.events(a) == [Ev::Ack]).await;
    stop(tx, j).await;

    let saved = hgl_ai_tree::read_task(&task).unwrap();
    assert_eq!(saved.sessions["kimi"], "session_fixture");
    assert_eq!(saved.families, [Family::Kimi]);
    let first = &h.calls("kimi")[0];
    assert_eq!(first.cwd, task.join("src").display().to_string());
    assert!(
        first
            .args
            .windows(2)
            .any(|w| w == ["-m", "kimi-test/frontier"])
    );
    assert!(!first.args.iter().any(|arg| arg.starts_with("--session=")));
    let prompt = std::fs::read_to_string(h.calls.join("kimi/1/prompt")).unwrap();
    assert!(prompt.contains("[claude] Assign: demo#12 Twelve"));
    assert!(prompt.ends_with('\n'));

    let (tx, j) = h.start(&["w1"]);
    let q = h.bus.push(
        "w1",
        note(Kind::Question, "w1", 12, "[claude] Question: continue?"),
    );
    eventually("resumed Kimi question acked", || {
        h.bus.events(q) == [Ev::Ack]
    })
    .await;
    stop(tx, j).await;
    let calls = h.calls("kimi");
    assert_eq!(calls.len(), 2);
    assert!(
        calls[1]
            .args
            .iter()
            .any(|a| a == "--session=session_fixture")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn kimi_seat_without_usage_kimi_refuses_to_start() {
    let mut h = kimi_harness();
    // A bridge with a Kimi seat and no [usage.kimi] reports the seat not
    // signed in and dead-letters its turns (hgl-ai#942): refuse to start.
    h.cfg.usage.kimi = None;
    h.opts.usage_sources = h.opts.usage_sources.clone().with_kimi(None);
    let (_tx, j) = h.start(&["w1"]);
    let err = tokio::time::timeout(Duration::from_secs(15), j)
        .await
        .expect("the bridge refuses to start")
        .expect("the bridge task joins")
        .expect_err("a Kimi seat without [usage.kimi]");
    let msg = err.to_string();
    assert!(msg.contains("[usage.kimi]"), "{msg}");
    assert!(msg.contains("w1"), "{msg}");
    assert!(msg.contains("not signed in"), "{msg}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn kimi_print_quota_refusal_uses_the_next_binding() {
    let h = kimi_harness();
    h.script("kimi", &format!(
        "cat '{}'; printf '%s\\n' 'error: failed to run prompt: provider.rate_limit: fixture secret' 'See log: hidden' >&2; exit 1",
        fixture("kimi-quota.synthetic.jsonl")
    ));
    h.script("agy", &format!("cat '{}'", fixture("agy-ok.jsonl")));
    let (tx, j) = h.start(&["w1"]);
    let a = h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 13, "[claude] Assign: demo#13 Thirteen"),
    );
    eventually("Kimi fallback acked", || h.bus.events(a) == [Ev::Ack]).await;
    stop(tx, j).await;
    assert_eq!(h.calls("kimi").len(), 1);
    assert_eq!(h.calls("agy").len(), 1);
    let task = hgl_ai_tree::read_task(&h.work().join("w1/demo-13")).unwrap();
    assert_eq!(task.families, [Family::Claude]);
    assert!(!task.sessions.contains_key("kimi"));
    assert_eq!(h.bus.sent_containing("Kimi quota refusal").len(), 1);
    assert!(h.bus.sent_containing("fixture secret").is_empty());
}
