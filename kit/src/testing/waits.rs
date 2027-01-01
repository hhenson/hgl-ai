//! Waits of a test on paused Tokio time that fail where they can never end.
//!
//! Paused time moves to the next timer as soon as no task can run. So a timer far ahead is
//! reached at once where nothing else is left, and after each nearer timer where there is one.
//! That is the guard of [`ends`]: it costs no real time, and a wait that can end is not cut
//! short by it.
//!
//! It is for a test with `start_paused`: on real time the guard is as far away as [`GUARD`]
//! says. Tokio does not move paused time while a `spawn_blocking` runs. It knows nothing of a
//! thread of the test's own or of another process, so a wait for one of these is no wait for
//! this module.

use std::future::Future;
use std::panic::Location;
use std::time::Duration;

use futures::StreamExt;
use serde_json::Value;

use crate::hub::Revisions;

/// How far paused time may go in one wait. It is more than any wait of a test needs, and it
/// ends a wait beside a service whose own timers never stop.
pub const GUARD: Duration = Duration::from_secs(24 * 60 * 60);

/// What `wait` gives. It panics with `what`, the test and the caller's line if nothing is left
/// that could end the wait.
#[track_caller]
pub fn ends<F: Future>(what: &str, wait: F) -> impl Future<Output = F::Output> {
    let at = Location::caller();
    async move {
        match guarded(wait).await {
            Some(given) => given,
            None => panic!("{}", never(what, at)),
        }
    }
}

/// The first value of a watched document for which `is` holds; a deletion is read as null. It
/// panics as [`ends`] does, and then also with the last record that it saw.
#[track_caller]
pub fn until(
    rows: &mut Revisions,
    what: &str,
    is: impl Fn(&Value) -> bool,
) -> impl Future<Output = Value> {
    let at = Location::caller();
    async move {
        let mut last = None;
        let seen = guarded(async {
            loop {
                match rows.next().await {
                    Some(Ok(doc)) if is(&doc.value) => return Ok(doc.value),
                    Some(Ok(doc)) => last = Some(doc),
                    Some(Err(e)) => return Err(format!("the watch failed: {e:#}")),
                    None => return Err("the watch is over".to_owned()),
                }
            }
        })
        .await;
        let why = match seen {
            Some(Ok(value)) => return value,
            Some(Err(why)) => format!("{why}, in {}", place(what, at)),
            None => never(what, at),
        };
        match last {
            Some(doc) => panic!("{why}\nlast record, {}: {}", doc.name, doc.value),
            None => panic!("{why}\nit saw no record"),
        }
    }
}

async fn guarded<F: Future>(wait: F) -> Option<F::Output> {
    // test-sleeps: exception: the one guard against a hang, on paused time, for every such wait
    tokio::time::timeout(GUARD, wait).await.ok()
}

fn never(what: &str, at: &Location<'_>) -> String {
    format!("nothing is left that could end {}", place(what, at))
}

/// The test harness names the thread of a test after it.
fn place(what: &str, at: &Location<'_>) -> String {
    let thread = std::thread::current();
    let test = thread.name().unwrap_or("a thread with no name");
    format!("the wait for {what:?} at {at}, test {test}")
}

#[cfg(test)]
mod tests {
    use std::panic::AssertUnwindSafe;

    use futures::FutureExt;
    use serde_json::json;
    use tokio::time::Instant;

    use super::*;
    use crate::hub::Hub;
    use crate::hub::memory::{MemoryClient, MemoryHub};

    const NAME: &str = "doc.demo.row";

    async fn watched(first: Value) -> (MemoryClient, Revisions) {
        let hub = MemoryHub::scripted().0.connect("demo");
        hub.doc_create(NAME, first).await.unwrap();
        let rows = hub.doc_watch(NAME).await.unwrap();
        (hub, rows)
    }

    async fn failure<T>(wait: impl Future<Output = T>) -> String {
        match AssertUnwindSafe(wait).catch_unwind().await {
            Ok(_) => panic!("the wait ended"),
            Err(said) => *said.downcast::<String>().unwrap(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_text_that_never_comes_fails_with_the_test_and_the_last_record() {
        let (_hub, mut rows) = watched(json!({"waits":"a checkout"})).await;
        let said = failure(until(&mut rows, "a place", |r| r["waits"] == "a place")).await;
        assert!(said.starts_with("nothing is left"), "{said}");
        let test = std::thread::current().name().unwrap().to_owned();
        let record = r#"last record, doc.demo.row: {"waits":"a checkout"}"#;
        for part in ["\"a place\"", file!(), &test, record] {
            assert!(said.contains(part), "{part} is not in: {said}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_service_whose_timer_never_stops_does_not_keep_the_wait() {
        let (_hub, mut rows) = watched(json!(1)).await;
        let beats = tokio::spawn(async {
            loop {
                // test-sleeps: exception: the played service's own timer, on paused time
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
        });
        let said = failure(until(&mut rows, "two", |r| *r == 2)).await;
        assert!(said.contains("last record, doc.demo.row: 1"), "{said}");
        beats.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_record_that_comes_after_hours_of_paused_time_is_given() {
        let (hub, mut rows) = watched(json!(1)).await;
        let late = Duration::from_secs(5 * 60 * 60);
        let begun = Instant::now();
        let write = async {
            // test-sleeps: exception: the played service's own timer, on paused time
            tokio::time::sleep(late).await;
            let first = hub.doc_get(NAME).await.unwrap().unwrap().revision;
            hub.doc_update(NAME, json!(2), first).await.unwrap();
        };
        let (two, ()) = tokio::join!(until(&mut rows, "two", |r| *r == 2), write);
        assert_eq!(two, 2);
        assert!(begun.elapsed() < late + Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_watch_that_is_over_says_so() {
        let mut rows: Revisions = futures::stream::empty().boxed();
        let said = failure(until(&mut rows, "two", |r| *r == 2)).await;
        assert!(said.starts_with("the watch is over"), "{said}");
        assert!(said.ends_with("it saw no record"), "{said}");
    }

    #[tokio::test(start_paused = true)]
    async fn any_other_wait_that_cannot_end_names_what_it_waited_for() {
        let said = failure(ends("the lock", std::future::pending::<()>())).await;
        assert!(said.contains("the wait for \"the lock\""), "{said}");
        assert_eq!(ends("a value", async { 3 }).await, 3);
    }
}
