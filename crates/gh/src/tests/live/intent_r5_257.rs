//! r5's 26 reproducing probes on hgl-ai#257 (review 6102157981), each turned to assert the
//! fixed rule, named by finding (`f1` to `f16`). Against a live hub, GitHub scripted (and
//! the real `gh` against loopback for pagination, f11).

use super::*;

/// A pin source's record finished but for the pins: merged at `MERGE`, every step done,
/// `PINS` marked when `marked`.
fn owing(head: &str, marked: bool) -> Progress {
    let mut p = Progress::recorded(head, Some(MERGE));
    p.pins = true;
    for s in crate::intent::STEPS {
        p.mark(s);
    }
    if marked {
        p.mark(crate::progress::PINS);
    }
    p
}

async fn rec(b: &Bus, repo: &str, n: u64) -> Option<Progress> {
    crate::progress::read(b, repo, n).await.unwrap()
}

fn sub(sha: &str) -> String {
    format!("{{\"type\":\"submodule\",\"sha\":\"{sha}\"}}")
}

#[tokio::test]
async fn stop_before_final_pin_purge_ack_keeps_the_completed_landing() {
    use crate::lock::{self, LeaseRelease, PurgeAck};
    use std::sync::Arc;
    use tokio::sync::oneshot;

    let Some(h) = hub() else { return };
    let b = Arc::new(bus(&h).await);
    let s = settings();
    let source = "hgl-compiler";
    for expected in [LeaseRelease::Released, LeaseRelease::Unconfirmed] {
        crate::progress::put_for_test(&b, source, 7, &owing(HEAD, false))
            .await
            .unwrap();
        let gh = pins_current_gh(60, MERGE);
        let opts = land::LandOpts::default();
        let (landing, release) = lock::drain_on_exit(b.clone(), Duration::from_secs(30), async {
            let (purged, mut stop) = oneshot::channel();
            let (ack, reply) = oneshot::channel();
            lock::delay_purge_ack(PurgeAck {
                holder: lock::holder(&s, &format!("pins sync: discharge {source}")),
                purged,
                ack: reply,
            });
            let work = Box::pin(land::land(&gh, &s, &b, source, 7, HEAD, &opts));
            let Ok(result) = crate::gate::interruptible(work, &mut stop).await else {
                panic!("the purge wait lost the pin result");
            };
            let landing = result.unwrap();
            assert_eq!(
                landing.outcome.kind(),
                G::Resumed,
                "{}",
                landing.outcome.line
            );
            assert!(landing.after.iter().any(|l| l.starts_with("pins current")));
            assert!(rec(&b, source, 7).await.is_none());
            stop.await.unwrap();
            ack.send(expected).unwrap();
            landing
        })
        .await;
        assert_eq!(landing.outcome.head(), HEAD);
        assert_eq!(release, expected);
    }
}

/// f1: a source's fence moved during the evidence read (two paths follow it): the fenced
/// mark is the sync's error at once; the record is neither marked nor deleted, and the
/// source is visited once.
#[tokio::test]
async fn f1_a_fenced_discharge_stops_the_sync() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    let mut same = s.pins[0].clone();
    same.path = "second-pin".into();
    s.pins.push(same);
    let p = owing(HEAD, false);
    crate::progress::put_for_test(&b, "hgl-compiler", 8, &p)
        .await
        .unwrap();
    let gh =
        pins_current_gh(60, MERGE).on("hgl-project/contents/second-pin", &sub(&"c".repeat(40)));
    let mut gh = Interfere::new(gh, bus(&h).await, "hgl-compiler/compare/");
    gh.record = Some(("hgl-compiler", 9, Progress::intent(HEAD)));
    let r = Box::pin(crate::pins::sync(
        &gh,
        &s,
        Some(&b),
        &Default::default(),
        false,
    ))
    .await;
    assert!(gh.fired());
    assert!(matches!(r, Err(Error::LeaseLost(_))), "{r:?}");
    assert_eq!(rec(&b, "hgl-compiler", 8).await, Some(p));
}

/// f1: with two sources, the first one's fenced mark stops the sync before the second is
/// written.
#[tokio::test]
async fn f1_a_fenced_discharge_writes_no_other_source() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    let mut beta = s.pins[0].clone();
    beta.repo = Some("beta".into());
    beta.path = "beta".into();
    s.pins.push(beta);
    let p = owing(HEAD, false);
    for repo in ["hgl-compiler", "beta"] {
        crate::progress::put_for_test(&b, repo, 8, &p)
            .await
            .unwrap();
    }
    let gh = pins_current_gh(60, MERGE)
        .on("hgl-project/contents/beta", &sub(&"c".repeat(40)))
        .on("beta/compare/", "{\"status\":\"ahead\"}");
    let mut gh = Interfere::new(gh, bus(&h).await, "hgl-compiler/compare/");
    gh.record = Some(("hgl-compiler", 9, Progress::intent(HEAD)));
    let r = Box::pin(crate::pins::sync(
        &gh,
        &s,
        Some(&b),
        &Default::default(),
        false,
    ))
    .await;
    assert!(gh.fired());
    assert!(matches!(r, Err(Error::LeaseLost(_))), "{r:?}");
    assert_eq!(rec(&b, "hgl-compiler", 8).await, Some(p.clone()));
    assert_eq!(rec(&b, "beta", 8).await, Some(p), "beta not written");
}

/// f1: a failed checkpoint during the discharge is the sync's error, not Current.
#[tokio::test]
async fn f1_a_failed_discharge_is_not_current() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let p = owing(HEAD, false);
    crate::progress::put_for_test(&b, "hgl-compiler", 8, &p)
        .await
        .unwrap();
    fault(&b, "step", true).await;
    let r = crate::pins::sync(
        &pins_current_gh(60, MERGE),
        &settings(),
        Some(&b),
        &Default::default(),
        false,
    )
    .await;
    assert!(r.is_err(), "{r:?}");
    assert_eq!(rec(&b, "hgl-compiler", 8).await, Some(p));
}

/// f2: the row-2 delete after a refusal (HTTP 429) fails at the store: that failure is the
/// error, and no second merge request is sent under the same lock.
#[tokio::test]
async fn f2_a_failed_delete_sends_no_second_request() {
    let Some((h, b, s)) = setup().await else {
        return;
    };
    let info: serde_json::Value =
        serde_json::from_str(&js_api(&h.url, "$JS.API.STREAM.INFO.KV_HGL_STATE", "")).unwrap();
    let mut conf = info["config"].clone();
    conf["allow_rollup_hdrs"] = false.into();
    let update = js_api(
        &h.url,
        "$JS.API.STREAM.UPDATE.KV_HGL_STATE",
        &conf.to_string(),
    );
    assert!(!update.contains("\"error\""), "{update}");
    let gh = scripted(
        answer(false, "", "gh: second refusal (HTTP 422)"),
        None,
        &open(),
    );
    gh.rules.lock().unwrap().insert(
        0,
        (
            "pulls/7/merge-async --input".into(),
            answer(false, "", "gh: first refusal (HTTP 429)"),
            true,
        ),
    );
    let mut o = opts(Lander::Controller);
    o.timeout = Duration::from_secs(5);
    o.interval = Duration::from_millis(5);
    let r = land::land(&gh, &s, &b, "alpha", 7, HEAD, &o).await;
    assert!(r.is_err(), "{:?}", r.map(|l| l.outcome.line));
    assert_eq!(posts(&gh, "merge-async"), 1, "{:?}", gh.calls());
    assert!(record(&b).await.is_some(), "the intent kept");
}

/// f2: a step mark fenced after the merge is PARTIAL naming the lost lock, not "run the
/// same command again".
#[tokio::test]
async fn f2_a_fenced_mark_after_the_merge_names_the_lost_lock() {
    let Some((h, b, s)) = setup().await else {
        return;
    };
    let mut p = Progress::recorded(HEAD, Some(MERGE));
    p.mark(crate::progress::LANDED_LOG);
    put(&b, &p).await;
    let mut gh = Interfere::new(merged_late(), bus(&h).await, "git/ref/heads/main");
    gh.record = Some(("alpha", 8, Progress::intent(HEAD)));
    let r = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert!(gh.fired());
    assert_eq!(r.outcome.kind(), G::Partial, "{}", r.outcome.line);
    assert!(
        r.outcome.line.contains("fenced")
            && r.outcome.line.contains("the landing lock was lost")
            && !r.outcome.line.contains("run the same command again"),
        "{}",
        r.outcome.line
    );
}

/// f3, f4: the discharge marks or retires only a valid Merged record with every step done,
/// any lander's (hgl-ai#715): an unreadable one (no head) and an unfinished coordinator's
/// are left as they are; one marked before a crash is retired.
#[tokio::test]
async fn f3_f4_the_discharge_keeps_protected_records_and_retires_a_marked_one() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let source = "hgl-compiler";
    let unreadable = owing("", false);
    let marked = owing(HEAD, true);
    let valid = owing(HEAD, false);
    let mut unfinished = Progress::recorded(HEAD, Some(MERGE)).of(Lander::Coordinator);
    unfinished.pins = true;
    for (n, p) in [
        (10, &unreadable),
        (11, &marked),
        (12, &valid),
        (13, &unfinished),
    ] {
        crate::progress::put_for_test(&b, source, n, p)
            .await
            .unwrap();
    }
    let r = crate::pins::sync(
        &pins_current_gh(60, MERGE),
        &settings(),
        Some(&b),
        &Default::default(),
        false,
    )
    .await
    .unwrap();
    assert!(r.ok(), "{}", r.line());
    assert_eq!(rec(&b, source, 10).await, Some(unreadable), "row 17 kept");
    assert!(
        rec(&b, source, 11).await.is_none(),
        "the crash's leftover retired"
    );
    assert!(rec(&b, source, 12).await.is_none(), "control");
    assert_eq!(rec(&b, source, 13).await, Some(unfinished), "untouched");
}

/// f3: a record whose merge `landed.log` contradicts is left as it is (row 18).
#[tokio::test]
async fn f3_a_contradicted_record_is_not_discharged() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let log = format!("20260101T000000Z hgl-compiler #7 {}", "b".repeat(40));
    store::put_latest(&b, state::KEY_LANDED, &log)
        .await
        .unwrap();
    let p = owing(HEAD, false);
    crate::progress::put_for_test(&b, "hgl-compiler", 7, &p)
        .await
        .unwrap();
    let r = crate::pins::sync(
        &pins_current_gh(60, MERGE),
        &settings(),
        Some(&b),
        &Default::default(),
        false,
    )
    .await
    .unwrap();
    assert!(r.ok());
    assert_eq!(rec(&b, "hgl-compiler", 7).await, Some(p));
}

/// f5: `ALPHA` is `alpha`: the controller's `merge-if-clean ALPHA 7` finds the
/// coordinator's merged landing of `alpha#7` and leaves it to it (row 16): no notes, no
/// second record, nothing read from GitHub.
#[tokio::test]
async fn f5_a_case_alias_is_the_same_repository() {
    let Some((_h, b, mut s)) = setup().await else {
        return;
    };
    s.pins = settings().pins.into_iter().take(1).collect();
    s.pins[0].repo = Some("alpha".into());
    let mut p = Progress::recorded(HEAD, Some(MERGE)).of(Lander::Coordinator);
    p.pins = true;
    put(&b, &p).await;
    let gh = merged_late().on("contents/hgl-compiler", &sub(&"c".repeat(40)));
    let l = land::merge_once(&gh, &s, &b, "ALPHA", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert_eq!(l.outcome.kind(), G::Blocked, "{}", l.outcome.line);
    assert_eq!(record(&b).await, Some(p), "the coordinator's, untouched");
    assert!(rec(&b, "ALPHA", 7).await.is_none());
    assert!(landed_notes(&b).await.is_empty());
    assert!(gh.calls().is_empty(), "{:?}", gh.calls());
}

/// `gh` whose wrapper `main` moves after its first read: `left` pins the merge at the old
/// revision and `right` at the new one; neither revision has both.
struct MovingMain {
    reads: std::sync::Mutex<Vec<String>>,
    old: String,
    new: String,
    exact: String,
    other: String,
}

impl crate::exec::Gh for MovingMain {
    crate::exec::fake::scripted_landing!();
    async fn exec(&self, args: Vec<String>, _: Option<Vec<u8>>) -> crate::Result<Output> {
        let arg = args.join(" ");
        self.reads.lock().unwrap().push(arg.clone());
        let n = self.reads.lock().unwrap().len();
        if arg.contains("hgl-project/git/ref/heads/main") {
            let at = if n == 1 { &self.old } else { &self.new };
            return Ok(answer(
                true,
                &format!("{{\"object\":{{\"sha\":\"{at}\"}}}}"),
                "",
            ));
        }
        for (path, at_old) in [("left", true), ("right", false)] {
            if arg.contains(&format!("contents/{path}?")) {
                let old = arg.contains(&format!("ref={}", self.old));
                let sha = if old == at_old {
                    &self.exact
                } else {
                    &self.other
                };
                return Ok(answer(true, &sub(sha), ""));
            }
        }
        if arg.contains("/compare/") {
            return Ok(answer(true, "{\"status\":\"diverged\"}", ""));
        }
        panic!("{arg}")
    }
}

/// f6: every path is read at one commit of the wrapper's `main`: a move between reads gives
/// no evidence, so the record stays.
#[tokio::test]
async fn f6_pin_evidence_is_of_one_wrapper_commit() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    let mut p = s.pins[0].clone();
    p.path = "left".into();
    s.pins = vec![p.clone()];
    p.path = "right".into();
    s.pins.push(p);
    let r = owing(HEAD, false);
    crate::progress::put_for_test(&b, "hgl-compiler", 8, &r)
        .await
        .unwrap();
    let gh = MovingMain {
        reads: Default::default(),
        old: "a".repeat(40),
        new: "e".repeat(40),
        exact: MERGE.into(),
        other: "b".repeat(40),
    };
    let (_, lock) = crate::pins::discharge(&gh, &s, &b, "hgl-compiler", Duration::ZERO)
        .await
        .unwrap();
    lock.unwrap().release().await;
    assert_eq!(rec(&b, "hgl-compiler", 8).await, Some(r));
    let reads = gh.reads.lock().unwrap().clone();
    assert!(
        reads
            .iter()
            .filter(|r| r.contains("/contents/"))
            .all(|r| r.contains(&format!("ref={}", "a".repeat(40)))),
        "{reads:?}"
    );
}

/// f6: a submodule commit that is not a full id is no evidence.
#[tokio::test]
async fn f6_a_pin_that_is_not_a_commit_id_is_no_evidence() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let r = owing(HEAD, false);
    crate::progress::put_for_test(&b, "hgl-compiler", 8, &r)
        .await
        .unwrap();
    let gh = FakeGh::default()
        .on(
            "git/ref/heads/main",
            &format!("{{\"object\":{{\"sha\":\"{}\"}}}}", "c".repeat(40)),
        )
        .on("hgl-project/contents/hgl-compiler", &sub("main"))
        .on("/compare/", "{\"status\":\"ahead\"}");
    let (_, lock) = crate::pins::discharge(&gh, &settings(), &b, "hgl-compiler", Duration::ZERO)
        .await
        .unwrap();
    lock.unwrap().release().await;
    assert_eq!(rec(&b, "hgl-compiler", 8).await, Some(r));
    assert!(!gh.calls().iter().any(|c| c.contains("/compare/")));
}

/// f9: a same-head intent written before its repository was a pin source gets the
/// obligation before the retry request, `sent` with it; nothing else changes.
#[tokio::test]
async fn f9_a_reused_intent_owes_the_configured_pins() {
    let Some((_h, b, mut s)) = setup().await else {
        return;
    };
    s.pins = settings().pins.into_iter().take(1).collect();
    s.pins[0].repo = Some("alpha".into());
    let key = crate::progress::key("alpha", 7);
    let raw = serde_json::json!({"head": HEAD, "done": [], "updated_at": "20260101T000000Z"});
    store::put_latest(&b, &key, &raw.to_string()).await.unwrap();
    let gh = scripted(answer(false, "", EOF), None, &open());
    let r = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert_eq!(r.outcome.kind(), G::Wait, "{}", r.outcome.line);
    let p = record(&b).await.unwrap();
    assert!(p.sent && p.pins, "{p:?}");
    assert_eq!((p.by, p.uuid.as_deref()), (Lander::Controller, None));
    assert_eq!(posts(&gh, "merge-async"), 1);
}

/// f10: a hold raised during the pin plan's first read stops every read after it: HOLD.
#[tokio::test]
async fn f10_a_hold_during_the_pin_plan_stops_its_reads() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let gh = HoldAt {
        gh: pins_current_gh(60, MERGE),
        bus: bus(&h).await,
        trigger: "git/ref/heads/main",
        fired: Default::default(),
    };
    let r = crate::pins::sync(&gh, &settings(), Some(&b), &Default::default(), false)
        .await
        .unwrap();
    assert!(
        matches!(&r, crate::pins::Synced::NotLanded(o) if o.kind() == G::Hold),
        "{r:?}"
    );
    assert_eq!(gh.gh.calls().len(), 1, "{:?}", gh.gh.calls());
}

/// f10: a held landing dry run makes no read after the hold: HOLD, not WOULD-MERGE.
#[tokio::test]
async fn f10_a_hold_during_a_dry_run_stops_its_reads() {
    let Some((h, b, s)) = setup().await else {
        return;
    };
    let gh = HoldAt {
        gh: entry_reads_gh(1, |g| g),
        bus: bus(&h).await,
        trigger: "check-runs",
        fired: Default::default(),
    };
    let r = land::plan(
        &gh,
        &s,
        Some(&b),
        "alpha",
        7,
        HEAD,
        &opts(Lander::Controller),
    )
    .await
    .unwrap();
    assert_eq!(r.outcome.kind(), G::Hold, "{}", r.outcome.line);
    let c = gh.gh.calls();
    let i = c.iter().position(|x| x.contains("check-runs")).unwrap();
    assert_eq!(c.len() - i - 1, 0, "{c:?}");
}

/// f10: the wrapper's lease taken by a successor during the locked scan's first read: the
/// scan stops (the lease checked before each read), no second read.
#[tokio::test]
async fn f10_a_locked_scan_checks_the_lease_before_each_read() {
    let Some((h, b, _)) = short_lease_hub().await else {
        return;
    };
    let s = settings();
    let head = "d".repeat(40);
    for n in [60, 61, 62] {
        crate::progress::put_for_test(&b, &s.wrapper, n, &Progress::recorded(&head, Some(MERGE)))
            .await
            .unwrap();
    }
    let pr = |n: u64| {
        fixture("pr-merged.json")
            .replace("\"number\": 7", &format!("\"number\": {n}"))
            .replace(HEAD, &head)
            .replace("codex/980-format-patterns", "codex/pins-compiler-cccccccc")
    };
    let fake = [60, 61, 62].into_iter().fold(FakeGh::default(), |g, n| {
        g.on(&format!("hgl-project/pulls/{n}"), &pr(n))
    });
    let mut gh = Interfere::new(
        fake,
        Bus::connect_url(&h.url, None).await.unwrap(),
        "hgl-project/pulls/",
    );
    gh.lock = Some("hgl-project");
    let l = LandLock::acquire_every(
        &b,
        "lock.land.hgl-project",
        "first",
        Duration::ZERO,
        Duration::from_secs(100),
    )
    .await
    .unwrap();
    let r = crate::pins::unfinished(&gh, &s, &b, Some(&l)).await;
    assert!(gh.fired());
    assert!(matches!(r, Err(Error::LeaseLost(_))), "{r:?}");
    assert_eq!(gh.gh.calls().len(), 1, "{:?}", gh.gh.calls());
    l.release().await;
    if let Some(l) = gh.held.lock().await.take() {
        l.release().await;
    }
}

/// f11: with a loopback HTTP `gh` fixture, a paginated read is one request per page, each
/// checked: three pages followed by their `Link` headers; a hold raised while page one is
/// served stops page two (no request reaches the server under the hold).
#[tokio::test]
async fn f11_each_page_is_checked() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let Some((h, b, _s)) = setup().await else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let program = {
        use std::os::unix::fs::PermissionsExt as _;
        let draft = dir.path().join("gh.draft");
        let program = dir.path().join("gh");
        std::fs::write(
            &draft,
            "#!/bin/sh\nset -eu\n[ \"${1:-}\" = api ] && [ \"${2:-}\" = --hostname ] && [ \"${3:-}\" = 127.0.0.1 ] && [ \"${4:-}\" = --include ] && [ \"$#\" -eq 5 ]\nexec curl --noproxy '*' -fsSi \"$5\"\n",
        )
        .unwrap();
        // Avoid a parallel fork inheriting an open writer to the executable.
        assert!(
            std::process::Command::new("cp")
                .args([&draft, &program])
                .status()
                .unwrap()
                .success()
        );
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        program
    };
    for hold in [false, true] {
        let other = bus(&h).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut served = 0;
            loop {
                let accepted =
                    tokio::time::timeout(Duration::from_secs(3), listener.accept()).await;
                let Ok(Ok((mut stream, _))) = accepted else {
                    return served;
                };
                served += 1;
                let n = served;
                let mut rd = BufReader::new(&mut stream);
                let mut l = String::new();
                rd.read_line(&mut l).await.unwrap();
                assert!(l.contains(&format!("page={n}")), "{l}");
                loop {
                    l.clear();
                    rd.read_line(&mut l).await.unwrap();
                    if l.trim().is_empty() {
                        break;
                    }
                }
                if hold && n == 1 {
                    store::put_latest(&other, state::KEY_HOLD, "2100-01-01T00:00:00Z")
                        .await
                        .unwrap();
                }
                let link = if n < 3 {
                    format!(
                        "Link: <http://{addr}/pages?page={}>; rel=\"next\"\r\n",
                        n + 1
                    )
                } else {
                    String::new()
                };
                let body = format!("[{n}]");
                stream
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{link}\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                if n == 3 {
                    return served;
                }
            }
        });
        let l = LandLock::acquire(&b, "alpha", "first", Duration::ZERO)
            .await
            .unwrap();
        let cli = crate::exec::GhCli {
            program: program.display().to_string(),
            token: Some("fixture".into()),
            ..Default::default()
        };
        let checked =
            crate::guard::Checked::new(&cli, crate::guard::Guard::new(Some(&b), Some(&l)));
        let r = crate::exec::get_pages(&checked, &format!("http://{addr}/pages?page=1")).await;
        let served = server.await.unwrap();
        if hold {
            assert!(matches!(r, Err(Error::Held { .. })), "{r:?}");
            assert_eq!(served, 1, "no page under the hold");
        } else {
            let pages = r.unwrap();
            assert_eq!(
                pages,
                vec![
                    serde_json::json!([1]),
                    serde_json::json!([2]),
                    serde_json::json!([3])
                ]
            );
            assert_eq!(served, 3);
        }
        l.release().await;
        b.state_del(state::KEY_HOLD).await.unwrap();
    }
}

/// f12: a hold raised during the approved gate's reads stops the next one, the hygiene
/// diff's included: HOLD, still approved, no intent and no request, whatever
/// `--hygiene-read` says.
#[tokio::test]
async fn f12_a_hold_at_the_hygiene_read_writes_no_intent() {
    let Some((h, b, s)) = setup().await else {
        return;
    };
    for checked in [false, true] {
        let gh = HoldAt {
            gh: entry_reads_gh(1, |g| g),
            bus: bus(&h).await,
            trigger: "pulls/7/files",
            fired: Default::default(),
        };
        let mut o = opts(Lander::Controller);
        o.gate.hygiene_read = checked;
        let r = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &o)
            .await
            .unwrap();
        assert_eq!(r.outcome.kind(), G::Hold, "{checked}: {}", r.outcome.line);
        assert!(r.outcome.approved(), "{checked}");
        assert!(record(&b).await.is_none(), "{checked}");
        assert_eq!(posts(&gh.gh, "merge-async"), 0);
        b.state_del(state::KEY_HOLD).await.unwrap();
    }
}

/// f12: a hold raised during the last read before the merge: the hold is read before the
/// intent is written, so there is none; a later refusal finds nothing to keep.
#[tokio::test]
async fn f12_a_hold_before_the_intent_writes_none() {
    let Some((h, b, s)) = setup().await else {
        return;
    };
    let gh = HoldAt {
        gh: entry_reads_gh(1, |g| g),
        bus: bus(&h).await,
        trigger: "application/vnd.github.v3.diff",
        fired: Default::default(),
    };
    let r = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert_eq!(r.outcome.kind(), G::Hold, "{}", r.outcome.line);
    assert_eq!(posts(&gh.gh, "merge-async"), 0);
    assert!(record(&b).await.is_none());
    b.state_del(state::KEY_HOLD).await.unwrap();
    let gh = scripted(
        answer(false, "", "gh: Validation Failed (HTTP 422)"),
        None,
        &open(),
    );
    land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert!(record(&b).await.is_none());
}

/// f12: a hold during the check runs' reads, after the bot, the threads and the receipt:
/// HOLD, approved.
#[tokio::test]
async fn f12_a_hold_at_the_checks_keeps_the_approval() {
    let Some((h, b, s)) = setup().await else {
        return;
    };
    let gh = HoldAt {
        gh: entry_reads_gh(1, |g| g),
        bus: bus(&h).await,
        trigger: "check-runs",
        fired: Default::default(),
    };
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert_eq!(l.outcome.kind(), G::Hold, "{}", l.outcome.line);
    assert!(l.outcome.approved());
}

/// f13: a poll reported merged as a successor took the lease: the read back is stopped;
/// the merge is evidenced: PARTIAL naming the lost lock, the intent `sent`.
#[tokio::test]
async fn f13_a_reported_merge_survives_a_lost_lease() {
    let Some((h, b, s)) = short_lease_hub().await else {
        return;
    };
    let mut gh = Interfere::new(
        scripted(answer(true, PENDING, ""), Some(MERGED_ASYNC), &open()),
        Bus::connect_url(&h.url, None).await.unwrap(),
        "merge-async/u-1",
    );
    gh.lock = Some("alpha");
    let l = LandLock::acquire_every(
        &b,
        "lock.land.alpha",
        "first",
        Duration::ZERO,
        Duration::from_secs(100),
    )
    .await
    .unwrap();
    let mut o = opts(Lander::Controller);
    o.timeout = Duration::from_secs(20);
    let r = land::merge_locked(&gh, &s, &b, "alpha", 7, HEAD, &o, &l).await;
    assert!(gh.fired());
    let r = r.expect("evidenced: an outcome");
    assert_eq!(r.outcome.kind(), G::Partial, "{}", r.outcome.line);
    assert!(
        r.outcome.line.contains("the landing lock was lost"),
        "{}",
        r.outcome.line
    );
    assert!(record(&b).await.unwrap().sent);
    l.release().await;
    if let Some(l) = gh.held.lock().await.take() {
        l.release().await;
    }
}

/// `gh` that makes the hold unreadable (not UTF-8) during the merge request.
struct InvalidHold {
    url: String,
    gh: FakeGh,
}

impl crate::exec::Gh for InvalidHold {
    crate::exec::fake::scripted_landing!();
    async fn exec(&self, args: Vec<String>, stdin: Option<Vec<u8>>) -> crate::Result<Output> {
        if args.join(" ").contains("merge-async --input") {
            let raw = async_nats::connect(&self.url).await.unwrap();
            async_nats::jetstream::new(raw)
                .get_key_value(hgl_ai_proto::KV_STATE)
                .await
                .unwrap()
                .put(state::KEY_HOLD, vec![0xff].into())
                .await
                .unwrap();
        }
        self.gh.exec(args, stdin).await
    }
}

/// f13: the hold unreadable after GitHub reported the merge: a failed read with the merge
/// evidenced: PARTIAL, not a bare hub error.
#[tokio::test]
async fn f13_an_unreadable_hold_after_a_reported_merge_is_partial() {
    let Some((h, b, s)) = setup().await else {
        return;
    };
    let gh = InvalidHold {
        url: h.url.clone(),
        gh: scripted(answer(true, MERGED_ASYNC, ""), None, &open()),
    };
    let r = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert_eq!(r.outcome.kind(), G::Partial, "{}", r.outcome.line);
    assert!(record(&b).await.unwrap().sent);
}

/// f13: merged as intended with its commit not shown yet, then a hold to the deadline:
/// PARTIAL (the merge evidenced), not HOLD; nothing read under the hold.
#[tokio::test]
async fn f13_a_merge_seen_before_a_hold_is_partial_at_the_deadline() {
    let Some((h, b, s)) = setup().await else {
        return;
    };
    let mut pr = crate::testutil::json("pr-merged.json");
    pr["merge_commit_sha"] = serde_json::Value::Null;
    let gh = HoldAt {
        gh: FakeGh::default().on("pulls/7", &pr.to_string()),
        bus: bus(&h).await,
        trigger: "pulls/7",
        fired: Default::default(),
    };
    let mut o = opts(Lander::Controller);
    o.interval = Duration::from_millis(2);
    o.timeout = Duration::from_millis(250);
    let l = land::land(&gh, &s, &b, "alpha", 7, HEAD, &o).await.unwrap();
    assert_eq!(l.outcome.kind(), G::Partial, "{}", l.outcome.line);
    assert_eq!(gh.gh.calls().len(), 1);
}

/// f14: the notes delivered, then the checkpoint failed, then the title changed: the retry
/// sends the notes as first made (the same ids: no copies), and the comment with them.
#[tokio::test]
async fn f14_a_retried_landing_resends_the_same_notes() {
    let Some((_h, b, s)) = setup().await else {
        return;
    };
    let mut p = Progress::recorded(HEAD, Some(MERGE));
    for k in [crate::progress::LANDED_LOG, crate::progress::MAIN] {
        p.mark(k);
    }
    put(&b, &p).await;
    fault(&b, "notes-done", true).await;
    let r = land::merge_once(
        &merged_late(),
        &s,
        &b,
        "alpha",
        7,
        HEAD,
        &opts(Lander::Controller),
    )
    .await
    .unwrap();
    assert_eq!(r.outcome.kind(), G::Partial, "{}", r.outcome.line);
    let n = landed_notes(&b).await.len();
    assert!(n > 0);
    fault(&b, "notes-done", false).await;
    let mut pr = crate::testutil::json("pr-merged.json");
    pr["title"] = "Changed after first delivery".into();
    let gh = entry_reads_gh(0, |gh| gh.on("pulls/7", &pr.to_string()));
    let r = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert!(r.outcome.is_landed(), "{}", r.outcome.line);
    assert_eq!(landed_notes(&b).await.len(), n, "no copies");
    let inputs = gh.inputs.lock().unwrap().clone();
    assert!(
        !inputs
            .iter()
            .any(|(_, i)| i.contains("Changed after first delivery"))
            && !gh
                .calls()
                .iter()
                .any(|c| c.contains("Changed after first delivery")),
        "the comment as first made: {:?}",
        gh.calls()
    );
}

/// f15: a record that is not UTF-8 is unreadable as malformed JSON is (row 17): BLOCKED,
/// the pull request open or merged.
#[tokio::test]
async fn f15_unreadable_bytes_are_row_17() {
    let Some((h, b, s)) = setup().await else {
        return;
    };
    let key = crate::progress::key("alpha", 7);
    let raw = async_nats::connect(&h.url).await.unwrap();
    let store = async_nats::jetstream::new(raw)
        .get_key_value(hgl_ai_proto::KV_STATE)
        .await
        .unwrap();
    for val in [b"{".to_vec(), vec![0xff]] {
        store.put(&key, val.clone().into()).await.unwrap();
        let open = land::merge_once(
            &scripted(answer(true, MERGED_ASYNC, ""), None, &open()),
            &s,
            &b,
            "alpha",
            7,
            HEAD,
            &opts(Lander::Controller),
        )
        .await
        .unwrap();
        let merged = land::merge_once(
            &merged_late(),
            &s,
            &b,
            "alpha",
            7,
            HEAD,
            &opts(Lander::Controller),
        )
        .await
        .unwrap();
        assert_eq!(
            open.outcome.kind(),
            G::Blocked,
            "{val:?}: {}",
            open.outcome.line
        );
        assert_eq!(
            merged.outcome.kind(),
            G::Blocked,
            "{val:?}: {}",
            merged.outcome.line
        );
        assert!(
            b.state_exists(&key).await.unwrap(),
            "{val:?}: left as it is"
        );
    }
}

/// f16: a dry run on a record owing only the pins names them.
#[tokio::test]
async fn f16_a_dry_run_names_the_pins_owed() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    crate::progress::put_for_test(&b, "hgl-compiler", 7, &owing(HEAD, false))
        .await
        .unwrap();
    let l = land::plan(
        &pins_current_gh(60, MERGE),
        &s,
        Some(&b),
        "hgl-compiler",
        7,
        HEAD,
        &opts(Lander::Controller),
    )
    .await
    .unwrap();
    assert!(
        l.after
            .iter()
            .any(|a| a == "would finish its landing: the hgl-project pins"),
        "{:?}",
        l.after
    );
}

/// f16: a landing whose own pin sync retired its record does not say the record is kept.
#[tokio::test]
async fn f16_a_landing_reports_the_record_as_it_is_at_the_end() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["hgl-compiler".into()];
    crate::progress::put_for_test(&b, "hgl-compiler", 7, &owing(HEAD, false))
        .await
        .unwrap();
    let r = land::land(
        &pins_current_gh(60, MERGE),
        &s,
        &b,
        "hgl-compiler",
        7,
        HEAD,
        &opts(Lander::Controller),
    )
    .await
    .unwrap();
    assert!(r.outcome.is_landed(), "{}", r.outcome.line);
    assert!(rec(&b, "hgl-compiler", 7).await.is_none());
    assert!(
        !r.after.iter().any(|a| a.contains("is kept")),
        "{:?}",
        r.after
    );
}

// r5's second round on #257 (review 6102568885, at b8b0ef2b): its cases for the eight
// findings left, each asserting the rule.

/// `gh` that, at the `n`th call whose arguments end with `suffix`: takes `lock`'s landing
/// lock as a second lander (waiting out the first holder's lease), writes `record`; then
/// answers as `gh`.
struct NthCall {
    gh: FakeGh,
    bus: Bus,
    suffix: &'static str,
    n: usize,
    lock: Option<&'static str>,
    record: Option<(&'static str, u64, Progress)>,
    seen: std::sync::atomic::AtomicUsize,
    held: tokio::sync::Mutex<Option<LandLock>>,
}

impl NthCall {
    fn new(gh: FakeGh, bus: Bus, suffix: &'static str, n: usize) -> NthCall {
        NthCall {
            gh,
            bus,
            suffix,
            n,
            lock: None,
            record: None,
            seen: Default::default(),
            held: Default::default(),
        }
    }
    fn fired(&self) -> bool {
        self.seen.load(std::sync::atomic::Ordering::SeqCst) >= self.n
    }
}

impl crate::exec::Gh for NthCall {
    crate::exec::fake::scripted_landing!();
    async fn exec(&self, args: Vec<String>, stdin: Option<Vec<u8>>) -> crate::Result<Output> {
        if args.join(" ").ends_with(self.suffix)
            && self.seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1 == self.n
        {
            if let Some(repo) = self.lock {
                let deadline = Instant::now() + Duration::from_secs(10);
                loop {
                    match LandLock::acquire(&self.bus, repo, "second", Duration::ZERO).await {
                        Ok(l) => {
                            *self.held.lock().await = Some(l);
                            break;
                        }
                        Err(Error::Locked(_)) if Instant::now() < deadline => {
                            tokio::time::sleep(Duration::from_millis(100)).await
                        }
                        Err(e) => panic!("{e}"),
                    }
                }
            }
            if let Some((repo, n, p)) = &self.record {
                crate::progress::put_for_test(&self.bus, repo, *n, p)
                    .await
                    .unwrap();
            }
        }
        self.gh.exec(args, stdin).await
    }
}

/// F2: the final scan under the wrapper's lock finds a pin pull request closed meanwhile,
/// and its obsolete intent's delete is fenced by a concurrent write: the sync's error
/// (LeaseLost), not a WAIT; the record kept.
#[tokio::test]
async fn f2_r2_a_fenced_delete_in_the_final_scan_is_the_error() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    let head = "d".repeat(40);
    let mut p = Progress::intent(&head);
    p.branch = Some("codex/pins-compiler-cccccccc".into());
    crate::progress::put_for_test(&b, &s.wrapper, 61, &p)
        .await
        .unwrap();
    let pr = |state: &str| {
        let mut v = crate::testutil::json("pr-open.json");
        v["number"] = 61.into();
        v["state"] = state.into();
        v["head"]["sha"] = head.clone().into();
        v["head"]["ref"] = "codex/pins-compiler-cccccccc".into();
        v.to_string()
    };
    let gh = pins_current_gh(60, MERGE)
        .once("hgl-project/pulls/61", &pr("open"))
        .on("hgl-project/pulls/61", &pr("closed"));
    let mut gh = NthCall::new(gh, bus(&h).await, "hgl-project/pulls/61", 2);
    gh.record = Some(("hgl-project", 62, Progress::intent(&head)));
    let r = Box::pin(crate::pins::sync(
        &gh,
        &s,
        Some(&b),
        &Default::default(),
        false,
    ))
    .await;
    assert!(gh.fired());
    assert!(matches!(r, Err(Error::LeaseLost(_))), "{r:?}");
    assert_eq!(rec(&b, &s.wrapper, 61).await, Some(p));
}

/// F12: the hold unreadable right before the hygiene diff: the hub's error, not a BLOCKED
/// "diff not readable"; the diff is not asked for, no intent written.
#[tokio::test]
async fn f12_r2_an_unreadable_hold_is_not_an_unreadable_diff() {
    let Some((h, b, s)) = setup().await else {
        return;
    };
    let gh = InvalidHoldAt {
        url: h.url.clone(),
        gh: entry_reads_gh(1, |g| g),
        trigger: "pulls/7/files",
    };
    let r = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller)).await;
    assert!(
        matches!(r, Err(Error::Bus(_))),
        "{:?}",
        r.map(|l| l.outcome.line)
    );
    assert!(!gh.gh.calls().iter().any(|c| c.contains("v3.diff")));
    assert!(record(&b).await.is_none());
}

/// `gh` that makes the hold unreadable (not UTF-8) at the first call containing `trigger`.
struct InvalidHoldAt {
    url: String,
    gh: FakeGh,
    trigger: &'static str,
}

impl crate::exec::Gh for InvalidHoldAt {
    crate::exec::fake::scripted_landing!();
    async fn exec(&self, args: Vec<String>, stdin: Option<Vec<u8>>) -> crate::Result<Output> {
        if args.join(" ").contains(self.trigger) {
            let raw = async_nats::connect(&self.url).await.unwrap();
            async_nats::jetstream::new(raw)
                .get_key_value(hgl_ai_proto::KV_STATE)
                .await
                .unwrap()
                .put(state::KEY_HOLD, vec![0xff].into())
                .await
                .unwrap();
        }
        self.gh.exec(args, stdin).await
    }
}

/// F13: the merge request got no answer; the read back shows the merge, its commit with it;
/// the lease is lost during that read: PARTIAL with the commit shown, not a bare error.
#[tokio::test]
async fn f13_r2_a_merge_the_read_back_shows_survives_a_lost_lease() {
    let Some((h, b, s)) = short_lease_hub().await else {
        return;
    };
    let mut gh = NthCall::new(
        scripted(answer(false, "", EOF), None, &fixture("pr-merged.json")),
        Bus::connect_url(&h.url, None).await.unwrap(),
        "api --include -- repos/hhenson/alpha/pulls/7",
        2,
    );
    gh.lock = Some("alpha");
    let l = LandLock::acquire_every(
        &b,
        "lock.land.alpha",
        "first",
        Duration::ZERO,
        Duration::from_secs(100),
    )
    .await
    .unwrap();
    let r = land::merge_locked(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller), &l).await;
    assert!(gh.fired());
    let r = r.expect("evidenced: an outcome");
    assert_eq!(r.outcome.kind(), G::Partial, "{}", r.outcome.line);
    assert_eq!(r.outcome.merge_commit(), Some(MERGE), "{}", r.outcome.line);
    l.release().await;
    if let Some(l) = gh.held.lock().await.take() {
        l.release().await;
    }
}

/// F13: merged as intended with its commit not shown, then a read that fails (HTTP 503):
/// PARTIAL, not the bare 503.
#[tokio::test]
async fn f13_r2_a_merge_seen_before_a_failed_read_is_partial() {
    let Some((_h, b, s)) = setup().await else {
        return;
    };
    let mut pr = crate::testutil::json("pr-merged.json");
    pr["merge_commit_sha"] = serde_json::Value::Null;
    let gh = FakeGh::default()
        .once("pulls/7", &pr.to_string())
        .fail("pulls/7", "gh: Service Unavailable (HTTP 503)");
    let mut o = opts(Lander::Controller);
    o.interval = Duration::from_millis(2);
    o.timeout = Duration::from_millis(300);
    let l = land::land(&gh, &s, &b, "alpha", 7, HEAD, &o).await.unwrap();
    assert_eq!(l.outcome.kind(), G::Partial, "{}", l.outcome.line);
    assert!(l.outcome.line.contains("503"), "{}", l.outcome.line);
}

/// F13: asked for head B, the stored intent and the merged pull request naming A, a hold to
/// the deadline: PARTIAL about A, the head the evidence is about.
#[tokio::test]
async fn f13_r2_the_evidence_names_the_head_merged() {
    let Some((h, b, s)) = setup().await else {
        return;
    };
    put(&b, &Progress::intent(HEAD)).await;
    let mut pr = crate::testutil::json("pr-merged.json");
    pr["merge_commit_sha"] = serde_json::Value::Null;
    let gh = HoldAt {
        gh: FakeGh::default().on("pulls/7", &pr.to_string()),
        bus: bus(&h).await,
        trigger: "pulls/7",
        fired: Default::default(),
    };
    let asked = "b".repeat(40);
    let mut o = opts(Lander::Controller);
    o.interval = Duration::from_millis(2);
    o.timeout = Duration::from_millis(250);
    let l = land::land(&gh, &s, &b, "alpha", 7, &asked, &o)
        .await
        .unwrap();
    assert_eq!(l.outcome.kind(), G::Partial, "{}", l.outcome.line);
    assert_eq!(l.outcome.head(), HEAD);
}

/// A gate WAIT after the merge PUT and read-back must carry its evidence into the next read.
#[tokio::test]
async fn f13_r3_gate_read_back_then_503_is_partial() {
    let Some((_h, b, s)) = setup().await else {
        return;
    };
    let mut merged = crate::testutil::json("pr-merged.json");
    merged["merge_commit_sha"] = serde_json::Value::Null;
    let gh = entry_reads_gh(2, |gh| {
        gh.once("pulls/7", &merged.to_string())
            .fail("pulls/7", "gh: Service Unavailable (HTTP 503)")
    });
    let mut o = opts(Lander::Controller);
    o.interval = Duration::from_millis(2);
    o.timeout = Duration::from_secs(10);
    let l = land::land(&gh, &s, &b, "alpha", 7, HEAD, &o).await.unwrap();
    assert_eq!(l.outcome.kind(), G::Partial, "{}", l.outcome.line);
    assert_eq!(l.outcome.head(), HEAD);
    assert!(l.outcome.merge_commit().is_none());
    assert!(l.outcome.approved());
    assert!(l.outcome.line.contains("503"));
    assert_eq!(posts(&gh, "merge-async"), 1);
    assert!(record(&b).await.unwrap().sent);
}

#[tokio::test]
async fn f13_r3_entry_merge_then_unreadable_hold_is_partial() {
    let Some((h, b, s)) = setup().await else {
        return;
    };
    put(&b, &Progress::intent(HEAD)).await;
    let mut merged = crate::testutil::json("pr-merged.json");
    merged["merge_commit_sha"] = serde_json::Value::Null;
    let gh = InvalidHoldAt {
        url: h.url.clone(),
        gh: FakeGh::default().on("pulls/7", &merged.to_string()),
        trigger: "pulls/7",
    };
    let mut o = opts(Lander::Controller);
    o.interval = Duration::from_millis(2);
    o.timeout = Duration::from_secs(10);
    let l = land::land(&gh, &s, &b, "alpha", 7, &"b".repeat(40), &o)
        .await
        .unwrap();
    assert_eq!(l.outcome.kind(), G::Partial, "{}", l.outcome.line);
    assert_eq!(l.outcome.head(), HEAD);
    assert!(!l.outcome.approved());
    assert_eq!(gh.gh.calls().len(), 1);
    assert!(record(&b).await.is_some());
}

/// Review finding 1 on #869: the pull request the forge opens for the pin branch is judged by
/// the head it reports. One that holds another commit than the one published is not landed.
#[tokio::test]
async fn a_pin_pull_request_opened_at_another_head_is_not_landed() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.pins.truncate(1);
    let pin = "c".repeat(40);
    let old = "b".repeat(40);
    let main = "a".repeat(40);
    use serde_json::json;
    let git_ref = |sha: &str| json!({"object": {"sha": sha}}).to_string();
    let gh = FakeGh::default()
        .on("hgl-compiler/git/ref/heads/main", &git_ref(&pin))
        .on(&format!("contents/hgl-compiler?ref={main}"), &sub(&old))
        .on("hgl-project/pulls?head=", "[]")
        .on("hgl-project/git/ref/heads/main", &git_ref(&main))
        .fail("git/ref/heads/codex/", "gh: Not Found (HTTP 404)")
        .on(
            &format!("git/commits/{main}"),
            &json!({"tree":{"sha":"1".repeat(40)}}).to_string(),
        )
        .on(
            "git/trees --input",
            &json!({"sha":"3".repeat(40)}).to_string(),
        )
        .on(
            "git/commits --input",
            &json!({"sha":"4".repeat(40)}).to_string(),
        )
        .on("git/refs --input", "{}")
        .on(
            "pulls --input",
            &json!({"number": 9, "head": {"sha": "5".repeat(40)}}).to_string(),
        );
    let r = crate::pins::sync(&gh, &s, Some(&b), &Default::default(), false).await;
    assert!(
        matches!(r, Err(Error::Invalid(ref why)) if why.contains("not at the pin commit")),
        "{r:?}"
    );
    assert_eq!(posts(&gh, "pulls --input"), 1, "{:?}", gh.calls());
    assert_eq!(posts(&gh, "merge-async"), 0, "not landed: {:?}", gh.calls());
}

/// The branch has the desired gitlink, but got it by renaming another gitlink on main.
/// Its tree therefore differs from applying just the pin to main. No PR may be opened.
#[tokio::test]
async fn f7_r3_a_rename_from_an_unrelated_path_refuses_branch_reuse() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.pins.truncate(1);
    let pin = "c".repeat(40);
    let old = "b".repeat(40);
    let tip = "e".repeat(40);
    let main = "a".repeat(40);
    use serde_json::json;
    let git_ref = |sha: &str| json!({"object": {"sha": sha}}).to_string();
    let renamed = json!({"files": [{
        "status": "renamed", "previous_filename": "unrelated", "filename": "hgl-compiler"
    }]});
    let gh = FakeGh::default()
        .on("hgl-compiler/git/ref/heads/main", &git_ref(&pin))
        .on(&format!("contents/hgl-compiler?ref={main}"), &sub(&old))
        .on("hgl-project/pulls?head=", "[]")
        .on("hgl-project/git/ref/heads/main", &git_ref(&main))
        .on("git/ref/heads/codex/", &git_ref(&tip))
        .on(
            &format!("git/commits/{main}"),
            &json!({"tree":{"sha":"1".repeat(40)}}).to_string(),
        )
        .on(
            &format!("git/commits/{tip}"),
            &json!({"parents":[{"sha":main}], "tree":{"sha":"2".repeat(40)}}).to_string(),
        )
        .on(
            "git/trees --input",
            &json!({"sha":"3".repeat(40)}).to_string(),
        )
        .on("compare/", &renamed.to_string())
        .on(&format!("contents/hgl-compiler?ref={tip}"), &sub(&pin))
        .on(
            "git/commits --input",
            &json!({"sha":"4".repeat(40)}).to_string(),
        )
        .fail("git/refs/heads/", "gh: not a fast-forward (HTTP 422)");
    let r = crate::pins::sync(&gh, &s, Some(&b), &Default::default(), false).await;
    assert_eq!(posts(&gh, "pulls --input"), 0, "{:?}", gh.calls());
    assert!(
        matches!(r, Err(Error::Invalid(ref why)) if why.contains("does not fast-forward")),
        "{r:?}"
    );
}
