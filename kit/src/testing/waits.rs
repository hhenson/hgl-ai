//! Waits of a test that fail where they do not end, with two limits for each.
//!
//! [`PAUSED`] is on Tokio's time. Paused time moves to the next timer as soon as no task can
//! run, so a wait that has nothing else left fails at once. A wait that needs more than that
//! much paused time fails too, also where a later timer would have ended it.
//!
//! [`REAL`] is kept by a thread of its own, for where paused time stands still: beside a task
//! that can always run, or a `spawn_blocking` that does not return. It also serves a test on
//! real time. The panic alone does not end such a test: the runtime waits for its blocking tasks
//! as it is dropped. So where the test's thread is not over [`GRACE`] later, also because it is
//! blocked itself, the test program exits, and its other tests with it.
//!
//! Paused time takes no account of a thread of the test's own or of another process. A wait for
//! one of these can fail too early, so it is no wait for this module.
//!
//! [`assert_covered`] instead checks the `wait.v1` records of a test's open items.

use std::cell::Cell;
use std::future::Future;
use std::io::Write;
use std::panic::Location;
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::Duration;

use futures::StreamExt;
use serde_json::Value;
use tokio::sync::oneshot;

use crate::hub::{Doc, Revisions};
use crate::wait::Item;

/// Assert that each open item has exactly one record and that its `until` is after now.
pub async fn assert_covered(hub: &dyn crate::Hub, unit: &str, open: &[Item]) {
    let waits = crate::wait::list(hub, unit, 32).await.unwrap();
    let now = hub.clock().now();
    assert_eq!(
        waits.len(),
        open.len(),
        "wait records do not cover open items"
    );
    for item in open {
        let records: Vec<_> = waits.iter().filter(|wait| &wait.item == item).collect();
        assert_eq!(
            records.len(),
            1,
            "open item {item:?} has not exactly one wait"
        );
        assert!(
            records[0].until > now,
            "wait of {item:?} is not in the future"
        );
    }
}

/// How far Tokio's time may go in one wait: more than a wait of a test needs.
pub const PAUSED: Duration = Duration::from_secs(24 * 60 * 60);

/// How long one wait may take on real time: with [`GRACE`], a hang costs less than a minute.
pub const REAL: Duration = Duration::from_secs(50);

/// How long the test's thread may take to end after [`REAL`], before the test program exits.
pub const GRACE: Duration = Duration::from_secs(5);

/// How long the program's last words may take on one output: it can be locked or full.
const WORDS: Duration = Duration::from_secs(1);

/// The exit code of a test program that the harness ends with a failure.
const FAILED: i32 = 101;

thread_local! {
    /// Of a wait that came to its limit on real time: dropped as the test's thread ends.
    static HELD: Cell<Option<mpsc::Sender<()>>> = const { Cell::new(None) };
}

/// What `wait` gives. At a limit of this module it panics with `what`, the test and the
/// caller's line.
#[track_caller]
pub fn ends<F: Future>(what: &str, wait: F) -> impl Future<Output = F::Output> {
    let at = Location::caller();
    async move {
        let place = place(what, at);
        let end = exit({
            let place = place.clone();
            move || place
        });
        match guarded(wait, real(REAL, GRACE, end)).await {
            Ok(given) => given,
            Err(limit) => limit.fail(&place),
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
        let place = place(what, at);
        let last = Last::default();
        let end = exit({
            let (place, last) = (place.clone(), last.clone());
            move || last.after(&place)
        });
        until_or(rows, &place, is, &last, real(REAL, GRACE, end)).await
    }
}

async fn until_or(
    rows: &mut Revisions,
    place: &str,
    is: impl Fn(&Value) -> bool,
    last: &Last,
    alarm: impl Future<Output = ()>,
) -> Value {
    let wait = async {
        loop {
            match rows.next().await {
                Some(Ok(doc)) => {
                    last.set(&doc);
                    if is(&doc.value) {
                        return Ok(doc.value);
                    }
                }
                Some(Err(e)) => return Err(format!("the watch failed: {e:#}")),
                None => return Err("the watch is over".to_owned()),
            }
        }
    };
    let seen = guarded(wait, alarm).await;
    let place = last.after(place);
    match seen {
        Ok(Ok(value)) => value,
        Ok(Err(why)) => panic!("{why}, in {place}"),
        Err(limit) => limit.fail(&place),
    }
}

/// The last record that a wait saw, as text. The thread of [`real`] can read it also while the
/// test's thread is blocked, as no lock is held beyond one of these calls.
#[derive(Clone, Default)]
struct Last(Arc<Mutex<Option<String>>>);

impl Last {
    fn set(&self, doc: &Doc) {
        let told = format!("last record, {}: {}", doc.name, doc.value);
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(told);
    }

    fn after(&self, place: &str) -> String {
        let last = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        format!("{place}\n{}", last.as_deref().unwrap_or("it saw no record"))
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
            // Where the program has to exit, the harness does not get to show the panic, so this
            // goes past its capture.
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
/// Once over, it calls `end` unless the thread that awaits this is over within `grace`. It starts
/// with the call, so it also counts where the first poll of the wait blocks.
fn real(
    limit: Duration,
    grace: Duration,
    end: impl FnOnce() + Send + 'static,
) -> impl Future<Output = ()> {
    let (held, dropped) = mpsc::channel::<()>();
    let (over, alarm) = oneshot::channel();
    std::thread::spawn(move || {
        let late = Err(mpsc::RecvTimeoutError::Timeout);
        // test-sleeps: exception: hang guard where paused time stands still (hgl-ai#8576)
        if dropped.recv_timeout(limit) != late {
            return;
        }
        let _ = over.send(());
        // test-sleeps: exception: hang guard around the end of the test's thread (hgl-ai#8576)
        if dropped.recv_timeout(grace) == late {
            end();
        }
    });
    async move {
        alarm.await.expect("the thread tells before it ends");
        HELD.set(Some(held));
    }
}

/// Ends the test program, for a test that its panic does not end. `place` is asked as it ends.
/// It tells on standard output where standard error fails or does not take it in time.
fn exit(place: impl FnOnce() -> String + Send + 'static) -> impl FnOnce() + Send + 'static {
    move || {
        let why = format!("the test did not end, so its program exits: {}\n", place());
        let again = why.clone();
        tell(
            WORDS,
            move || write_stderr(&why),
            move || write_stdout(&again),
        );
        std::process::exit(FAILED);
    }
}

/// Writes `text` directly to a file descriptor, without Rust's stdio lock and without turning
/// `EBADF` into success.
#[cfg(unix)]
fn write_fd(fd: libc::c_int, text: &str) -> std::io::Result<()> {
    let mut rest = text.as_bytes();
    while !rest.is_empty() {
        // SAFETY: `rest` is valid for `rest.len()` readable bytes.
        let wrote = unsafe { libc::write(fd, rest.as_ptr().cast(), rest.len()) };
        if wrote > 0 {
            rest = &rest[wrote as usize..];
        } else if wrote == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "wrote zero bytes",
            ));
        } else {
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn write_stderr(text: &str) -> std::io::Result<()> {
    write_fd(libc::STDERR_FILENO, text)
}

#[cfg(unix)]
fn write_stdout(text: &str) -> std::io::Result<()> {
    write_fd(libc::STDOUT_FILENO, text)
}

/// Writes `text` directly to a Windows handle, without Rust's stdio lock and without turning a
/// missing or closed standard handle into success. Console handles use `WriteConsoleW` so
/// Unicode does not depend on the console's output code page; redirected files and pipes take
/// UTF-8 bytes via `WriteFile`.
#[cfg(windows)]
fn write_handle(handle: windows_sys::Win32::Foundation::HANDLE, text: &str) -> std::io::Result<()> {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::WriteFile;
    use windows_sys::Win32::System::Console::GetConsoleMode;

    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "standard handle is absent",
        ));
    }
    let mut mode = 0u32;
    // SAFETY: `mode` is a valid out pointer; `GetConsoleMode` fails on non-console or closed handles.
    if unsafe { GetConsoleMode(handle, &mut mode) } != 0 {
        return write_console(handle, text);
    }
    let mut rest = text.as_bytes();
    while !rest.is_empty() {
        let len = rest.len().min(u32::MAX as usize) as u32;
        let mut wrote = 0u32;
        // SAFETY: `rest` has at least `len` readable bytes and `wrote` is a valid out pointer.
        let ok = unsafe { WriteFile(handle, rest.as_ptr(), len, &mut wrote, std::ptr::null_mut()) };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        if wrote == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "wrote zero bytes",
            ));
        }
        rest = &rest[wrote as usize..];
    }
    Ok(())
}

/// Writes `text` as UTF-16 chunks to a Windows console handle, keeping chunks below the console
/// heap limit and without splitting surrogate pairs.
#[cfg(windows)]
fn write_console(
    handle: windows_sys::Win32::Foundation::HANDLE,
    text: &str,
) -> std::io::Result<()> {
    use windows_sys::Win32::System::Console::WriteConsoleW;

    const CHUNK: usize = 8 * 1024;
    let wide: Vec<u16> = text.encode_utf16().collect();
    let mut rest = wide.as_slice();
    while !rest.is_empty() {
        let mut len = rest.len().min(CHUNK);
        if len < rest.len() && (0xD800..=0xDBFF).contains(&rest[len - 1]) {
            len -= 1;
        }
        let mut wrote = 0u32;
        // SAFETY: `rest` has at least `len` readable `u16`s and `wrote` is a valid out pointer.
        let ok = unsafe {
            WriteConsoleW(
                handle,
                rest.as_ptr(),
                len as u32,
                &mut wrote,
                std::ptr::null(),
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        if wrote == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "wrote zero console units",
            ));
        }
        rest = &rest[wrote as usize..];
    }
    Ok(())
}

#[cfg(windows)]
fn write_stderr(text: &str) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    write_handle(std::io::stderr().as_raw_handle(), text)
}

#[cfg(windows)]
fn write_stdout(text: &str) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    write_handle(std::io::stdout().as_raw_handle(), text)
}

#[cfg(not(any(unix, windows)))]
fn write_stderr(text: &str) -> std::io::Result<()> {
    std::io::stderr().write_all(text.as_bytes())
}

#[cfg(not(any(unix, windows)))]
fn write_stdout(text: &str) -> std::io::Result<()> {
    std::io::stdout().write_all(text.as_bytes())
}

/// Tries `first`, and `second` where `first` fails or does not end within `limit`.
fn tell(
    limit: Duration,
    first: impl FnOnce() -> std::io::Result<()> + Send + 'static,
    second: impl FnOnce() -> std::io::Result<()> + Send + 'static,
) {
    if !within(limit, first) {
        within(limit, second);
    }
}

/// Does `work` on a thread of its own: `true` only where it starts and succeeds within `limit`.
fn within(limit: Duration, work: impl FnOnce() -> std::io::Result<()> + Send + 'static) -> bool {
    let (done, over) = mpsc::channel();
    if std::thread::Builder::new()
        .spawn(move || {
            let _ = done.send(work().is_ok());
        })
        .is_err()
    {
        return false;
    }
    // test-sleeps: exception: hang guard around output that may block (hgl-ai#8576)
    over.recv_timeout(limit) == Ok(true)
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
    use crate::Clock;
    use crate::hub::Hub;
    use crate::hub::memory::{MemoryClient, MemoryHub};

    const NAME: &str = "doc.demo.row";
    const LAST: &str = "last record, doc.demo.row: 1";

    /// Ends a fixture whose event does not come, so that its test fails. No test waits for it.
    const HANG: Duration = Duration::from_secs(30);

    /// How often the busy task runs at most. After it, paused time moves and the test fails.
    const TURNS: u32 = 1_000_000;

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

    /// Until the sender is dropped.
    fn held_by(sender: &mpsc::Receiver<()>) {
        // test-sleeps: exception: hang guard around the wait for an event (hgl-ai#8576)
        let end = sender.recv_timeout(HANG);
        assert_eq!(end, Err(mpsc::RecvTimeoutError::Disconnected));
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
        let mut turns = 0;
        let busy = tokio::spawn(poll_fn(move |cx| {
            if let Some(over) = over.take() {
                over.send(()).unwrap();
            }
            turns += 1;
            if turns == TURNS {
                return Poll::Ready(());
            }
            cx.waker().wake_by_ref();
            Poll::Pending
        }));
        let alarm = alarm.map(Result::unwrap);
        let said = failure(until_or(
            &mut rows,
            "the wait",
            |r| *r == 2,
            &Last::default(),
            alarm,
        ))
        .await;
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
            held_by(&released);
        });
        let alarm = alarm.map(Result::unwrap);
        let said = failure(until_or(
            &mut rows,
            "the wait",
            |r| *r == 2,
            &Last::default(),
            alarm,
        ))
        .await;
        assert!(said.starts_with("the limit on real time"), "{said}");
        assert!(said.ends_with(LAST), "{said}");
        drop(release);
        blocking.await.unwrap();
    }

    /// A test on a thread of its own whose wait comes to its limit on real time. A blocking task
    /// waits for `released`. `teardown` is dropped as the runtime's teardown begins, and `kept`
    /// with the panic. Without an alarm the blocking task gives up, paused time moves, and the
    /// wait ends at the other limit.
    fn over_its_limit(
        grace: Duration,
        released: mpsc::Receiver<()>,
        kept: Option<mpsc::Sender<()>>,
        teardown: mpsc::Sender<()>,
        end: impl FnOnce() + Send + 'static,
    ) {
        let test = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .start_paused(true)
                .build()
                .unwrap();
            runtime.block_on(async move {
                let _kept = kept;
                tokio::task::spawn_blocking(move || held_by(&released));
                tokio::spawn(async move {
                    let _teardown = teardown;
                    pending::<()>().await;
                });
                let alarm = real(Duration::ZERO, grace, end);
                if let Err(limit) = guarded(pending::<()>(), alarm).await {
                    limit.fail("the wait");
                }
            });
        });
        let said = *test.join().unwrap_err().downcast::<String>().unwrap();
        assert!(said.starts_with("the limit on real time"), "{said}");
    }

    /// The panic is out and the runtime is being dropped, which waits for the blocking task.
    #[test]
    fn a_test_whose_runtime_cannot_end_is_ended_from_outside() {
        let (release, released) = mpsc::channel();
        let (teardown, torn) = mpsc::channel();
        let (ended, end) = mpsc::channel();
        over_its_limit(Duration::ZERO, released, None, teardown, move || {
            held_by(&torn);
            ended.send(()).unwrap();
            drop(release);
        });
        end.try_recv().expect("the thread ended the test");
    }

    #[test]
    fn a_test_that_its_panic_ends_is_not_ended_from_outside() {
        let (release, released) = mpsc::channel();
        let (teardown, _torn) = mpsc::channel();
        let (ended, end) = mpsc::channel::<()>();
        over_its_limit(HANG, released, Some(release), teardown, move || {
            ended.send(()).unwrap();
        });
        held_by(&end);
    }

    /// The test's thread is blocked in its look at a record, so it cannot tell of it.
    #[tokio::test(start_paused = true)]
    async fn the_last_record_is_told_from_outside_a_blocked_test() {
        let (_hub, mut rows) = watched(json!(1)).await;
        let (looks, looked) = mpsc::channel::<()>();
        let (release, released) = mpsc::channel();
        let (told, said) = mpsc::channel();
        let last = Last::default();
        let seen = last.clone();
        let alarm = real(Duration::ZERO, Duration::ZERO, move || {
            held_by(&looked);
            told.send(seen.after("the wait")).unwrap();
            drop(release);
        });
        let looks = Cell::new(Some(looks));
        let is = |_: &Value| {
            drop(looks.take());
            held_by(&released);
            true
        };
        until_or(&mut rows, "the wait", is, &last, alarm).await;
        assert_eq!(said.try_recv().unwrap(), format!("the wait\n{LAST}"));
    }

    #[test]
    fn output_that_blocks_does_not_keep_the_program() {
        let (release, released) = mpsc::channel();
        let (written, output) = mpsc::channel::<()>();
        let done = within(Duration::ZERO, move || {
            let _written = written;
            held_by(&released);
            Ok(())
        });
        assert!(!done);
        assert_eq!(output.try_recv(), Err(mpsc::TryRecvError::Empty));
        drop(release);
    }

    #[test]
    fn a_failed_output_falls_back_to_the_second() {
        let (fell_back, second) = mpsc::channel();
        tell(
            HANG,
            || {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "closed",
                ))
            },
            move || {
                fell_back.send(()).unwrap();
                Ok(())
            },
        );
        second.try_recv().expect("the second output ran");

        let (extra, none) = mpsc::channel();
        tell(
            HANG,
            || Ok(()),
            move || {
                extra.send(()).unwrap();
                Ok(())
            },
        );
        assert_eq!(none.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }

    #[cfg(unix)]
    #[test]
    fn a_closed_descriptor_fails_with_ebadf_and_falls_back_to_the_second() {
        use std::io::Read;
        use std::os::fd::AsRawFd;

        let err = write_fd(-1, "gone\n").unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EBADF));

        let (mut read, write) = std::io::pipe().unwrap();
        let why = "the test did not end\n";
        tell(
            HANG,
            move || write_fd(-1, why),
            move || {
                let wrote = write_fd(write.as_raw_fd(), why);
                drop(write);
                wrote
            },
        );
        let mut got = String::new();
        read.read_to_string(&mut got).unwrap();
        assert_eq!(got, why);
    }

    #[cfg(windows)]
    #[test]
    fn an_absent_handle_fails_and_falls_back_to_the_second() {
        use std::io::Read;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;

        assert!(write_handle(std::ptr::null_mut(), "gone\n").is_err());
        assert!(write_handle(INVALID_HANDLE_VALUE, "gone\n").is_err());

        let (mut read, write) = std::io::pipe().unwrap();
        let why = "the test did not end\n";
        tell(
            HANG,
            move || write_handle(INVALID_HANDLE_VALUE, why),
            move || {
                let wrote = write_handle(write.as_raw_handle(), why);
                drop(write);
                wrote
            },
        );
        let mut got = String::new();
        read.read_to_string(&mut got).unwrap();
        assert_eq!(got, why);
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

    #[tokio::test]
    async fn coverage_requires_one_future_record_for_each_open_item() {
        use crate::wait::{Debtor, Then, Wait, put};

        let (memory, clock) = MemoryHub::scripted();
        let hub = memory.connect("demo");
        let item = Item::Task {
            repo: "demo".into(),
            issue: 12,
        };
        let open = [item.clone()];
        let said = failure(assert_covered(&hub, "demo", &open)).await;
        assert!(said.contains("do not cover"), "{said}");

        let wait = Wait {
            item,
            on: "review".into(),
            says: "The reviewer owes a verdict.".into(),
            owed_by: Debtor::Owner,
            since: clock.now(),
            until: clock.now() + chrono::Duration::minutes(1),
            then: Then::Alarm,
            tries: 0,
            way: None,
        };
        put(&hub, "demo", &wait).await.unwrap();
        assert_covered(&hub, "demo", &open).await;

        let late = Wait {
            until: clock.now(),
            ..wait
        };
        put(&hub, "demo", &late).await.unwrap();
        let said = failure(assert_covered(&hub, "demo", &open)).await;
        assert!(said.contains("not in the future"), "{said}");
    }
}
