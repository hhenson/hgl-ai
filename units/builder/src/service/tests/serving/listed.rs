//! hgl-ai#8747: a start whose list of builds cannot be read waits for it. Each fault is of one
//! read of the held copy, and not of the making of the copy.
use super::*;
use crate::service::landing::UnitTurn;

const LINT: &str = "[[step]]\nname='lint'\nrun='true'\n";
pub(super) const LIST: &str = "newest:doc.builder.build.";

impl Site {
    /// After `whole` more reads of the list the next `n` are incomplete, as NATS gives them.
    pub(super) fn unlist(&self, whole: usize, n: usize) {
        let mut reads = self.worker.history.incomplete.lock().unwrap();
        reads.extend(std::iter::repeat_n(false, whole));
        reads.extend(std::iter::repeat_n(true, n));
    }

    /// The next pause before another read or write has begun.
    pub(super) async fn pauses(&mut self) {
        while self.armed.recv().await.unwrap() != retry() {}
    }

    /// The record once it says that the build waits for the list.
    async fn waits_for_list(&self, id: &str) -> Value {
        let mut rows = self.h.doc_watch(&key(id)).await.unwrap();
        loop {
            let row = rows.next().await.unwrap().unwrap().value;
            if says_wait(&row) {
                return row;
            }
            assert!(pending(&row), "ended before it waited: {row}");
        }
    }
}

pub(super) fn retry() -> chrono::Duration {
    chrono::Duration::from_std(crate::waits::Waits::default().result_retry).unwrap()
}

const INCOMPLETE: &str =
    "the hub answered, but its list of builds could not be read whole; it is read again";

pub(super) fn says_wait(row: &Value) -> bool {
    let reason = row["reason"].as_str().unwrap_or_default();
    reason == INCOMPLETE
        || reason.starts_with("the list of builds could not be read: ")
            && reason.ends_with("; it is read again")
}

#[tokio::test(start_paused = true)]
async fn a_build_says_that_it_waits_for_the_list_and_then_runs() {
    let mut site = Site::new(LINT).await;
    site.unlist(0, 3);
    site.submit(FIRST).await;
    let row = site.waits_for_list(FIRST).await;
    assert_eq!(row["reason"], INCOMPLETE);
    assert_eq!(row["status"], "running", "{row}");
    assert_eq!(row["phase"], "read: list of builds", "{row}");
    assert!(site.script.tree.lock().unwrap().makes.is_empty());

    let row = site.ended_after_tries(FIRST).await;
    assert_eq!(row["status"], "pass", "{row}");
    assert!(row["reason"].is_null(), "{row}");
    site.worker.drained().await;
}

/// The build passes whichever of its reads finds no list.
async fn passes_without_any_read(site: impl AsyncFn() -> Site, ask: impl Fn(&Site) -> Value) {
    let mut waited = 0;
    for (after, incomplete) in (0..8).flat_map(|n| [(n, false), (n, true)]) {
        let mut site = site().await;
        let wait = Arc::new(Mutex::new(false));
        let seen = wait.clone();
        let h = Faulty::picked(&site.h, move |_, _, value| {
            *seen.lock().unwrap() |= says_wait(value);
            Fault::No
        });
        match incomplete {
            true => site.unlist(after, 1),
            false => site.memory.cut(LIST, after),
        }
        let ask = ask(&site);
        site.worker.submit(h, ask).await.unwrap();
        let row = site.ended_after_tries(FIRST).await;
        assert_eq!(row["status"], "pass", "read {after}: {row}");
        assert!(row["reason"].is_null(), "read {after}: {row}");
        site.worker.drained().await;
        waited += usize::from(*wait.lock().unwrap());
    }
    assert!(waited > 0);
}

#[tokio::test(start_paused = true)]
async fn no_read_of_a_gate_ends_it() {
    let ask = |site: &Site| {
        let mut ask = site.ask(FIRST);
        ask["purpose"] = "gate".into();
        ask["base"] = crate::lane::scripted::MAIN.into();
        let request = &mut ask["asked"]["request"];
        request["env"]["about"] = json!({"repo":"hgl-ai","issue":12});
        let body = &mut request["body"];
        body["purpose"] = "gate".into();
        body["base"] = crate::lane::scripted::MAIN.into();
        ask
    };
    passes_without_any_read(async || Site::new(LINT).await, ask).await;
}

#[tokio::test(start_paused = true)]
async fn no_read_of_an_authors_build_ends_it() {
    let site = async || {
        let site = Site::new(LINT).await;
        // Without a TEST slot no build of an author starts.
        let tests = BTreeMap::from([("hgl-ai".to_owned(), 1)]);
        site.worker.slots.resize(1, tests);
        site
    };
    let ask = |site: &Site| {
        let mut ask = site.ask(FIRST);
        ask["purpose"] = "iterate".into();
        let request = &mut ask["asked"]["request"];
        request["body"]["purpose"] = "iterate".into();
        request["env"]["sender"] = "bridge.host-a".into();
        request["env"]["role"] = "implementor".into();
        request["env"]["seat_parts"] =
            json!({"kind":"worker","role":"impl","repo":"hgl-ai","issue":12});
        ask
    };
    passes_without_any_read(site, ask).await;
}

/// It looks for a newer landing while it is queued, and for its unit's turn on all hosts.
#[tokio::test(start_paused = true)]
async fn no_read_of_a_landed_package_ends_it() {
    let ask = |site: &Site| site.packaging(FIRST, 1);
    passes_without_any_read(Site::of_landings, ask).await;
}

#[tokio::test(start_paused = true)]
async fn a_release_waits_for_the_list_of_its_packages() {
    let mut site = Site::new(LINT).await;
    let mut input = site.ask(FIRST);
    let worker = site.worker.clone();
    let job = worker
        .lane
        .prepare(&input, &[], &Default::default())
        .unwrap();
    input["unit"] = "release".into();
    site.unlist(0, 1);
    let (told, mut parts) = tokio::sync::mpsc::unbounded_channel();
    let cancel = Cancel::default();
    let h = site.h.clone();
    let prepared = worker.prepare_packages(h.as_ref(), &input, job, &cancel, &told);
    tokio::pin!(prepared);
    tokio::select! {
        biased;
        ended = &mut prepared => panic!("ended before it waited: {:?}", ended.err()),
        () = site.pauses() => site.clock.advance(retry()),
    }
    let error = tokio::select! {
        biased;
        ended = &mut prepared => ended.err().expect("no release list"),
        () = site.pauses() => panic!("the list is whole now"),
    };
    // The scripted checkout has no list of a release, which is read after the builds.
    assert!(!error.is::<crate::service::listed::Unlisted>(), "{error}");
    let part = "prepare: packages of the release";
    assert_eq!(parts.try_recv().unwrap(), Part::new(part));
    let waits = parts.try_recv().unwrap();
    assert_eq!(waits.phase, part);
    assert_eq!(waits.waits_for.as_deref(), Some(INCOMPLETE));
    assert_eq!(parts.try_recv().unwrap(), Part::new(part));
}

#[tokio::test(start_paused = true)]
async fn a_failed_write_of_the_statement_does_not_end_the_build() {
    let cases = [Fault::Lost, Fault::Away].map(|fault| [(false, fault), (true, fault)]);
    for (clearing, fault) in cases.into_iter().flatten() {
        let mut site = Site::new(LINT).await;
        let (waited, lost) = (Mutex::new(false), Mutex::new(false));
        let h = Faulty::picked(&site.h, move |call, name, value| {
            if call != "put" || name != key(FIRST) {
                return Fault::No;
            }
            let waiting = says_wait(value);
            let due = match clearing {
                true => *waited.lock().unwrap() && !waiting,
                false => waiting,
            };
            *waited.lock().unwrap() |= waiting;
            match due && !std::mem::replace(&mut *lost.lock().unwrap(), due) {
                true => fault,
                false => Fault::No,
            }
        });
        site.unlist(0, 2);
        site.worker.submit(h, site.ask(FIRST)).await.unwrap();
        let row = site.ended_after_tries(FIRST).await;
        assert_eq!(row["status"], "pass", "{clearing}: {row}");
        site.worker.drained().await;
    }
}

/// The start has changed the record only here by then: the hub's is not equal to it.
#[tokio::test(start_paused = true)]
async fn a_statement_that_the_hub_refused_is_made_again() {
    let mut site = Site::new(LINT).await;
    site.submit(FIRST).await;
    assert_eq!(site.ended(FIRST).await["status"], "pass");
    site.worker.drained().await;
    let mut ask = site.ask(SECOND);
    ask["for"] = FIRST.into();
    let tries = Arc::new(Mutex::new(0));
    let seen = tries.clone();
    let h = Faulty::picked(&site.h, move |call, name, value| {
        if call != "put" || name != key(SECOND) || !says_wait(value) {
            return Fault::No;
        }
        assert_eq!(value["artifact_source"], FIRST);
        let mut tries = seen.lock().unwrap();
        *tries += 1;
        match *tries {
            1 => Fault::Away,
            _ => Fault::No,
        }
    });
    site.unlist(0, 2);
    site.worker.submit(h, ask).await.unwrap();
    site.pauses().await;
    assert!(!says_wait(&site.saved(SECOND).await));
    site.clock.advance(retry());
    site.pauses().await;
    let row = site.saved(SECOND).await;
    assert!(says_wait(&row), "{row}");
    assert_eq!(*tries.lock().unwrap(), 2);
    site.clock.advance(retry());
    let row = site.ended_after_tries(SECOND).await;
    assert!(!says_wait(&row), "{row}");
    site.worker.drained().await;
}

/// Also where the end itself finds no list, which could name a build that replaces this one.
#[tokio::test(start_paused = true)]
async fn a_stop_ends_the_wait_and_frees_the_place() {
    for (purpose, by) in [
        ("ready", None),
        ("iterate", None),
        ("iterate", Some(THIRD)),
        ("artifact", None),
        ("artifact", Some(THIRD)),
    ] {
        let mut site = match purpose {
            "iterate" => Site::of_authors(1).await,
            "artifact" => Site::of_landings().await,
            _ => Site::new(LINT).await,
        };
        let ask = match purpose {
            "iterate" => site.row(&newer::ask(FIRST, HEAD, |_| {})).await,
            "artifact" => site.packaging(FIRST, 1),
            _ => site.ask(FIRST),
        };
        site.h.doc_create(&key(FIRST), ask).await.unwrap();
        site.unlist(0, 1000);
        let (worker, h) = (site.worker.clone(), site.h.clone());
        worker.start_queued(h.clone(), FIRST).await.unwrap();
        site.waits_for_list(FIRST).await;
        site.pauses().await;
        if let Some(by) = by {
            let cancel = worker.active.lock().unwrap()[FIRST].clone();
            cancel.cancel_for(by);
        }
        let (row, _) = tokio::select! {
            ended = worker.stop(h.as_ref(), FIRST) => ended.unwrap(),
            () = site.pauses() => panic!("{purpose}: the stop waits for the list"),
        };
        let row = row.value;
        assert_eq!(row["status"], "not-run", "{purpose}: {row}");
        // A newer landing is told by its reason alone.
        let cause = (purpose != "artifact" || by.is_none()).then_some("ended");
        assert_eq!(row["not_run_cause"].as_str(), cause, "{purpose}: {row}");
        assert_eq!(row["superseded_by"].as_str(), by, "{purpose}: {row}");
        worker.drained().await;
        worker.history.incomplete.lock().unwrap().clear();
        if purpose == "ready" {
            site.submit(SECOND).await;
            let next = site.ended(SECOND).await;
            assert_eq!(next["status"], "pass", "{next}");
        }
    }
}

/// A peer that announces itself after this build has decided sees it ahead, or running.
#[tokio::test(start_paused = true)]
async fn the_end_of_a_wait_does_not_put_the_announcement_behind_a_peers() {
    let mut site = Site::of_landings().await;
    let name = key(FIRST);
    site.h
        .doc_create(&name, site.packaging(FIRST, 1))
        .await
        .unwrap();
    // The first read is for a newer landing in the queue.
    site.unlist(1, 1);
    let (worker, h) = (site.worker.clone(), site.h.clone());
    worker.start_queued(h.clone(), FIRST).await.unwrap();
    let row = site.waits_for_list(FIRST).await;
    assert_eq!(row["starting_unit"], true, "{row}");
    site.pauses().await;
    let decided = site.memory.gate(&format!("put:{name}"));
    site.clock.advance(retry());
    decided.reached().await;

    let mut peer = site.packaging(SECOND, 1);
    peer["host"] = "host-b".into();
    peer["starting_unit"] = true.into();
    h.doc_create(&key(SECOND), peer).await.unwrap();
    let peer = get(h.as_ref(), SECOND).await.unwrap();
    let mut rows = h.doc_watch(&name).await.unwrap();
    rows.next().await.unwrap().unwrap();
    // Any write after the one that is held waits for the peer's look.
    let later = site.memory.gate(&format!("put:{name}"));
    decided.open();
    let row = rows.next().await.unwrap().unwrap().value;
    let turn = worker.unit_turn(h.as_ref(), &peer).await.unwrap();
    assert!(matches!(turn, UnitTurn::Wait(id) if id == FIRST), "{row}");
    later.open();
    h.doc_delete(&key(SECOND), peer.revision).await.unwrap();
    let row = site.ended_after_tries(FIRST).await;
    assert_eq!(row["status"], "pass", "{row}");
    assert!(row["reason"].is_null(), "{row}");
}

/// Also while the hub has not answered the read.
#[tokio::test(start_paused = true)]
async fn a_queued_build_is_left_during_its_read_of_the_list() {
    let site = Site::new(LINT).await;
    let ask = site.packaging(FIRST, 1);
    site.h.doc_create(&key(FIRST), ask).await.unwrap();
    let read = site.memory.gate(LIST);
    let worker = &site.worker;
    worker.start_queued(site.h.clone(), FIRST).await.unwrap();
    read.reached().await;
    worker.quiesce();
    worker.drained().await;
    let row = site.saved(FIRST).await;
    assert_eq!(row["status"], "queued", "{row}");
}

/// The answer of the read and the takeover come together.
#[tokio::test(start_paused = true)]
async fn a_builder_that_was_taken_over_does_not_state_the_wait() {
    let site = Site::new(LINT).await;
    let stated = Arc::new(Mutex::new(false));
    let seen = stated.clone();
    let h = Faulty::picked(&site.h, move |_, _, value| {
        *seen.lock().unwrap() |= says_wait(value);
        Fault::No
    });
    let read = site.memory.gate(LIST);
    site.unlist(0, 1000);
    site.worker.submit(h, site.ask(FIRST)).await.unwrap();
    read.reached().await;
    let before = site.saved(FIRST).await;
    site.worker.fence();
    read.open();
    site.worker.drained().await;
    assert!(!*stated.lock().unwrap());
    assert_eq!(site.saved(FIRST).await, before);
}

/// The next builder takes it from the queue.
#[tokio::test(start_paused = true)]
async fn a_queued_build_that_waits_stays_queued_when_the_builder_stops() {
    let site = Site::new(LINT).await;
    let ask = site.packaging(FIRST, 1);
    site.h.doc_create(&key(FIRST), ask).await.unwrap();
    site.unlist(0, 1);
    site.worker
        .start_queued(site.h.clone(), FIRST)
        .await
        .unwrap();
    let row = site.waits_for_list(FIRST).await;
    assert_eq!(row["status"], "queued", "{row}");
    site.worker.quiesce();
    site.worker.drained().await;
    let row = site.saved(FIRST).await;
    assert_eq!(row["status"], "queued", "{row}");
    assert!(row["reason"].is_null(), "{row}");
}

#[tokio::test(start_paused = true)]
async fn a_build_that_cannot_run_here_does_not_wait_for_the_list() {
    let site = Site::new(LINT).await;
    let mut other = site.ask(FIRST);
    other["asked"]["request"]["body"]["host"] = "host-b".into();
    let mut unmatched = site.ask(SECOND);
    unmatched["for"] = THIRD.into();
    site.unlist(0, 1);
    for (id, ask) in [(FIRST, other), (SECOND, unmatched)] {
        site.worker.submit(site.h.clone(), ask).await.unwrap();
        let mut rows = site.h.doc_watch(&key(id)).await.unwrap();
        let row = loop {
            let row = rows.next().await.unwrap().unwrap().value;
            assert!(!says_wait(&row), "{row}");
            if !pending(&row) {
                break row;
            }
        };
        assert_eq!(row["status"], "not-run", "{row}");
        site.worker.drained().await;
    }
}
