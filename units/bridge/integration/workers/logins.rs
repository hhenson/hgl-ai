//! No model starts under a login that its last reading does not allow, and a
//! reading that allows it proves nothing of the turn itself. A script plays
//! `roles`.
use super::*;

const GUARDED: &str = "7a3c9e1b2d44";

/// What the adaptor says of the login from its next reading on.
fn says(w: &W, usage: Value) {
    let file = w.h.opts.data_dir.join("usage.login");
    std::fs::write(file, usage.to_string()).unwrap();
}

fn signed_out() -> Value {
    json!({"error":"private words","code":"not-signed-in"})
}

/// Figures read at `at`, as the hub's clock counts.
fn figures(account: &str, at: kit::Time) -> Value {
    let at = kit::clock::utc_stamp(at);
    json!({"runtime":"codex","account":account,"host":PLAYED_HOST,"login":"login",
        "observed_at":at,"collected_at":at,"source_age_s":0,
        "buckets":[{"scope":"all","window":"5h","used_pct":12.5}]})
}

/// Rules that name the account behind the login.
fn guarded(account: &str) -> Value {
    let mut rules = worker_rules();
    rules["usage_dispatch"] = json!({"reservations":[],"guards":{"impl":{"runtime":"codex",
        "profile":"login","model":"model-a","account":account,"max_age_s":4_000_000_000_u64,
        "limits":[{"scope":"all","window":"5h"}]}}});
    rules
}

impl W {
    /// The worker's newest state says that its login keeps `queued` notes.
    async fn kept(&self, state: &str, why: &str, queued: u64) {
        let worker = json!(worker("impl"));
        self.h
            .p
            .hub
            .until(|hub| {
                let seats = messages(hub, "evt.bridge.seat");
                let last = seats.iter().rev().find(|m| m.body["seat"] == worker);
                last.is_some_and(|m| {
                    let held = &m.body["held"];
                    m.body["state"] == state
                        && (state == "limited"
                            || (held["queued"] == queued
                                && held["reason"].as_str().is_some_and(|r| r.contains(why))))
                })
            })
            .await;
    }

    async fn read(&self, readings: usize) {
        self.h
            .p
            .hub
            .until(|hub| {
                let all = messages(hub, "evt.bridge.account");
                all.iter().filter(|m| m.body["login"] == "login").count() >= readings
            })
            .await;
    }

    /// The next reading of the login on its interval.
    async fn read_again(&self) {
        let all = self.h.events("evt.bridge.account");
        let seen = all.iter().filter(|m| m.body["login"] == "login").count();
        while {
            let all = self.h.events("evt.bridge.account");
            all.iter().filter(|m| m.body["login"] == "login").count() == seen
        } {
            self.beats(1).await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_signed_out_login_keeps_its_notes_and_lets_the_task_close() {
    let mut w = W::new().await;
    says(&w, signed_out());
    let running = w.start().await;
    w.bind("impl", 1).await;
    let first = w.assign("first").await;
    w.kept("held", "login login: not signed in", 1).await;
    assert!(w.roles.runs().is_empty() && !w.h.p.hub.events(&first).contains(&Ev::Ack));

    // The reading after the sign-in starts it, with no restart.
    says(&w, figures(GUARDED, w.h.p.clock.now()));
    w.read_again().await;
    w.h.ack(&first).await;
    assert_eq!(notes_of(&w.roles.runs()), ["first"]);

    // Signed out again: work waits, and the task's end, which runs no model,
    // does not.
    says(&w, signed_out());
    w.read_again().await;
    w.roles.answers(quiet());
    let closed = w
        .note("impl", "closed", "note.closed", json!({"reason":"done"}))
        .await;
    w.h.ack(&closed).await;
    assert_eq!(notes_of(&w.roles.runs()), ["first", "closed"]);
    running.stop().await.unwrap();
    w.check();
}

/// The pass of a Ready build's release tests makes Ready with no model, so it needs no
/// login. A failure of them is work for the model, and waits.
#[tokio::test(start_paused = true)]
async fn a_signed_out_login_lets_the_pass_that_makes_ready_go() {
    for passes in [true, false] {
        let mut w = W::new().await;
        says(&w, signed_out());
        w.roles.answers(quiet());
        let mut body = ready_pass(&w.h)["body"].clone();
        let to = json!(worker("impl"));
        tester_wrote(&w.h.p, &to, ASK, &body).await;
        if !passes {
            body["status"] = json!("fail");
            body["tests"]["failed"] = json!(1);
            let run = format!("doc.tester.run.{}", body["id"].as_str().unwrap());
            replies::amend(&w.h, "tester", &run, |record| {
                record["status"] = body["status"].clone();
                record["tests"] = body["tests"].clone();
            })
            .await;
        }
        let row = json!({"kind":"build","id":ASK,"task":{"repo":"demo","issue":12},
            "ref":body["build"],"head":body["head"],"purpose":"ready","expected":"release"});
        let running = w.start().await;
        w.bind("impl", 1).await;
        running.stop().await.unwrap();
        w.amend(PLAYED_HOST, DOC, |d| d["asks"] = json!([row]))
            .await;
        let running = w.start().await;
        let work = w.assign("work").await;
        w.kept("held", "login login: not signed in", 1).await;
        let about = kit::About {
            ask: Some(ASK.into()),
            head: body["head"].as_str().map(Into::into),
            ..demo()
        };
        let note = Draft::new("note.test", body).id("tested").about(about);
        let tester = w.h.p.connect(&w.h.p.identity("tester"));
        let tested = tester.send_note_to(&worker("impl"), note).await;
        let tested = tested.unwrap().place;
        if passes {
            w.h.ack(&tested).await;
            let runs = w.roles.runs();
            assert_eq!(notes_of(&runs), ["tested"]);
            assert_eq!(runs[0]["notes"][0]["matched"]["purpose"], "ready");
        } else {
            w.kept("held", "login login: not signed in", 2).await;
            w.beats(2).await;
            assert!(w.roles.runs().is_empty());
        }
        // The work behind it still waits for the login.
        w.beats(2).await;
        assert!(!w.h.p.hub.events(&work).contains(&Ev::Ack));
        assert_eq!(w.roles.runs().len(), usize::from(passes));
        running.stop().await.unwrap();
        w.check();
    }
}

/// The rules name the account behind a login, and only that one takes the
/// session of a worker bound to it.
#[tokio::test(start_paused = true)]
async fn another_account_behind_the_login_starts_and_resumes_nothing() {
    let mut w = W::new().await;
    w.h.change(guarded(GUARDED)).await;
    says(&w, figures(GUARDED, w.h.p.clock.now()));
    let running = w.start().await;
    w.bind("impl", 1).await;
    let first = w.assign("first").await;
    w.h.ack(&first).await;

    says(&w, figures("0123456789ab", w.h.p.clock.now()));
    w.read_again().await;
    let second = w.assign("second").await;
    let why = "signed in as 0123456789ab, and the rules have 7a3c9e1b2d44";
    w.kept("held", why, 1).await;
    // A restart learns no other answer.
    running.stop().await.unwrap();
    let running = w.start().await;
    w.kept("held", why, 1).await;
    assert_eq!(w.roles.runs().len(), 1);

    says(&w, figures(GUARDED, w.h.p.clock.now()));
    w.read_again().await;
    w.h.ack(&second).await;
    let runs = w.roles.runs();
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[1]["binding"]["session"], "model-a-[impl-demo#12]");
    running.stop().await.unwrap();
    w.check();
}

/// A turn that spent the allowance leaves figures that say otherwise: only a
/// reading from after it starts the next.
#[tokio::test(start_paused = true)]
async fn after_a_turn_spent_the_allowance_only_a_later_reading_counts() {
    let mut w = W::new().await;
    says(&w, figures(GUARDED, w.h.p.clock.now()));
    let mut spent = wrote(H1);
    spent["outcome"] = json!("quota");
    spent["why"] = json!("allowance spent");
    spent["run"]["result_ok"] = json!(false);
    w.roles.answer(1, spent);
    let running = w.start().await;
    w.bind("impl", 1).await;
    let first = w.assign("first").await;
    w.h.ack(&first).await;
    let second = w.assign("second").await;
    w.kept("limited", "", 1).await;

    // Read again, with the figures of before the turn.
    w.read_again().await;
    w.beats(2).await;
    assert_eq!(w.roles.runs().len(), 1);
    says(&w, figures(GUARDED, w.h.p.clock.now()));
    w.read_again().await;
    w.h.ack(&second).await;
    assert_eq!(notes_of(&w.roles.runs()), ["first", "second"]);
    running.stop().await.unwrap();
    w.check();
}

/// An adaptor with no login directory serves one native login (decision 15).
/// Two workers under it have a session each.
#[tokio::test(start_paused = true)]
async fn one_native_login_serves_two_bindings_each_with_its_own_session() {
    let mut w = W::new().await;
    std::fs::write(w.h.opts.data_dir.join("native"), "").unwrap();
    let running = w.start().await;
    for (role, id) in [("impl", "write"), ("review", "read")] {
        w.bind(role, 1).await;
        let mut answer = wrote(H1);
        answer["run"]["session"] = json!(format!("model-a-[{role}-demo#12]"));
        if role == "review" {
            answer = json!({"outcome":"clean","messages":[],"run":answer["run"]});
        }
        w.roles.answers(answer);
        for n in 1..=2 {
            let id = format!("{id}-{n}");
            let place = w.note(role, &id, "note.assign", json!({"text":"work"}));
            let place = place.await;
            w.h.ack(&place).await;
        }
    }
    let of = |run: &Value| {
        let binding = &run["binding"];
        (
            run["seat"]["role"].clone(),
            binding["account"].clone(),
            binding["session"].clone(),
        )
    };
    let runs: Vec<_> = w.roles.runs().iter().map(of).collect();
    let login = || json!("login");
    let session = |role: &str| json!(format!("model-a-[{role}-demo#12]"));
    assert_eq!(
        runs,
        [
            (json!("impl"), login(), Value::Null),
            (json!("impl"), login(), session("impl")),
            (json!("review"), login(), Value::Null),
            (json!("review"), login(), session("review")),
        ]
    );
    running.stop().await.unwrap();
    w.check();
}

/// `usage` runs outside cap. Where the confined role then cannot read its
/// login, or its binding's directory is not its own, the turn fails: no model
/// ran, no session is kept and nothing runs it another way.
#[tokio::test(start_paused = true)]
async fn a_role_that_cannot_reach_its_login_or_isolate_its_session_runs_no_model() {
    for why in [
        "the login's file is not readable",
        "reviewer session overlaps the task tree",
    ] {
        let mut w = W::new().await;
        let ending = json!({"kind":"start-failed","why":why});
        let failure = json!({"turn_id":"TURN_ID","why":why,"ending":ending});
        // The round end is the role's own step, also after a failed start.
        w.roles
            .answers(json!({"outcome":"failed","messages":[],"failure":failure,
            "round_end":{"head":"START_HEAD","branch":"task","pushed":true,"commits":[]}}));
        let running = w.start().await;
        w.read(1).await;
        w.bind("impl", 1).await;
        let first = w.assign("first").await;
        w.h.ack(&first).await;
        w.beats(2).await;
        assert_eq!(notes_of(&w.roles.runs()), ["first"]);
        let failed = w.turns("failed");
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].body["ending"], ending);
        assert!(w.turns("ended").is_empty());
        let doc = w.h.doc(DOC).await;
        assert!(doc["bindings"][0].get("session").is_none(), "{doc:#}");
        assert_eq!(doc["turns"][0]["model_ran"], false, "{doc:#}");
        let events = w.h.events("evt.bridge.account");
        assert!(events.iter().all(|e| e.body["signed_in"] == true));
        running.stop().await.unwrap();
        w.check();
    }
}

/// The control seat's own turn and its topic's are checked alike.
#[tokio::test(start_paused = true)]
async fn a_control_seat_waits_for_its_login_in_every_turn() {
    let mut w = W::new().await;
    says(&w, signed_out());
    w.roles.answers(quiet());
    let running = w.start().await;
    let own = w.h.send("own").await;
    let task = w.h.send_task("task").await;
    w.h.p
        .hub
        .until(|hub| {
            let seats = messages(hub, "evt.bridge.seat");
            let last = seats.iter().rev().find(|m| m.body["role"] == "designer");
            last.is_some_and(|m| m.body["state"] == "held" && m.body["held"]["queued"] == 2)
        })
        .await;
    assert!(w.roles.runs().is_empty());
    says(&w, figures(GUARDED, w.h.p.clock.now()));
    w.read_again().await;
    w.h.ack(&own).await;
    w.h.ack(&task).await;
    assert_eq!(w.roles.runs().len(), 2);
    running.stop().await.unwrap();
    w.check();
}

/// The close of a topic whose role distils runs its model, so it waits too,
/// also where it is to run again.
#[tokio::test(start_paused = true)]
async fn a_distilling_close_waits_for_its_login_and_so_does_its_second_run() {
    let mut w = W::new().await;
    let mut config = worker_rules();
    config["context"] = json!({"distil":["designer"]});
    w.h.change(config).await;
    says(&w, figures(GUARDED, w.h.p.clock.now()));
    let run = json!({"session":"model-a-[desk-demo#12]","result_ok":true});
    let done = json!({"outcome":"clean","messages":[],"run":run});
    w.roles.answers(done.clone());
    let running = w.start().await;
    let open = w.h.send_task("open").await;
    w.h.ack(&open).await;

    says(&w, signed_out());
    w.read_again().await;
    let busy = json!({"outcome":"busy","why":"in-use","place_removed":false,"messages":[]});
    w.roles.answers(busy);
    let note = Draft::new("note.closed", json!({"text":"Closed"}))
        .id("closed")
        .about(demo());
    let hub = w.h.p.connect("coordinator");
    hub.send_note("desk", note).await.unwrap();
    w.beats(3).await;
    assert_eq!(w.roles.runs().len(), 1);

    // It starts with the login and is busy: it is to run again.
    says(&w, figures(GUARDED, w.h.p.clock.now()));
    w.read_again().await;
    let waits = |d: &Value| d.get("closing").is_some() && d.get("turn").is_none();
    w.until(TOPIC, waits).await;
    running.stop().await.unwrap();
    let tried = w.roles.runs().len();
    let readings = w.h.events("evt.bridge.account").len();
    says(&w, signed_out());
    let running = w.start().await;
    w.h.p
        .hub
        .until(|hub| messages(hub, "evt.bridge.account").len() == readings + 2)
        .await;
    w.beats(3).await;
    assert_eq!(w.roles.runs().len(), tried);

    w.roles.answers(done);
    says(&w, figures(GUARDED, w.h.p.clock.now()));
    w.read_again().await;
    w.until(TOPIC, |d| d.get("cleared_by").is_some()).await;
    assert_eq!(w.roles.runs().len(), tried + 1);
    running.stop().await.unwrap();
    w.check();
}

impl W {
    /// Advance the injected clock to the next reading of `login` and wait on
    /// the hub event showing `account` signed in. Requires a short reading
    /// interval (`<= 30s`) so one jump stays well inside the seat loop's
    /// lease expiry (`beat + 60s`).
    async fn read_account(&self, account: &str) {
        let step = self.h.opts.tuning.usage_every_s;
        assert!(step <= 30, "usage_every_s ({step}) must stay inside expiry");
        let seen = self
            .h
            .events("evt.bridge.account")
            .into_iter()
            .filter(|m| m.body["login"] == "login")
            .count();
        self.h
            .p
            .clock
            .advance(chrono::Duration::seconds(step.into()));
        self.h
            .p
            .hub
            .until(|hub| {
                let all: Vec<_> = messages(hub, "evt.bridge.account")
                    .into_iter()
                    .filter(|m| m.body["login"] == "login")
                    .collect();
                all.len() > seen
                    && all.last().is_some_and(|m| {
                        m.body["signed_in"] == true && m.body["account"] == account
                    })
            })
            .await;
    }
}

fn usage_message(seat: Value, binding: Option<u64>, supplied: &str) -> Value {
    let mut body = json!({
        "kind": "provider_turn",
        "runtime": "codex",
        "account": supplied,
        "host": PLAYED_HOST,
        "seat": seat,
        "provider": "gpt",
        "family": "gpt",
        "model": "model-a",
        "at": "20261219T120000Z",
        "input_tokens": 10,
        "output_tokens": 5
    });
    if let Some(number) = binding {
        body["task"] = json!({"repo": "demo", "issue": 12});
        body["binding"] = json!(number);
        json!({"kind": "evt.roles.run", "about": {"repo": "demo", "issue": 12}, "body": body})
    } else {
        json!({"kind": "evt.roles.run", "body": body})
    }
}

/// A forced start (`deliver`) when the login has no reading records explicit
/// absence (`null`) on the turn: even if a vendor account signs in before
/// `evt.roles.run` is sent, no run event is published and the turn's end still
/// goes out (hgl-ai#5247).
#[tokio::test(start_paused = true)]
async fn a_forced_start_with_no_reading_never_takes_a_later_sign_in_for_run_usage() {
    let mut w = W::new().await;
    w.h.opts.tuning.usage_every_s = 30;
    w.h.opts.tuning.usage_min_s = 30;
    says(&w, signed_out());
    let mut answer = wrote(H1);
    answer["messages"] = json!([usage_message(
        json!(worker("impl")),
        Some(1),
        "0123456789ab"
    )]);
    w.roles.answers(answer);
    w.roles.gate(1);
    let running = w.start().await;
    w.bind("impl", 1).await;
    let place = w.assign("forced").await;
    w.kept("held", "login login: not signed in", 1).await;

    ways::done(
        &w.h,
        "r1",
        ways::override_of("deliver", ways::at("forced", "none")),
    )
    .await;
    let doc = w.until(DOC, |d| d["turn"]["prepared"].is_object()).await;
    assert_eq!(doc["turn"].get("account"), Some(&Value::Null));

    // A vendor account signs in before the forced turn emits evt.roles.run.
    says(&w, figures(GUARDED, w.h.p.clock.now()));
    w.read_account(GUARDED).await;
    w.roles.release(&w.h.p.hub, 1).await;
    w.h.ack(&place).await;

    assert!(w.h.events("evt.roles.run").is_empty());
    let doc = w.h.doc(DOC).await;
    assert_eq!(doc["turns"][0]["published"], true);
    assert_eq!(doc["turns"][0]["body"]["phase"], "ended");
    assert_eq!(doc["turns"][0]["body"]["outcome"], "clean");
    running.stop().await.unwrap();
    w.check();
}

/// Real admission on a worker, a topic, and a control seat records the
/// admitting vendor account fingerprint on the seat document's `turn`, keeps
/// it when the login switches accounts mid-turn (without leaking it on
/// `evt.bridge.seat`), and preserves it across a bridge restart (hgl-ai#5247).
#[tokio::test(start_paused = true)]
async fn real_admission_keeps_the_admitted_account_across_mid_turn_changes_and_restart() {
    const OTHER: &str = "0123456789ab";
    const BOGUS: &str = "deadbeef0000";
    let mut w = W::new().await;
    w.h.opts.tuning.usage_every_s = 30;
    w.h.opts.tuning.usage_min_s = 30;
    says(&w, figures(GUARDED, w.h.p.clock.now()));
    let running = w.start().await;
    w.bind("impl", 1).await;

    // 1. Worker admission (`bound.rs`).
    let mut w_answer = wrote(H1);
    w_answer["messages"] = json!([usage_message(json!(worker("impl")), Some(1), BOGUS)]);
    w.roles.answer(1, w_answer);
    w.roles.gate(1);
    let p1 = w.assign("w1").await;
    let doc = w.until(DOC, |d| d["turn"]["prepared"].is_object()).await;
    assert_eq!(doc["turn"]["account"], GUARDED);
    says(&w, figures(OTHER, w.h.p.clock.now()));
    w.read_account(OTHER).await;
    w.roles.release(&w.h.p.hub, 1).await;
    w.h.ack(&p1).await;

    // 2. Topic admission (`topics.rs`).
    let topic_seat = json!({"kind": "topic", "name": "desk", "repo": "demo", "issue": 12});
    w.roles.answer(
        2,
        json!({
            "outcome": "clean",
            "messages": [usage_message(topic_seat.clone(), Some(1), BOGUS)],
            "run": {"session": "model-a-[desk-demo#12]", "result_ok": true}
        }),
    );
    w.roles.gate(2);
    let p2 = w.h.send_task("t1").await;
    let doc = w.until(TOPIC, |d| d["turn"]["prepared"].is_object()).await;
    assert_eq!(doc["turn"]["account"], OTHER);
    says(&w, figures(GUARDED, w.h.p.clock.now()));
    w.read_account(GUARDED).await;
    w.roles.release(&w.h.p.hub, 2).await;
    w.h.ack(&p2).await;

    // 3. Control seat admission (`dispatch.rs`).
    let control_seat = json!({"kind": "control", "name": "desk"});
    w.roles.answer(
        3,
        json!({
            "outcome": "clean",
            "messages": [usage_message(control_seat.clone(), None, BOGUS)],
            "run": {"session": "model-a-[desk]", "result_ok": true}
        }),
    );
    w.roles.gate(3);
    let p3 = w.h.send("c1").await;
    let doc = w.until(SEAT, |d| d["turn"]["id"].is_string()).await;
    assert_eq!(doc["turn"]["account"], GUARDED);
    says(&w, figures(OTHER, w.h.p.clock.now()));
    w.read_account(OTHER).await;
    w.h.until_without_crash(|hub| {
        messages(hub, "evt.bridge.seat").iter().any(|m| {
            m.body["seat"] == control_seat
                && m.body["state"] == "busy"
                && m.body["turn"]["id"] == doc["turn"]["id"]
        })
    })
    .await;
    w.roles.release(&w.h.p.hub, 3).await;
    w.h.ack(&p3).await;

    let runs = w.h.events("evt.roles.run");
    assert_eq!(runs.len(), 3);
    assert_eq!(runs[0].body["seat"], json!(worker("impl")));
    assert_eq!(runs[0].body["account"], GUARDED);
    assert_eq!(runs[1].body["seat"], topic_seat);
    assert_eq!(runs[1].body["account"], OTHER);
    assert_eq!(runs[2].body["seat"], control_seat);
    assert_eq!(runs[2].body["account"], GUARDED);
    for beat in w.h.events("evt.bridge.seat") {
        assert!(
            beat.body["turn"].get("account").is_none(),
            "leaked private turn.account in evt.bridge.seat: {}",
            beat.body
        );
    }

    // 4. Restart during a real-admitted turn keeps `turn.account` on disk and
    // recovers cleanly even after the login switches accounts.
    w.roles.hold(4);
    w.roles.pipes_reply(4);
    let p4 = w.h.send_task("t2").await;
    w.roles.replied(&w.h.p.hub, 4).await;
    let doc = w.until(TOPIC, |d| d["turn"]["prepared"].is_object()).await;
    assert_eq!(doc["turn"]["account"], OTHER);
    running.stop().await.unwrap();
    std::fs::remove_file(w.roles.0.join("hold.4")).unwrap();
    assert_eq!(w.h.doc(TOPIC).await["turn"]["account"], OTHER);

    says(&w, figures(GUARDED, w.h.p.clock.now()));
    let running = w.start().await;
    w.h.ack(&p4).await;
    let doc = w
        .until(TOPIC, |d| {
            d.get("turn").is_none()
                && d["turns"]
                    .as_array()
                    .is_some_and(|t| t.len() == 2 && t[1]["published"] == true)
        })
        .await;
    assert_eq!(doc["turns"][1]["body"]["ending"]["kind"], "restart");
    assert_eq!(doc["turns"][1]["body"]["account"], "login");
    running.stop().await.unwrap();
    w.check();
}

#[tokio::test(start_paused = true)]
async fn a_rules_update_reads_a_newly_registered_login_of_another_runtime() {
    let mut h = H::new(json!([])).await;
    h.opts.logins.remove("login");
    let agy = h.opts.logins.get_mut("other").unwrap();
    agy.runtime = "agy".into();
    agy.login_dir = false;
    let played = h.opts.played.take().unwrap();
    h.opts.played = Some(std::sync::Arc::new(move |host, login, words| {
        let (exit, mut result) = played(host, login, words);
        if words[0] == "describe" {
            result["login_dir"] = if login.login_dir {
                json!({"available":true,"how":"env","name":"CODEX_HOME"})
            } else {
                json!({"available":false})
            };
        }
        (exit, result)
    }));
    let mut initial = rules(json!([]));
    initial["seat"] = json!([]);
    initial["accounts"] = json!({"other":{"host":PLAYED_HOST,"user":own(),"runtime":"agy"}});
    h.change(initial.clone()).await;

    let running = h.start().await;
    h.p.hub
        .until(|hub| {
            messages(hub, "evt.bridge.account")
                .iter()
                .any(|m| {
                    m.body["login"] == "other"
                        && m.body["runtime"] == "agy"
                        && m.body["signed_in"] == true
                        && m.body["adaptor"]["login_dir"]["available"] == false
                })
        })
        .await;

    let dir = h.opts.data_dir.join("logins");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("login.toml"),
        format!(
            "[login]\nruntime = 'codex'\nuser = '{}'\nlogin_dir = true\n",
            own()
        ),
    )
    .unwrap();
    initial["accounts"]["login"] = json!({"host":PLAYED_HOST,"user":own(),"runtime":"codex"});
    h.change(initial).await;

    // No clock advance to the next bridge beat.
    h.p.hub
        .until(|hub| {
            messages(hub, "evt.bridge.account").iter().any(|m| {
                m.body["login"] == "login"
                    && m.body["runtime"] == "codex"
                    && m.body["signed_in"] == true
                    && m.body["adaptor"]["login_dir"]["available"] == true
            })
        })
        .await;
    running.stop().await.unwrap();
}

/// Adding, renewing and removing logins via `<data_dir>/logins/<account>.toml`
/// never touches `host.toml`: a running turn goes on and ends with its receipt,
/// while the bridge picks up the new login, immediately re-reads the renewed
/// login and drops the removed ones (hgl-ai#5684).
#[tokio::test(start_paused = true)]
async fn per_login_files_add_renew_and_remove_while_a_turn_runs() {
    use std::os::unix::fs::MetadataExt as _;

    let mut w = W::new().await;
    let host_file = w.h.opts.data_dir.join("host.toml");
    let host_text = format!(
        "[bridge]\nhost = '{PLAYED_HOST}'\nroles = '{}'\ndata_dir = '{}'\n\
         [bridge.tuning]\nusage_age_s = {}\n\
         [bridge.logins.legacy]\nuser = '{}'\nruntime = 'codex'\nlogin_dir = true\n",
        w.h.opts.roles.display(),
        w.h.opts.data_dir.display(),
        u32::MAX,
        own()
    );
    std::fs::write(&host_file, &host_text).unwrap();
    let before = std::fs::metadata(&host_file).unwrap();
    let logins_dir = w.h.opts.data_dir.join("logins");
    std::fs::create_dir_all(&logins_dir).unwrap();
    let write_login = |name: &str, text: &str| {
        let stage = logins_dir.join(format!(".tmp-{name}"));
        std::fs::write(&stage, text).unwrap();
        std::fs::rename(&stage, logins_dir.join(format!("{name}.toml"))).unwrap();
    };
    let entry = format!(
        "[login]\nruntime = 'codex'\nuser = '{}'\nlogin_dir = true\n",
        own()
    );
    write_login("login", &entry);
    w.h.opts.file = Some(host_file.clone());
    w.h.opts.logins.clear();

    let now = w.h.p.clock.now();
    says(&w, figures(GUARDED, now));
    let mut added_fig = figures("112233445566", now);
    added_fig["login"] = json!("added");
    std::fs::write(w.h.opts.data_dir.join("usage.added"), added_fig.to_string()).unwrap();
    let mut legacy_fig = figures("665544332211", now);
    legacy_fig["login"] = json!("legacy");
    std::fs::write(
        w.h.opts.data_dir.join("usage.legacy"),
        legacy_fig.to_string(),
    )
    .unwrap();

    let receipt: Value = serde_json::from_slice(
        &std::fs::read(contracts().join("roles/evt.roles.receipt.v2.examples/ok/batch.json"))
            .unwrap(),
    )
    .unwrap();
    let mut answer = quiet();
    answer["messages"] = json!([{
        "kind": "evt.roles.receipt",
        "body": receipt["body"],
        "about": {"repo": "demo", "pr": 41, "head": H1},
    }]);
    w.roles.answer(1, answer);
    w.roles.gate(1);

    let running = w.start().await;
    w.read(1).await;
    w.bind("review", 1).await;
    let review_doc = "doc.bridge.seat.worker.review.demo.12";
    let note = w
        .note("review", "r1", "note.assign", json!({"text": "review"}))
        .await;
    w.until(review_doc, |d| d["turn"]["prepared"].is_object())
        .await;

    // While the turn runs: add a new login and renew `login` without touching host.toml.
    write_login("added", &entry);
    says(&w, figures("8b4d0f2c3e55", w.h.p.clock.now()));
    write_login("login", &entry);
    w.beats(1).await;

    w.h.p
        .hub
        .until(|hub| {
            let events = messages(hub, "evt.bridge.account");
            let saw_added = events
                .iter()
                .any(|m| m.body["login"] == "added" && m.body["account"] == "112233445566");
            let saw_renewed = events
                .iter()
                .any(|m| m.body["login"] == "login" && m.body["account"] == "8b4d0f2c3e55");
            saw_added && saw_renewed
        })
        .await;

    // host.toml was never touched (same device, inode and content).
    let after = std::fs::metadata(&host_file).unwrap();
    assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
    assert_eq!(std::fs::read_to_string(&host_file).unwrap(), host_text);

    // Release the turn: it finishes cleanly and emits its receipt.
    w.roles.release(&w.h.p.hub, 1).await;
    w.h.ack(&note).await;
    let doc = w
        .until(review_doc, |d| {
            d.get("turn").is_none()
                && d["turns"]
                    .as_array()
                    .is_some_and(|t| t.len() == 1 && t[0]["published"] == true)
        })
        .await;
    assert_eq!(doc["turns"][0]["body"]["outcome"], "clean", "{doc}");
    assert_eq!(w.h.events("evt.roles.receipt").len(), 1);

    // Adding a login of a missing runtime updates live `programs` health at the
    // next beat, and removing it (along with `added` and tombstoned `legacy`)
    // clears the warning — still without touching host.toml.
    let missing = format!(
        "[login]\nruntime = 'none-such'\nuser = '{}'\nlogin_dir = true\n",
        own()
    );
    write_login("missing", &missing);
    says(&w, figures("9c5e1a3d4f66", w.h.p.clock.now()));
    write_login("login", &entry);
    w.beats(1).await;
    w.h.p
        .hub
        .until(|hub| {
            messages(hub, "evt.bridge.account")
                .iter()
                .any(|m| m.body["login"] == "login" && m.body["account"] == "9c5e1a3d4f66")
        })
        .await;
    let health_checks = async |w: &W| -> Vec<Value> {
        let op = w.h.p.connect("operator");
        let draft = Draft::new("req.bridge.health", json!({}));
        let until = w.h.p.clock.now() + chrono::Duration::seconds(60);
        let health = op.request(draft, until).await.unwrap();
        let Answer::Reply(reply) = health else {
            panic!("missing health reply");
        };
        reply.body["value"]["checks"].as_array().unwrap().clone()
    };
    let checks = health_checks(&w).await;
    let programs = checks.iter().find(|c| c["name"] == "programs").unwrap();
    assert_eq!(programs["level"], "warn", "{programs}");
    assert!(
        programs["detail"]
            .as_str()
            .is_some_and(|d| d.contains("seat-none-such")),
        "{programs}"
    );

    // Remove the missing-runtime login, the added login, and the legacy host.toml
    // login via tombstone, still without touching host.toml. Renewing `login`
    // in the same beat gives an event barrier confirming the beat ran.
    std::fs::remove_file(logins_dir.join("missing.toml")).unwrap();
    std::fs::remove_file(logins_dir.join("added.toml")).unwrap();
    write_login("legacy", "[login]\nremoved = true\n");
    says(&w, figures("aa11bb22cc33", w.h.p.clock.now()));
    write_login("login", &entry);
    w.beats(1).await;
    w.h.p
        .hub
        .until(|hub| {
            messages(hub, "evt.bridge.account")
                .iter()
                .any(|m| m.body["login"] == "login" && m.body["account"] == "aa11bb22cc33")
        })
        .await;
    let checks = health_checks(&w).await;
    let programs = checks.iter().find(|c| c["name"] == "programs").unwrap();
    assert_eq!(programs["level"], "ok", "{programs}");
    let check_names: Vec<&str> = checks.iter().filter_map(|c| c["name"].as_str()).collect();
    assert!(check_names.contains(&"login login"), "{check_names:?}");
    assert!(!check_names.contains(&"login missing"), "{check_names:?}");
    assert!(!check_names.contains(&"login added"), "{check_names:?}");
    assert!(!check_names.contains(&"login legacy"), "{check_names:?}");
    let final_meta = std::fs::metadata(&host_file).unwrap();
    let final_id = (final_meta.dev(), final_meta.ino());
    assert_eq!(final_id, (before.dev(), before.ino()));

    running.stop().await.unwrap();
    w.check();
}
