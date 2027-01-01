//! Waits of a test that fail where they do not end, with two limits for each.
//!
//! [`PAUSED`] is on Tokio's time. Paused time moves to the next timer as soon as no task can
//! run, so a wait that has nothing else left fails at once. A wait that needs more than that
//! much paused time fails too, also where a later timer would have ended it.
//!
//! [`REAL`] is kept by a thread of its own, for where paused time stands still: beside a task
//! that can always run, or a `spawn_blocking` that does not return. It also serves a test on
//! real time. Nothing helps where the test's own thread is blocked, as no future runs then.
//!
//! Paused time takes no account of a thread of the test's own or of another process. A wait for
//! one of these can fail too early, so it is no wait for this module.

use std::future::Future;
use std::io::Write;
use std::panic::Location;
use std::sync::mpsc;
use std::time::Duration;

use futures::StreamExt;
use serde_json::Value;
use tokio::sync::oneshot;

use crate::hub::{Doc, Revisions};

/// How far Tokio's time may go in one wait: more than a wait of a test needs.
pub const PAUSED: Duration = Duration::from_secs(24 * 60 * 60);

/// How long one wait may take on real time: a hang then costs less than a minute.
pub const REAL: Duration = Duration::from_secs(50);

/// What `wait` gives. At a limit of this module it panics with `what`, the test and the
/// caller's line.
#[track_caller]
pub fn ends<F: Future>(what: &str, wait: F) -> impl Future<Output = F::Output> {
    let at = Location::caller();
    async move {
        match guarded(wait, real(REAL)).await {
            Ok(given) => given,
            Err(limit) => limit.fail(&place(what, at)),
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
    async move { until_or(rows, &place(what, at), is, real(REAL)).await }
}

async fn until_or(
    rows: &mut Revisions,
    place: &str,
    is: impl Fn(&Value) -> bool,
    alarm: impl Future<Output = ()>,
) -> Value {
    let mut last = None;
    let wait = async {
        loop {
            match rows.next().await {
                Some(Ok(doc)) if is(&doc.value) => return Ok(doc.value),
                Some(Ok(doc)) => last = Some(doc),
                Some(Err(e)) => return Err(format!("the watch failed: {e:#}")),
                None => return Err("the watch is over".to_owned()),
            }
        }
    };
    let seen = guarded(wait, alarm).await;
    let place = format!("{place}\n{}", told(last.as_ref()));
    match seen {
        Ok(Ok(value)) => value,
        Ok(Err(why)) => panic!("{why}, in {place}"),
        Err(limit) => limit.fail(&place),
    }
}

fn told(last: Option<&Doc>) -> String {
    match last {
        Some(doc) => format!("last record, {}: {}", doc.name, doc.value),
        None => "it saw no record".to_owned(),
    }
}

/// The limit that a wait came to.
enum Limit {
    Paused,
    Real,
}

impl Limit {
    fn fail(&self, place: &str) -> ! {
        let why = match self {
            Self::Paused => format!("{PAUSED:?} of Tokio's time went by without an end of {place}"),
            Self::Real => format!("the limit on real time, {REAL:?}, ended {place}"),
        };
        if matches!(self, Self::Real) {
            // The runtime waits for its blocking tasks as it is dropped. Where one never returns
            // the harness does not get to show the panic, so this goes past its capture.
            drop(writeln!(std::io::stderr(), "{why}"));
        }
        panic!("{why}")
    }
}

/// `wait`, until Tokio's time has gone [`PAUSED`] further or `alarm` is over.
async fn guarded<F: Future>(wait: F, alarm: impl Future<Output = ()>) -> Result<F::Output, Limit> {
    tokio::select! {
        biased;
        // test-sleeps: exception: hang guard around the wait for an event, on paused time
        given = tokio::time::timeout(PAUSED, wait) => given.map_err(|_| Limit::Paused),
        () = alarm => Err(Limit::Real),
    }
}

/// Over after `limit` on real time, which a thread waits for. The thread ends with this future.
async fn real(limit: Duration) {
    let (_held, dropped) = mpsc::channel::<()>();
    let (over, alarm) = oneshot::channel();
    std::thread::spawn(move || {
        // test-sleeps: exception: hang guard where paused time stands still (hgl-ai#8576)
        if dropped.recv_timeout(limit) == Err(mpsc::RecvTimeoutError::Timeout) {
            let _ = over.send(());
        }
    });
    alarm.await.expect("the thread tells before it ends");
}

/// The test harness names the thread of a test after it.
fn place(what: &str, at: &Location<'_>) -> String {
    let thread = std::thread::current();
    let test = thread.name().unwrap_or("a thread with no name");
    format!("the wait for {what:?} at {at}, test {test}")
}

#[cfg(test)]
mod tests {
    use std::future::{pending, poll_fn};
    use std::panic::AssertUnwindSafe;
    use std::task::Poll;

    use futures::FutureExt;
    use serde_json::json;
    use tokio::time::advance;

    use super::*;
    use crate::hub::Hub;
    use crate::hub::memory::{MemoryClient, MemoryHub};

    const NAME: &str = "doc.demo.row";
    const LAST: &str = "last record, doc.demo.row: 1";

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
        assert!(said.contains("of Tokio's time went by"), "{said}");
        let test = std::thread::current().name().unwrap().to_owned();
        let record = r#"last record, doc.demo.row: {"waits":"a checkout"}"#;
        for part in ["\"a place\"", file!(), &test, record] {
            assert!(said.contains(part), "{part} is not in: {said}");
        }
    }

    /// Paused time does not move by itself while a task can run.
    #[tokio::test(start_paused = true)]
    async fn a_task_that_can_always_run_does_not_keep_the_wait() {
        let (_hub, mut rows) = watched(json!(1)).await;
        let (over, alarm) = oneshot::channel();
        let mut over = Some(over);
        let busy = tokio::spawn(poll_fn(move |cx| {
            if let Some(over) = over.take() {
                over.send(()).unwrap();
            }
            cx.waker().wake_by_ref();
            Poll::<()>::Pending
        }));
        let alarm = alarm.map(Result::unwrap);
        let said = failure(until_or(&mut rows, "the wait", |r| *r == 2, alarm)).await;
        assert!(said.starts_with("the limit on real time"), "{said}");
        assert!(said.ends_with(LAST), "{said}");
        busy.abort();
    }

    /// Nor while a blocking task is under way.
    #[tokio::test(start_paused = true)]
    async fn a_blocking_task_does_not_keep_the_wait() {
        let (_hub, mut rows) = watched(json!(1)).await;
        let (over, alarm) = oneshot::channel();
        let (release, released) = mpsc::channel::<()>();
        let blocking = tokio::task::spawn_blocking(move || {
            over.send(()).unwrap();
            released.recv().unwrap_err();
        });
        let alarm = alarm.map(Result::unwrap);
        let said = failure(until_or(&mut rows, "the wait", |r| *r == 2, alarm)).await;
        assert!(said.starts_with("the limit on real time"), "{said}");
        assert!(said.ends_with(LAST), "{said}");
        drop(release);
        blocking.await.unwrap();
    }

    #[tokio::test]
    async fn the_limit_on_real_time_comes_from_a_thread() {
        real(Duration::ZERO).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_record_that_comes_after_hours_of_paused_time_is_given() {
        let (hub, mut rows) = watched(json!(1)).await;
        let write = async {
            advance(Duration::from_secs(5 * 60 * 60)).await;
            let first = hub.doc_get(NAME).await.unwrap().unwrap().revision;
            hub.doc_update(NAME, json!(2), first).await.unwrap();
        };
        let (two, ()) = tokio::join!(until(&mut rows, "two", |r| *r == 2), write);
        assert_eq!(two, 2);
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
        let said = failure(ends("the lock", pending::<()>())).await;
        assert!(said.contains("the wait for \"the lock\""), "{said}");
        assert_eq!(ends("a value", async { 3 }).await, 3);
    }
}
