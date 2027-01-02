//! hgl-ai#8747: a start whose list of builds cannot be read waits for it. Each cut fails one
//! read of the held copy, as the hub's incomplete list does, and not the making of the copy.
use super::*;

const LINT: &str = "[[step]]\nname='lint'\nrun='true'\n";
const LIST: &str = "newest:doc.builder.build.";

impl Site {
    /// The next `n` reads of the list fail.
    fn unlist(&self, n: usize) {
        for _ in 0..n {
            self.memory.cut(LIST, 0);
        }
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

fn says_wait(row: &Value) -> bool {
    let reason = row["reason"].as_str().unwrap_or_default();
    reason.contains("the list of builds could not be read") && reason.ends_with("it is read again")
}

#[tokio::test(start_paused = true)]
async fn a_build_says_that_it_waits_for_the_list_and_then_runs() {
    let mut site = Site::new(LINT).await;
    site.unlist(3);
    site.submit(FIRST).await;
    let row = site.waits_for_list(FIRST).await;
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
    for after in 0..8 {
        let mut site = site().await;
        let wait = Arc::new(Mutex::new(false));
        let seen = wait.clone();
        let h = Faulty::picked(&site.h, move |_, _, value| {
            *seen.lock().unwrap() |= says_wait(value);
            Fault::No
        });
        site.memory.cut(LIST, after);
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
    site.unlist(1);
    let (told, mut parts) = tokio::sync::mpsc::unbounded_channel();
    let cancel = Cancel::default();
    let prepared = worker.prepare_packages(site.h.as_ref(), &input, job, &cancel, &told);
    let retry = crate::waits::Waits::default().result_retry;
    let retry = chrono::Duration::from_std(retry).unwrap();
    let due = async {
        while site.armed.recv().await.unwrap() != retry {}
        site.clock.advance(retry);
    };
    let (prepared, ()) = tokio::join!(prepared, due);
    // The scripted checkout has no list of a release, which is read after the builds.
    let error = prepared.err().expect("no release list");
    assert!(!error.is::<crate::service::listed::Unlisted>(), "{error}");
    let part = "prepare: packages of the release";
    assert_eq!(parts.try_recv().unwrap(), part);
    let waits = parts.try_recv().unwrap();
    assert!(waits.starts_with(part) && waits.ends_with("it is read again"));
    assert_eq!(parts.try_recv().unwrap(), part);
}

#[tokio::test(start_paused = true)]
async fn a_lost_answer_to_the_statement_does_not_end_the_build() {
    for clearing in [false, true] {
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
                true => Fault::Lost,
                false => Fault::No,
            }
        });
        site.unlist(2);
        site.worker.submit(h, site.ask(FIRST)).await.unwrap();
        let row = site.ended_after_tries(FIRST).await;
        assert_eq!(row["status"], "pass", "{clearing}: {row}");
        site.worker.drained().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_stop_ends_the_wait_and_frees_the_place() {
    let site = Site::new(LINT).await;
    site.unlist(1);
    site.submit(FIRST).await;
    site.waits_for_list(FIRST).await;
    // The clock stands still, so no try comes.
    let (row, _) = site.worker.stop(site.h.as_ref(), FIRST).await.unwrap();
    assert_eq!(row.value["status"], "not-run", "{}", row.value);
    assert_eq!(row.value["not_run_cause"], "ended", "{}", row.value);
    site.worker.drained().await;
    site.submit(SECOND).await;
    let next = site.ended(SECOND).await;
    assert_eq!(next["status"], "pass", "{next}");
}

/// The next builder takes it from the queue.
#[tokio::test(start_paused = true)]
async fn a_queued_build_that_waits_stays_queued_when_the_builder_stops() {
    let site = Site::new(LINT).await;
    let ask = site.packaging(FIRST, 1);
    site.h.doc_create(&key(FIRST), ask).await.unwrap();
    site.unlist(1);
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
    site.unlist(1);
    for (id, ask) in [(FIRST, other), (SECOND, unmatched)] {
        site.worker.submit(site.h.clone(), ask).await.unwrap();
        // No try is due: the clock stands still.
        let row = site.ended(id).await;
        assert_eq!(row["status"], "not-run", "{row}");
        assert!(!says_wait(&row), "{row}");
        site.worker.drained().await;
    }
}
