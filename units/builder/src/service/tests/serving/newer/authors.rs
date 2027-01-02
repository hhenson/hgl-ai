//! hgl-ai#8303: an author's own build that finds no place, or that the operator ends, is
//! answered and not made again.
use super::*;
use crate::service::{authors::no_place, handover::end_doc};
use hgl_ai_kit::{Level, clock::Clock as _};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(1200);

fn minutes(n: i64) -> chrono::Duration {
    chrono::Duration::minutes(n)
}

fn of_another_task(m: &mut Value) {
    m["env"]["seat_parts"]["issue"] = 13.into();
    m["env"]["about"]["issue"] = 13.into();
    m["body"]["issue"] = 13.into();
}

impl Site {
    /// `wait`: `waits.author_wait`. One TEST slot, occupied by a running build until dropped.
    async fn answering(wait: Duration) -> (Self, queue::Hold) {
        let (site, busy) = Self::of_authors_busy().await;
        site.author_wait(wait);
        (site, busy)
    }

    fn author_wait(&self, wait: Duration) {
        let waits = json!({"author_wait":wait.as_secs()});
        let live = &self.worker.lane.cfg.waits;
        live.apply_rules(waits, || Ok(())).unwrap();
    }

    async fn control(&self, state: &str) {
        let name = "doc.builder.control.host-a";
        owner::replace(self.h.as_ref(), name, json!({"state":state}))
            .await
            .unwrap();
    }

    /// The build that `m` asks for, as a builder left it that was then killed.
    async fn queued(&self, m: &Message) {
        let row = self.row(m).await;
        let name = key(row["id"].as_str().unwrap());
        self.h.doc_create(&name, row).await.unwrap();
    }

    /// The build `id` is queued and waits, as its record says by now, for `what`.
    /// Paused time moves on only once nothing else does, so the limit takes no real time.
    async fn waits(&self, id: &str, what: &str) {
        let mut rows = self.h.doc_watch(&key(id)).await.unwrap();
        let limit = tokio::time::Instant::now() + Duration::from_secs(3600);
        let mut reason = Value::Null;
        while !reason.as_str().is_some_and(|r| r.contains(what)) {
            // test-sleeps: exception: hang guard in paused time around the wait for a record event
            let next = tokio::time::timeout_at(limit, rows.next()).await;
            let Ok(next) = next else {
                panic!("build {id} waits for {reason}, not for {what:?}");
            };
            let row = next.unwrap().unwrap().value;
            assert_eq!(row["status"], "queued", "{row}");
            reason = row["reason"].clone();
        }
    }

    /// The notes to the author of the build `id`.
    fn notes(&self, id: &str) -> Vec<Message> {
        let sent = self.memory.stored().into_iter();
        sent.map(|m| m.decode().unwrap())
            .filter(|m| m.env.kind == "note.build" && m.body["id"] == id)
            .collect()
    }

    fn check_note(&self, id: &str, reason: &str) {
        let notes = self.notes(id);
        assert_eq!(notes.len(), 1);
        let note = &notes[0];
        let errors = Contracts::built()
            .unwrap()
            .check("note.build.v2", &note.to_json());
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(note.env.v, 2);
        assert_eq!(note.body["reason"], reason);
        assert!(note.body["note_owed"].is_null());
        let ask = note.env.about.as_ref().unwrap().ask.as_deref();
        assert_eq!(ask, Some(format!("ask-{id}").as_str()));
    }

    /// The coordinator gets no second build, and the operator can still have one.
    async fn is_final(&self, id: &str, reason: &str) {
        let refused = self
            .worker
            .request(self.h.clone(), &again(id, "coordinator"))
            .await;
        assert_eq!(refused.unwrap_err().to_string(), reason);
        assert_eq!(records(self.h.as_ref()).await.unwrap().len(), 1);
        self.take(&again(id, "operator")).await;
        assert_eq!(records(self.h.as_ref()).await.unwrap().len(), 2);
    }
}

/// Where an author's build is with the list of builds as its wait for a place ends.
#[derive(Clone, Copy, Debug, PartialEq)]
enum At {
    Read,
    Pause,
    /// The list is there, and the hub does not take the end of the statement.
    Clear,
}

/// hgl-ai#8747
#[tokio::test(start_paused = true)]
async fn the_wait_for_the_list_of_builds_counts_as_one_for_a_place() {
    for at in [At::Read, At::Pause, At::Clear] {
        let (mut site, _busy) = Site::answering(WAIT).await;
        site.queued(&ask(OLD, HEAD, |_| {})).await;
        let worker = site.worker.clone();
        let waited = Mutex::new(false);
        let h = Faulty::picked(&site.h, move |call, name, value| {
            if call != "put" || name != key(OLD) || value["status"] != "queued" {
                return Fault::No;
            }
            let waits = listed::says_wait(value);
            let clears = std::mem::replace(&mut *waited.lock().unwrap(), true) && !waits;
            match clears {
                true => Fault::Away,
                false => Fault::No,
            }
        });
        let read = site.memory.gate(listed::LIST);
        if at != At::Read {
            read.open();
            site.unlist(0, if at == At::Clear { 1 } else { 1000 });
        }
        worker.start_queued(h, OLD).await.unwrap();
        read.reached().await;
        if at != At::Read {
            site.pauses().await;
        }
        if at == At::Clear {
            site.clock.advance(listed::retry());
            site.pauses().await;
        }
        site.clock.advance(minutes(20));
        tokio::select! {
            () = worker.drained() => {}
            () = site.pauses() => panic!("{at:?}: it waits past its limit"),
        }
        let row = site.saved(OLD).await;
        assert_eq!(row["status"], "not-run", "{at:?}: {row}");
        let waited = if at == At::Clear { 1215 } else { 1200 };
        let reason = no_place("host-a", Duration::from_secs(waited));
        assert_eq!(row["reason"], reason, "{at:?}: {row}");
        site.check_note(OLD, &reason);
    }
}

/// No answer goes to the author of a task that is over, and nothing names a newer build.
#[tokio::test(start_paused = true)]
async fn a_moved_build_of_an_ended_task_ends_without_the_list() {
    let (mut site, _busy) = Site::answering(WAIT).await;
    let mut row = site.row(&ask(OLD, HEAD, |_| {})).await;
    row["moved"] = json!(["host-b"]);
    row["queue_position"] = 2.into();
    row["admission"] = json!({"waits_for":"a place"});
    let task = landing::landing(
        site.h.as_ref(),
        row["repo"].as_str().unwrap(),
        row["issue"].as_u64().unwrap(),
    );
    site.h.doc_create(&key(OLD), row).await.unwrap();
    site.unlist(0, 1000);
    let worker = site.worker.clone();
    worker.start_queued(site.h.clone(), OLD).await.unwrap();
    site.pauses().await;
    let row = site.saved(OLD).await;
    assert!(listed::says_wait(&row), "{row}");
    assert_eq!(row["queue_position"], 2, "{row}");
    site.h
        .doc_create(&task, json!({"ended":true}))
        .await
        .unwrap();
    site.clock.advance(minutes(20));
    tokio::select! {
        () = worker.drained() => {}
        () = site.pauses() => panic!("its end waits for the list"),
    }
    let row = site.saved(OLD).await;
    assert_eq!(row["status"], "not-run", "{row}");
    assert_eq!(row["reason"], crate::service::absent::TASK_OVER, "{row}");
    assert_eq!(row["not_run_cause"], "ended", "{row}");
    assert!(row["queue_position"].is_null(), "{row}");
    assert!(row["admission"].is_null(), "{row}");
    assert!(site.notes(OLD).is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_build_without_a_place_ends_with_an_answer() {
    for drained in [false, true] {
        let (site, _busy) = Site::answering(WAIT).await;
        if drained {
            site.control("draining").await;
        }
        site.take(&ask(OLD, HEAD, |_| {})).await;
        let what = if drained {
            "it is drained"
        } else {
            "a TEST slot"
        };
        site.waits(OLD, what).await;
        site.clock.advance(minutes(19));
        tokio::task::yield_now().await;
        assert_eq!(site.saved(OLD).await["status"], "queued");
        site.clock.advance(minutes(1));
        let row = site.ended(OLD).await;
        let reason = no_place("host-a", WAIT);
        assert_eq!(row["status"], "not-run", "{row}");
        assert_eq!(row["reason"], reason, "{row}");
        assert_eq!(row["not_run_cause"], "ended", "{row}");
        assert_eq!(row["note_owed"], true, "{row}");
        site.worker.drained().await;
        site.check_note(OLD, &reason);
        assert_eq!(site.worker.oldest_author(), None);
        site.is_final(OLD, &reason).await;
        site.worker.quiesce();
        site.worker.drained().await;
    }
}

/// The deadline counts while no builder runs, and goes before a free place.
#[tokio::test(start_paused = true)]
async fn a_build_that_is_overdue_at_a_start_does_not_take_a_free_place() {
    let (site, busy) = Site::answering(WAIT).await;
    drop(busy);
    site.queued(&ask(OLD, HEAD, |_| {})).await;
    site.clock.advance(minutes(20));
    site.worker.reconcile_runs(site.h.clone()).await.unwrap();
    let row = site.ended(OLD).await;
    assert_eq!(row["reason"], no_place("host-a", WAIT), "{row}");
    site.worker.drained().await;
}

/// The place comes free in the same moment, before the build looks again.
#[tokio::test(start_paused = true)]
async fn a_build_takes_no_place_that_comes_with_its_deadline() {
    let (site, busy) = Site::answering(WAIT).await;
    site.take(&ask(OLD, HEAD, |_| {})).await;
    site.waits(OLD, "a TEST slot").await;
    site.clock.advance(minutes(20));
    drop(busy);
    let row = site.ended(OLD).await;
    assert_eq!(row["reason"], no_place("host-a", WAIT), "{row}");
    site.worker.drained().await;
}

/// The builder of another host would obey an ask for the end, so none is written: neither for
/// an end that is refused nor before one that is not.
#[tokio::test(start_paused = true)]
async fn the_end_of_a_gone_builders_build_has_the_reason_and_leaves_no_ask() {
    let (site, _busy) = Site::answering(WAIT).await;
    let h = site.h.as_ref();
    let mut row = site.row(&ask(OLD, HEAD, |_| {})).await;
    row["host"] = "host-b".into();
    site.h.doc_create(&key(OLD), row).await.unwrap();
    let end = json!({"way":"end","item":{"id":OLD},"reason":"hand in"});
    site.over(OLD, end.clone()).await.unwrap_err();
    assert!(!site.worker.end_asked(h, OLD).await.unwrap());
    assert_eq!(site.saved(OLD).await["status"], "queued");

    let control = "doc.builder.control.host-b";
    let retired = json!({"state":"retired"});
    site.h.doc_create(control, retired).await.unwrap();
    let write = site.memory.gate(&format!("put:{}", key(OLD)));
    let look = async {
        write.reached().await;
        assert!(!site.worker.end_asked(h, OLD).await.unwrap());
        write.open();
    };
    let (ended, ()) = tokio::join!(site.over(OLD, end), look);
    ended.unwrap();
    let reason = "ended by the operator: hand in";
    let row = site.saved(OLD).await;
    assert_eq!(row["reason"], reason, "{row}");
    assert_eq!(row["away"], "host-b", "{row}");
    site.check_note(OLD, reason);
    assert!(!site.worker.end_asked(h, OLD).await.unwrap());
}

/// A release gets no slot while an input of it is built anew.
#[tokio::test(start_paused = true)]
async fn a_build_that_waits_for_its_input_ends_with_an_answer() {
    let (site, _busy) = Site::answering(WAIT).await;
    let release = |m: &mut Value| m["body"]["unit"] = "release".into();
    let asked = ask(OLD, HEAD, release);
    let own = site.row(&asked).await;
    let mut input = record(OTHER, "pass");
    for part in ["platform", "arch"] {
        input[part] = own[part].clone();
    }
    input["repo"] = "hgl-ai".into();
    input["purpose"] = "artifact".into();
    input["replaced"] = json!({"by":NEW});
    let mut next = input.clone();
    next["id"] = NEW.into();
    next["status"] = "queued".into();
    next.as_object_mut().unwrap().remove("replaced");
    for row in [input, next] {
        let name = key(row["id"].as_str().unwrap());
        site.h.doc_create(&name, row).await.unwrap();
    }
    site.queued(&asked).await;
    site.worker.dispatch(site.h.clone(), OLD.into());
    site.waits(OLD, "which replaces one of its inputs").await;
    site.clock.advance(minutes(20));
    let row = site.ended(OLD).await;
    assert_eq!(row["reason"], no_place("host-a", WAIT), "{row}");
    site.worker.drained().await;
}

#[tokio::test(start_paused = true)]
async fn a_debuggers_build_waits_on_and_starts_later() {
    let (site, _busy) = Site::answering(WAIT).await;
    site.control("draining").await;
    site.take(&ask(OLD, HEAD, debugger)).await;
    site.take(&ask(OTHER, HEAD, of_another_task)).await;
    for id in [OLD, OTHER] {
        site.waits(id, "it is drained").await;
    }
    site.clock.advance(minutes(600));
    let row = site.ended(OTHER).await;
    assert_eq!(row["not_run_cause"], "ended", "{row}");
    site.control("active").await;
    let row = site.ended(OLD).await;
    assert_eq!(row["status"], "pass", "{row}");
    assert!(row["note_owed"].is_null(), "{row}");
    site.worker.drained().await;
}

/// The end tells how long the build had waited, so none came before the setting did.
#[tokio::test(start_paused = true)]
async fn without_the_setting_a_build_waits_on() {
    let (site, _busy) = Site::answering(Duration::ZERO).await;
    site.control("draining").await;
    site.take(&ask(OLD, HEAD, |_| {})).await;
    site.waits(OLD, "it is drained").await;
    site.clock.advance(minutes(600));
    let wait = Duration::from_secs(11 * 3600);
    site.author_wait(wait);
    site.clock.advance(minutes(60));
    let row = site.ended(OLD).await;
    assert_eq!(row["reason"], no_place("host-a", wait), "{row}");
    site.worker.drained().await;
}

/// The builder was killed between the operator's wish and the end.
#[tokio::test(start_paused = true)]
async fn a_start_ends_a_build_with_the_reason_that_the_operator_left() {
    for status in ["queued", "running"] {
        let (site, _busy) = Site::answering(WAIT).await;
        let mut row = site.row(&ask(OLD, HEAD, |_| {})).await;
        row["status"] = status.into();
        site.h.doc_create(&key(OLD), row).await.unwrap();
        let h = site.h.as_ref();
        assert!(site.worker.wish_end(h, OLD, "hand in").await.unwrap());
        // A builder that asks for the same end leaves the reason.
        site.worker.ask_end(h, OLD, None).await.unwrap();
        site.worker.reconcile_runs(site.h.clone()).await.unwrap();
        let row = site.ended(OLD).await;
        let reason = "ended by the operator: hand in";
        assert_eq!(row["reason"], reason, "{status}: {row}");
        site.worker.drained().await;
        site.check_note(OLD, reason);
        assert!(!site.worker.end_asked(h, OLD).await.unwrap(), "{status}");
    }
}

/// The ask for the end goes late, and the end that was written is no refusal.
#[tokio::test(start_paused = true)]
async fn an_end_stands_while_its_ask_cannot_be_deleted() {
    let (mut site, _busy) = Site::answering(WAIT).await;
    site.take(&ask(OLD, HEAD, |_| {})).await;
    site.worker.slots.asked().await;
    site.memory.cut(&end_doc(OLD), 1);
    let retry = site.worker.lane.cfg.waits.get().result_retry;
    let retry = chrono::Duration::from_std(retry).unwrap();
    let (worker, h, clock) = (site.worker.clone(), site.h.clone(), site.clock.clone());
    let end = tokio::spawn(async move {
        let body = json!({"way":"end","item":{"id":OLD},"reason":"hand in"});
        let ov = serde_json::from_value(body.clone()).unwrap();
        worker.way(h, &message(&body), &ov).await
    });
    while site.armed.recv().await.unwrap() != retry {}
    assert!(site.worker.end_asked(site.h.as_ref(), OLD).await.unwrap());
    assert_eq!(site.saved(OLD).await["status"], "not-run");
    clock.advance(retry);
    end.await.unwrap().unwrap();
    assert!(!site.worker.end_asked(site.h.as_ref(), OLD).await.unwrap());
    site.worker.drained().await;
}

#[tokio::test(start_paused = true)]
async fn the_operators_end_is_an_answer_and_the_last_word() {
    let (site, _busy) = Site::answering(WAIT).await;
    site.take(&ask(OLD, HEAD, |_| {})).await;
    site.worker.slots.asked().await;
    let end = json!({"way":"end","item":{"id":OLD},"reason":"hand in"});
    site.over(OLD, end).await.unwrap();
    let reason = "ended by the operator: hand in";
    let row = site.saved(OLD).await;
    assert_eq!(row["reason"], reason, "{row}");
    site.worker.drained().await;
    site.check_note(OLD, reason);
    assert!(!site.worker.end_asked(site.h.as_ref(), OLD).await.unwrap());
    site.is_final(OLD, reason).await;
    site.worker.quiesce();
    site.worker.drained().await;
}

/// Until the readers know the note, the coordinator goes on asking again.
#[tokio::test(start_paused = true)]
async fn without_the_setting_an_end_stays_as_it_was() {
    let (site, _busy) = Site::answering(Duration::ZERO).await;
    site.take(&ask(OLD, HEAD, |_| {})).await;
    site.worker.slots.asked().await;
    let end = json!({"way":"end","item":{"id":OLD},"reason":"hand in"});
    site.over(OLD, end).await.unwrap();
    let row = site.saved(OLD).await;
    assert_eq!(row["reason"], "ended", "{row}");
    assert!(row["note_owed"].is_null(), "{row}");
    assert!(site.notes(OLD).is_empty());
    site.take(&again(OLD, "coordinator")).await;
    site.worker.quiesce();
    site.worker.drained().await;
}

/// The newer build answers the author, so the older one owes no note.
#[tokio::test(start_paused = true)]
async fn a_replaced_build_owes_no_note() {
    let (site, _busy) = Site::answering(WAIT).await;
    site.take(&ask(OLD, &other_head(), |_| {})).await;
    site.worker.slots.asked().await;
    site.take(&ask(NEW, HEAD, |_| {})).await;
    site.replaced(OLD).await;
    assert!(site.saved(OLD).await["note_owed"].is_null());
    assert!(site.notes(OLD).is_empty());
    site.worker.quiesce();
    site.worker.drained().await;
}

/// A refused `override end` must not leave `doc.builder.end.<id>` on the hub or cancel a
/// beside build when the successor is already stopping or the build moved to another host.
#[tokio::test(start_paused = true)]
async fn a_refused_end_override_leaves_no_wish_behind() {
    // Case 1: predecessor runs `OLD` while successor is already stopping (`end_running`).
    let (site, _busy) = Site::answering(WAIT).await;
    let h = site.h.as_ref();
    let old = crate::live::Live::new(&site.worker.lane.cfg.root);
    assert!(old.take(OLD).unwrap());
    let mut row = site.row(&ask(OLD, HEAD, |_| {})).await;
    row["status"] = "running".into();
    h.doc_create(&key(OLD), row).await.unwrap();
    let _beside = site.worker.look_beside(h).await.unwrap();
    site.worker.end_running();
    let end = json!({"way":"end","item":{"id":OLD},"reason":"stop"});
    site.over(OLD, end.clone()).await.unwrap_err();
    assert!(!site.worker.end_asked(h, OLD).await.unwrap());
    assert_eq!(site.saved(OLD).await["status"], "running");
    old.release(OLD);
    drop(old);

    // Case 2: build moves to `host-b` between `place_wish` and `end`.
    let (site, _busy) = Site::answering(WAIT).await;
    let h = site.h.as_ref();
    let row = site.row(&ask(OLD, HEAD, |_| {})).await;
    h.doc_create(&key(OLD), row).await.unwrap();
    let end_write = site.memory.gate(&format!("create:{}", end_doc(OLD)));
    let mover = async {
        end_write.reached().await;
        let mut d = get(h, OLD).await.unwrap();
        d.value["host"] = "host-b".into();
        h.doc_update(&d.name, d.value, d.revision).await.unwrap();
        end_write.open();
    };
    let (res, ()) = tokio::join!(site.over(OLD, end.clone()), mover);
    res.unwrap_err();
    assert!(!site.worker.end_asked(h, OLD).await.unwrap());
    let mut row = site.saved(OLD).await;
    row["status"] = "not-run".into();
    row["reason"] = "host fault".into();
    site.worker.obey_wish(h, &mut row).await.unwrap();
    assert_eq!(row["reason"], "host fault");
    assert!(row["note_owed"].is_null());

    // Case 3: successor begins stopping while waiting for predecessor after writing the wish.
    let (site, _busy) = Site::answering(WAIT).await;
    let h = site.h.as_ref();
    let old = crate::live::Live::new(&site.worker.lane.cfg.root);
    assert!(old.take(OLD).unwrap());
    let mut row = site.row(&ask(OLD, HEAD, |_| {})).await;
    row["status"] = "running".into();
    h.doc_create(&key(OLD), row).await.unwrap();
    let beside = site.worker.look_beside(h).await.unwrap();
    let mut follows = Box::pin(site.worker.follow_beside(&site.h, beside));
    let mut watches = h.doc_watch(&end_doc(OLD)).await.unwrap();
    let stop_after_wish = async {
        while watches.next().await.unwrap().unwrap().value.is_null() {}
        site.worker.end_running();
    };
    let override_res = tokio::select! {
        ended = &mut follows => panic!("{ended:?}"),
        (res, ()) = async { tokio::join!(site.over(OLD, end), stop_after_wish) } => res,
    };
    override_res.unwrap_err();
    assert!(!site.worker.end_asked(h, OLD).await.unwrap());
    old.release(OLD);
}

#[tokio::test(start_paused = true)]
async fn health_shows_the_age_of_the_oldest_and_warns_when_it_is_late() {
    let (site, busy) = Site::answering(Duration::ZERO).await;
    let check = || site.worker.authors_check(site.clock.now());
    assert_eq!(check().level, Level::Ok);
    site.take(&ask(OLD, HEAD, |_| {})).await;
    site.worker.slots.asked().await;
    site.clock.advance(minutes(30));
    assert_eq!(check().level, Level::Ok);
    assert!(check().detail.contains("1800s"), "{:?}", check());
    site.clock.advance(minutes(1));
    assert_eq!(check().level, Level::Warn);
    assert!(check().detail.contains(OLD), "{:?}", check());
    drop(busy);
    site.ended(OLD).await;
    assert_eq!(check().level, Level::Ok);
    site.worker.drained().await;
}

/// hgl-ai#8850: a TEST build whose repository has a missing or 0 `builder.test_slots` key is
/// refused at once as a settings fault, and an implementor's seat hears it via `note.build.v2`.
#[tokio::test(start_paused = true)]
async fn a_test_build_without_a_test_slot_is_refused_at_once_for_missing_key_and_zero() {
    for (case, slots, detail) in [
        ("missing", BTreeMap::new(), "is not set in the rules"),
        ("zero", BTreeMap::from([("hgl-ai".to_owned(), 0)]), "is 0"),
    ] {
        let site = Site::with(LINT, |r| r.slots = Some(2)).await;
        site.worker.slots.resize(2, slots);
        let want = format!(
            "settings fault: no TEST slot on host-a for hgl-ai: \
             builder.test_slots.host-a.hgl-ai {detail}"
        );

        // Implementor's TEST build ends not-run immediately and notifies the task's seat.
        site.take(&ask(OLD, HEAD, |_| {})).await;
        let row = site.saved(OLD).await;
        assert_eq!(row["status"], "not-run", "{case}: {row}");
        assert_eq!(row["reason"], want, "{case}: {row}");
        assert!(row["queue_position"].is_null(), "{case}: {row}");
        assert!(row["not_run_cause"].is_null(), "{case}: {row}");
        assert_eq!(row["note_owed"], true, "{case}: {row}");
        assert_eq!(row["published"], true, "{case}: {row}");
        site.check_note(OLD, &want);

        let status = crate::render::status(&row);
        assert!(
            status.contains("NOT-RUN (settings fault)"),
            "{case}: {status}"
        );
        assert!(status.contains(&want), "{case}: {status}");
        assert!(!status.contains("queue:"), "{case}: {status}");
        assert!(!status.contains("position "), "{case}: {status}");

        // Coordinator gets no retry; operator's retry is refused until slots are raised.
        for sender in ["coordinator", "operator"] {
            let err = site
                .worker
                .request(site.h.clone(), &again(OLD, sender))
                .await
                .unwrap_err()
                .to_string();
            assert_eq!(err, want, "{case} {sender}: {err}");
        }

        // Operator's direct iterate request is refused at once with no build record created.
        let op = ask(OTHER, HEAD, |m| {
            m["env"]["sender"] = "operator".into();
            m["env"].as_object_mut().unwrap().remove("role");
            m["env"].as_object_mut().unwrap().remove("seat_parts");
        });
        let err = site
            .worker
            .request(site.h.clone(), &op)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(err, want, "{case} operator: {err}");
        assert!(site.h.doc_get(&key(OTHER)).await.unwrap().is_none());

        // Debugger's iterate build needs no TEST slot and still runs.
        site.take(&ask(NEW, HEAD, debugger)).await;
        assert_eq!(site.ended(NEW).await["status"], "pass", "{case}");
        site.worker.drained().await;

        // Raising test_slots lets operator's `again` proceed.
        site.test_slots(1);
        let reply = site.take(&again(OLD, "operator")).await;
        let retry = reply.value.unwrap()["id"].as_str().unwrap().to_owned();
        assert_eq!(site.ended(&retry).await["status"], "pass", "{case}");
        site.worker.drained().await;
    }
}

/// hgl-ai#8850: a queued TEST build ends at once when `builder.test_slots` drops to 0 or is
/// removed, clearing its queue position and notifying the task's seat.
#[tokio::test(start_paused = true)]
async fn a_queued_test_build_ends_at_once_when_test_slots_drop_to_zero_or_are_removed() {
    for (case, next_slots, detail) in [
        ("removed", BTreeMap::new(), "is not set in the rules"),
        ("zero", BTreeMap::from([("hgl-ai".to_owned(), 0)]), "is 0"),
    ] {
        let (site, _busy) = Site::of_authors_busy().await;
        site.take(&ask(OLD, HEAD, |_| {})).await;
        site.waits(OLD, "a TEST slot").await;
        assert_eq!(site.saved(OLD).await["queue_position"], 1);

        site.worker.slots.resize(2, next_slots);
        let row = site.ended(OLD).await;
        let want = format!(
            "settings fault: no TEST slot on host-a for hgl-ai: \
             builder.test_slots.host-a.hgl-ai {detail}"
        );
        assert_eq!(row["status"], "not-run", "{case}: {row}");
        assert_eq!(row["reason"], want, "{case}: {row}");
        assert!(row["queue_position"].is_null(), "{case}: {row}");
        assert_eq!(row["note_owed"], true, "{case}: {row}");
        site.worker.drained().await;
        site.check_note(OLD, &want);
    }
}

/// hgl-ai#8850 review finding 1: before rules have loaded at startup, TEST builds are not
/// falsely refused or terminated; once rules load, they either run or end with settings fault.
#[tokio::test(start_paused = true)]
async fn unloaded_rules_at_startup_hold_test_builds_until_rules_apply() {
    // Subcase A: rules later load with 1 slot -> recovered & new builds both run and pass.
    let site = Site::with(LINT, |r| r.slots = Some(2)).await;
    site.take(&ask(OLD, HEAD, |_| {})).await;
    site.waits(OLD, "waits for rules to load on host-a").await;
    assert_eq!(site.saved(OLD).await["status"], "queued");
    site.test_slots(1);
    assert_eq!(site.ended(OLD).await["status"], "pass");
    site.worker.drained().await;

    // Subcase B: rules later load with missing key (still empty map!) or explicit 0 ->
    // waiting build wakes immediately and ends with settings fault + note.build.v2.
    for (case, slots, detail) in [
        ("missing", BTreeMap::new(), "is not set in the rules"),
        ("zero", BTreeMap::from([("hgl-ai".to_owned(), 0)]), "is 0"),
    ] {
        let site = Site::with(LINT, |r| r.slots = Some(2)).await;
        site.take(&ask(OLD, HEAD, |_| {})).await;
        site.waits(OLD, "waits for rules to load on host-a").await;
        site.worker.slots.resize(2, slots);
        let row = site.ended(OLD).await;
        let want = format!(
            "settings fault: no TEST slot on host-a for hgl-ai: \
             builder.test_slots.host-a.hgl-ai {detail}"
        );
        assert_eq!(row["status"], "not-run", "{case}: {row}");
        assert_eq!(row["reason"], want, "{case}: {row}");
        assert!(row["queue_position"].is_null(), "{case}: {row}");
        assert_eq!(row["note_owed"], true, "{case}: {row}");
        site.worker.drained().await;
        site.check_note(OLD, &want);
    }
}

/// hgl-ai#8850 review finding 2: a coordinator retry of an answerable TEST build whose
/// host now has missing/0 `test_slots` ends `not-run` with `note.build.v2`, while an
/// operator retry is refused and a pending build still fails the state check first.
#[tokio::test(start_paused = true)]
async fn a_coordinator_retry_without_test_slots_notifies_the_seat() {
    for (case, slots, detail) in [
        ("missing", BTreeMap::new(), "is not set in the rules"),
        ("zero", BTreeMap::from([("hgl-ai".to_owned(), 0)]), "is 0"),
    ] {
        let site = Site::with(LINT, |r| r.slots = Some(2)).await;
        site.worker.slots.resize(2, slots);
        let want = format!(
            "settings fault: no TEST slot on host-a for hgl-ai: \
             builder.test_slots.host-a.hgl-ai {detail}"
        );

        // Pending build still fails the state check before the settings fault check.
        let pending_row = site.row(&ask(OTHER, HEAD, |_| {})).await;
        site.h.doc_create(&key(OTHER), pending_row).await.unwrap();
        let err = site
            .worker
            .request(site.h.clone(), &again(OTHER, "coordinator"))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("still in force"), "{case}: {err}");

        // Ended build without note_owed (e.g. "builder restarted"): operator retry is
        // refused, coordinator retry ends not-run with note.build.v2 for the seat.
        let mut old = site.row(&ask(OLD, HEAD, |_| {})).await;
        old["status"] = "not-run".into();
        old["not_run_cause"] = "ended".into();
        old["reason"] = "builder restarted".into();
        old["published"] = true.into();
        site.h.doc_create(&key(OLD), old).await.unwrap();

        let err = site
            .worker
            .request(site.h.clone(), &again(OLD, "operator"))
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(err, want, "{case} operator: {err}");

        let reply = site.take(&again(OLD, "coordinator")).await;
        let retry = reply.value.unwrap()["id"].as_str().unwrap().to_owned();
        let row = site.saved(&retry).await;
        assert_eq!(row["status"], "not-run", "{case}: {row}");
        assert_eq!(row["reason"], want, "{case}: {row}");
        assert!(row["queue_position"].is_null(), "{case}: {row}");
        assert_eq!(row["note_owed"], true, "{case}: {row}");
        assert_eq!(row["published"], true, "{case}: {row}");
        let notes = site.notes(&retry);
        assert_eq!(notes.len(), 1, "{case}");
        assert_eq!(notes[0].env.v, 2, "{case}");
        assert_eq!(notes[0].body["reason"], want, "{case}");
    }
}

/// hgl-ai#8850 review finding 4: a late delivery of a superseded ask when `test_slots` is
/// missing/0 ends superseded without sending a spurious `note.build.v2`.
#[tokio::test(start_paused = true)]
async fn a_late_superseded_ask_without_test_slots_ends_superseded_with_no_note() {
    let site = Site::with(LINT, |r| r.slots = Some(2)).await;
    site.worker.slots.resize(2, BTreeMap::new());
    site.take(&ask(NEW, HEAD, |_| {})).await;
    assert_eq!(site.notes(NEW).len(), 1);

    site.take(&ask(OLD, &other_head(), |_| {})).await;
    let old = site.saved(OLD).await;
    assert_eq!(old["status"], "not-run", "{old}");
    assert_eq!(old["superseded_by"], NEW, "{old}");
    assert_eq!(old["not_run_cause"], "ended", "{old}");
    assert_eq!(old["reason"], superseded::reason(NEW), "{old}");
    assert!(old["note_owed"].is_null(), "{old}");
    assert!(site.notes(OLD).is_empty());
}
