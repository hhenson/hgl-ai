//! v2 soft_limit::beside. The bridge now takes the warning over stdout
//! and authenticates the reply. Only cap owns the hard deadline.
//! A turn-level end applies outside the model's run too, to a step that waits on the
//! forge or on tree (hgl-ai#2992).
use crate::{
    child::Stop,
    job::Job,
    prepared::{Answer, Bridge},
};
use rustix::fs::{FileType, OFlags, fcntl_getfl, fcntl_setfl, fstat};
use serde_json::{Value, json};
use std::os::fd::BorrowedFd;
use std::{
    future::Future,
    io::{BufRead, Write},
    time::Duration,
};
use tokio::io::unix::AsyncFd;
use tokio::{sync::mpsc, time::Instant};

pub const HARD_SECS: u64 = 7200;
pub const SOFT_MINS: u64 = 90;
pub type Replies = mpsc::Receiver<Value>;

/// The runtime's clock and then cap's, read together. A pause between the two brings what
/// [`Sample::runtime`] gives nearer, and never further off.
#[derive(Clone, Copy)]
pub struct Sample {
    at: Instant,
    /// None where the host does not give it.
    clock: Option<Duration>,
}
impl Sample {
    pub fn now() -> Self {
        let at = Instant::now();
        let clock = monotonic();
        Self { at, clock }
    }

    /// A time of cap's clock on the runtime's.
    fn runtime(&self, time: Duration) -> Option<Instant> {
        self.at.checked_add(time.saturating_sub(self.clock?))
    }
}

/// A soft limit of cap's that the run passed.
pub struct Passed {
    progress: String,
    /// When cap's own time line was read. The command shares cap's stderr, so any other
    /// line warns and tells no time.
    timed: Option<Sample>,
    /// The hard limit that the line gives, on cap's clock. An older cap gives none.
    hard: Option<Duration>,
}
impl Passed {
    /// Reads a line of cap's as it arrives. None for any other than a soft line.
    pub fn read(line: &Value) -> Option<Self> {
        Self::read_at(line, Sample::now())
    }

    fn read_at(line: &Value, now: Sample) -> Option<Self> {
        let own = line["limit"] == "time" && line["soft"] == format!("{SOFT_MINS}m");
        let hard = line["hard_at_ms"].as_u64().map(Duration::from_millis);
        (line["cap"] == "soft").then(|| Self {
            progress: format!("soft {} limit {} passed", line["limit"], line["soft"]),
            timed: own.then_some(now),
            hard: hard.filter(|_| own),
        })
    }
}

/// The clock of cap's `hard_at_ms` (cmd.cap.run.v2), as `units/cap/src/lib.rs` reads it.
fn monotonic() -> Option<Duration> {
    #[cfg(target_os = "macos")]
    let clock = libc::CLOCK_UPTIME_RAW;
    #[cfg(not(target_os = "macos"))]
    let clock = libc::CLOCK_MONOTONIC;
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `now` is writable, and the clock is one of the host's.
    if unsafe { libc::clock_gettime(clock, &mut now) } != 0 {
        return None;
    }
    let (secs, nanos) = (now.tv_sec.try_into().ok()?, now.tv_nsec.try_into().ok()?);
    Some(Duration::new(secs, nanos))
}

/// An end that stopped the model's run.
#[derive(Debug, PartialEq)]
pub struct End {
    pub reason: String,
    /// Whether it answers a warning. If not, it ends the turn at any time.
    pub scoped: bool,
}
// A scoped reader on the kit's input. Never block the current-thread
// runtime on a live pipe, or leave a reader behind when the turn wins.
struct Pipe<'a> {
    fd: AsyncFd<BorrowedFd<'a>>,
    flags: OFlags,
}
impl Drop for Pipe<'_> {
    fn drop(&mut self) {
        let _ = fcntl_setfl(self.fd.get_ref(), self.flags);
    }
}

pub async fn input(reader: &mut dyn BufRead, fd: Option<BorrowedFd<'_>>, tx: mpsc::Sender<Value>) {
    let pipe = if let Some(fd) = fd {
        let Ok(stat) = fstat(fd) else { return };
        if matches!(
            FileType::from_raw_mode(stat.st_mode),
            FileType::Fifo | FileType::Socket
        ) || std::io::IsTerminal::is_terminal(&fd)
        {
            let Ok(flags) = fcntl_getfl(fd) else { return };
            // SAFETY: BorrowedFd fixes the descriptor and keeps it open
            // through deregistration when this future is dropped.
            let Ok(fd) =
                (unsafe { AsyncFd::register_with_interest(fd, tokio::io::Interest::READABLE) })
            else {
                return;
            };
            if fcntl_setfl(fd.get_ref(), flags | OFlags::NONBLOCK).is_err() {
                return;
            }
            Some(Pipe { fd, flags })
        } else {
            None
        }
    } else {
        None
    };
    let mut line = Vec::new();
    loop {
        // read_until retains partial lines across WouldBlock.
        match reader.read_until(b'\n', &mut line) {
            Ok(0) => return,
            Ok(_) => {
                if let Ok(v) = serde_json::from_slice(&line)
                    && tx.send(v).await.is_err()
                {
                    return;
                }
                line.clear();
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                let Some(pipe) = &pipe else { return };
                let Ok(mut ready) = pipe.fd.readable().await else {
                    return;
                };
                ready.clear_ready();
            }
            Err(_) => return,
        }
    }
}

/// The control lines of one turn.
pub struct Control<'a> {
    job: &'a Job,
    replies: Replies,
    /// Ends the child of a [`Control::step`].
    pub stop: Stop,
    /// None for a caller that takes no `prepared`.
    pub bridge: Option<Bridge>,
    ended: Option<String>,
    /// Taken before cap is started.
    pub watch: Sample,
    hard_at: Instant,
    current: Option<String>,
    next: Option<Instant>,
}
impl<'a> Control<'a> {
    pub fn new(job: &'a Job, replies: Replies) -> Self {
        let watch = Sample::now();
        Self {
            job,
            replies,
            stop: Stop::new(&crate::Env::new()),
            bridge: None,
            ended: None,
            watch,
            hard_at: watch.at + Duration::from_secs(HARD_SECS),
            current: None,
            next: None,
        }
    }
    fn event(&mut self, progress: &str) -> Value {
        let id = format!("soft-limit-{}", uuid::Uuid::new_v4().simple());
        self.current = Some(id.clone());
        self.next = None;
        let mut body =
            json!({"turn":self.job.turn_id,"progress":crate::redact::single_line(progress,2048)});
        if let Some(item) = self.job.items().first() {
            let env = &item.note["env"];
            if let Some(from) = env["sender"]
                .as_str()
                .filter(|s| crate::job::matches(s, r"^[a-z0-9][a-z0-9_-]{0,31}$"))
            {
                body["note"] = json!({"seq":item.seq,"kind":env["kind"].as_str().unwrap().trim_start_matches("note."),"from":from});
            }
        }
        let warning = json!({"id":id,"kind":"evt.roles.limit","body":body});
        json!({"warning":self.job.told(warning)})
    }
    fn apply(&mut self, answer: &Value) -> Option<End> {
        let now = Instant::now();
        if answer["turn"] != self.job.turn_id || answer.get("v").is_some_and(|v| v != 1) {
            return None;
        }
        let reason = answer["reason"]
            .as_str()
            .filter(|r| (1..=512).contains(&r.chars().count()))?;
        let scoped = answer.get("warning").is_some();
        if scoped
            && (now >= self.hard_at
                || self.current.is_none()
                || self.current.as_deref() != answer["warning"].as_str())
        {
            return None;
        }
        let d = &answer["decision"];
        match d["action"].as_str()? {
            "go-on" if scoped => {
                let at = now.checked_add(Duration::from_secs(d["after_secs"].as_u64()?))?;
                if at > now && at < self.hard_at {
                    self.next = Some(at);
                    self.current = None;
                }
                None
            }
            "end" => {
                // A repeat of it must not end the steps after the run.
                self.current = None;
                Some(End {
                    reason: crate::redact::single_line(reason, 512),
                    scoped,
                })
            }
            _ => None,
        }
    }

    /// The failure of a turn whose [`Control::step`] was ended: its reason and its ending.
    pub fn ended(&self) -> Option<(String, Value)> {
        let reason = self.ended.as_ref()?;
        Some((
            format!("controller ended: {reason}"),
            json!({"kind":"controller-ended","reason":reason}),
        ))
    }

    /// Wait for a step outside the model's run. An end stops the step's child, and the step
    /// then returns by itself: what it records stays whole.
    pub async fn step<T>(&mut self, step: impl Future<Output = T>) -> T {
        self.stop.set(false);
        tokio::pin!(step);
        loop {
            tokio::select! {
                biased;
                done = &mut step => return done,
                Some(answer) = self.replies.recv() => {
                    if let Some(end) = self.apply(&answer) {
                        self.ended.get_or_insert(end.reason);
                        self.stop.set(true);
                    }
                }
            }
        }
    }

    /// Whether the bridge lets this turn act. An end does not cut the exchange short: the
    /// bridge may have saved the turn by then.
    pub async fn prepare(&mut self, prepared: &Value) -> Answer {
        let Some(bridge) = self.bridge.take() else {
            return Answer::Accepted;
        };
        let answer = self.step(bridge.ask(prepared)).await;
        self.bridge = Some(bridge);
        self.heard().await;
        answer
    }

    /// Take in the lines that are here, also those that the bridge wrote while this turn did
    /// not wait: an end among them applies before a launch.
    pub async fn heard(&mut self) {
        loop {
            // The reader of the bridge's lines shares this task. The first yield polls the
            // input, and by the end of the next one the reader has run.
            for _ in 0..3 {
                tokio::task::yield_now().await;
            }
            let mut quiet = true;
            while let Ok(line) = self.replies.try_recv() {
                quiet = false;
                if let Some(end) = self.apply(&line) {
                    self.ended.get_or_insert(end.reason);
                }
            }
            // A full queue holds the reader up. So it is done only once it had room and
            // brought nothing.
            if quiet || self.ended.is_some() {
                return;
            }
        }
    }

    /// The reason of an end that stopped the run, once cap told whether its time limit came
    /// first. The role can learn that limit late, so an answer to a warning yields to it, and
    /// one that still waits to be read must not end the steps after the run.
    pub fn settle(&mut self, end: Option<End>, timed_out: bool) -> Option<String> {
        if timed_out {
            self.current = None;
        }
        end.filter(|end| !(timed_out && end.scoped))
            .map(|end| end.reason)
    }

    /// Wait for the model's run, and warn at its soft limits.
    pub async fn beside<T>(
        &mut self,
        turn: impl Future<Output = T>,
        mut limits: mpsc::Receiver<Passed>,
        out: &mut dyn Write,
        stop: impl FnOnce(),
    ) -> (T, Option<End>) {
        // Cap counts both limits from the start of the command, which is after `first`. So
        // this is the earliest, until cap's soft line tells the start.
        let first = self.watch;
        let soft_at = first.at + Duration::from_secs(SOFT_MINS * 60);
        let left = Duration::from_secs(HARD_SECS - SOFT_MINS * 60);
        let earliest = soft_at + left;
        // The same on cap's clock, in the whole milliseconds that cap gives.
        let least = first
            .clock
            .map(|clock| clock + Duration::from_secs(HARD_SECS));
        let least = least.map(|least| least.as_millis());
        self.hard_at = earliest;
        let mut told = false;
        tokio::pin!(turn);
        loop {
            let event = tokio::select! {
                biased;
                done=&mut turn=>return (done,None),
                Some(passed)=limits.recv()=>{
                    // Cap writes it once, and not before `soft_at`. The command can write one
                    // too: a limit before `least` is not cap's, whose line is still to come.
                    // Both are of cap's clock, so no delay here makes cap's own look like that.
                    let possible=passed.hard.zip(least).is_none_or(|(hard,least)|hard.as_millis()>=least);
                    if let Some(read)=passed.timed.filter(|read|!told && possible && read.at>=soft_at){
                        told=true;
                        // Cap writes the line at its soft limit or later. So a limit that is
                        // further off than this is not cap's.
                        let latest=read.at+left;
                        // Neither sample gives it too late, so the later of the two is right.
                        let hard=passed.hard.and_then(|hard|first.runtime(hard).max(read.runtime(hard)));
                        self.hard_at=hard.unwrap_or(latest).clamp(earliest,latest);
                    }
                    self.event(&passed.progress)
                }
                _=tokio::time::sleep_until(self.next.unwrap_or(self.hard_at)),if self.next.is_some()=>self.event("still running after go-on"),
                Some(answer)=self.replies.recv()=>{
                    if let Some(end)=self.apply(&answer){
                        stop();
                        return (turn.await,Some(end))
                    }
                    continue;
                }
            };
            // A lost output pipe must not skip the round end.
            let _ = writeln!(out, "{event}").and_then(|_| out.flush());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::example;
    use std::{cell::Cell, pin::Pin, task::Poll};

    /// Each line that the turn wrote.
    struct Output(Vec<u8>, mpsc::UnboundedSender<Value>);
    impl Write for Output {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.1
                .send(serde_json::from_slice(&self.0).unwrap())
                .unwrap();
            self.0.clear();
            Ok(())
        }
    }

    fn passed(progress: String) -> Passed {
        Passed {
            progress,
            timed: None,
            hard: None,
        }
    }

    /// One poll, so that a missing event fails a test and does not hang it.
    async fn polled<F: Future>(mut run: Pin<&mut F>) -> Poll<F::Output> {
        std::future::poll_fn(|cx| Poll::Ready(run.as_mut().poll(cx))).await
    }

    /// Moves the clock to `secs` after `from`.
    async fn at(from: Instant, secs: u64) {
        let to = from + Duration::from_secs(secs);
        tokio::time::advance(to - Instant::now()).await;
    }

    fn answer(turn: &str, warning: &Value, decision: Value) -> Value {
        json!({"turn":turn,"warning":warning["warning"]["id"],"reason":"as asked","decision":decision})
    }

    #[tokio::test(start_paused = true)]
    async fn an_early_finish_wins_over_a_warning_and_a_late_end() {
        let j = Job::parse(&example("assign")).unwrap();
        let (send, replies) = mpsc::channel(1);
        let (cross, limits) = mpsc::channel(1);
        send.send(json!({"turn":j.turn_id,"reason":"stop","decision":{"action":"end"}}))
            .await
            .unwrap();
        cross.send(passed("over".to_string())).await.unwrap();
        let mut lines = Vec::new();
        let mut control = Control::new(&j, replies);
        let result = control
            .beside(async { 42 }, limits, &mut lines, || {
                panic!("already finished")
            })
            .await;
        assert_eq!(result, (42, None));
        assert!(lines.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn an_end_that_waits_to_be_read_applies_before_a_launch() {
        let j = Job::parse(&example("assign")).unwrap();
        let (send, replies) = mpsc::channel(2);
        let mut control = Control::new(&j, replies);
        let mut end = json!({"turn":"another","reason":"stop","decision":{"action":"end"}});
        let reader = async {
            tokio::task::yield_now().await;
            // More lines of other turns than the queue takes, and then the end.
            for _ in 0..5 {
                send.send(end.clone()).await.unwrap();
            }
            end["turn"] = json!(j.turn_id);
            send.send(end).await.unwrap();
        };
        tokio::join!(control.heard(), reader);
        assert_eq!(control.ended().unwrap().0, "controller ended: stop");
    }

    #[tokio::test(start_paused = true)]
    async fn go_on_moves_only_the_soft_deadline_and_uses_a_fresh_warning() {
        let j = Job::parse(&example("assign")).unwrap();
        let (send, replies) = mpsc::channel(1);
        let (cross, limits) = mpsc::channel(1);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut output = Output(vec![], tx);
        let (stop, done) = tokio::sync::oneshot::channel();
        let mut control = Control::new(&j, replies);
        let run = control.beside(done, limits, &mut output, || stop.send(()).unwrap());
        let answer = async {
            cross
                .send(passed(format!("password=hidden {}", "x".repeat(4500))))
                .await
                .unwrap();
            let first = rx.recv().await.unwrap();
            let progress = first["warning"]["body"]["progress"].as_str().unwrap();
            assert!(progress.len() <= 2048 && !progress.contains("hidden"));
            let mut decision = json!({"turn":j.turn_id,"warning":first["warning"]["id"],"reason":"keep going",
                "decision":{"action":"go-on","after_secs":30}});
            send.send(decision.clone()).await.unwrap();
            let next = rx.recv().await.unwrap();
            assert_ne!(first["warning"]["id"], next["warning"]["id"]);
            decision["warning"] = next["warning"]["id"].clone();
            decision["decision"] = json!({"action":"end"});
            decision["reason"] = "stop".into();
            send.send(decision).await.unwrap();
        };
        let ((done, reason), ()) = tokio::join!(run, answer);
        done.unwrap();
        assert_eq!(reason.unwrap().reason, "stop");
    }

    // Cap starts the command 60 seconds after the role spawned cap and began to watch: its
    // soft line comes at 5460 and its hard limit at 7260.
    const SOFT_AT: u64 = 60 + SOFT_MINS * 60;
    const HARD_AT: u64 = 60 + HARD_SECS;

    /// Not zero, so that the two clocks are never taken for one another.
    const BOOTED: Duration = Duration::from_secs(1_000_000);

    /// Both clocks at `at`, with a pause between the two.
    fn sample(t0: Instant, at: Instant, pause: Duration) -> Sample {
        let clock = Some(BOOTED + (at - t0) + pause);
        Sample { at, clock }
    }

    /// Cap's soft line with its hard limit, `secs` after the test began.
    fn with_deadline(secs: u64) -> Value {
        let hard = BOOTED + Duration::from_secs(secs);
        json!({"cap":"soft","limit":"time","soft":format!("{SOFT_MINS}m"),
            "hard_at_ms":hard.as_millis() as u64})
    }

    /// The bridge and cap of one run, as the test plays them.
    struct Script {
        replies: mpsc::Sender<Value>,
        lines: mpsc::Sender<Passed>,
        warnings: mpsc::UnboundedReceiver<Value>,
        exit: tokio::sync::oneshot::Sender<i32>,
        t0: Instant,
        /// Between the two clocks, as a line is read.
        pause: Duration,
    }
    /// What the run is given of it.
    struct Given {
        limits: mpsc::Receiver<Passed>,
        out: Output,
        cap: tokio::sync::oneshot::Receiver<i32>,
    }
    fn script(j: &Job) -> (Script, Given, Control<'_>) {
        let (send, replies) = mpsc::channel(8);
        let (lines, limits) = mpsc::channel(8);
        let (tx, warnings) = mpsc::unbounded_channel();
        let (exit, cap) = tokio::sync::oneshot::channel();
        let script = Script {
            replies: send,
            lines,
            warnings,
            exit,
            t0: Instant::now(),
            pause: Duration::ZERO,
        };
        let out = Output(vec![], tx);
        let mut control = Control::new(j, replies);
        control.watch = sample(script.t0, script.t0, Duration::ZERO);
        (script, Given { limits, out, cap }, control)
    }
    impl Script {
        /// Starts the run and brings cap's soft line, read `late` ms after cap wrote it.
        async fn warned<F: Future>(&mut self, run: Pin<&mut F>, late: u64) -> Value {
            let line = json!({"cap":"soft","limit":"time","soft":format!("{SOFT_MINS}m")});
            self.warned_by(run, late, line).await
        }
        /// The same with cap's `line`. Cap's clock is at [`BOOTED`] when the test begins.
        async fn warned_by<F: Future>(
            &mut self,
            mut run: Pin<&mut F>,
            late: u64,
            line: Value,
        ) -> Value {
            assert!(polled(run.as_mut()).await.is_pending());
            at(self.t0, SOFT_AT).await;
            tokio::time::advance(Duration::from_millis(late)).await;
            let now = Instant::now();
            let passed = Passed::read_at(&line, sample(self.t0, now, self.pause));
            self.lines.try_send(passed.unwrap()).unwrap();
            assert!(polled(run).await.is_pending());
            self.warnings.try_recv().unwrap()
        }
    }

    /// The step after the run takes in what waits, and does not end by itself.
    async fn next_step(control: &mut Control<'_>) {
        let step = control.step(std::future::pending::<()>());
        tokio::pin!(step);
        assert!(polled(step.as_mut()).await.is_pending());
    }

    #[tokio::test(start_paused = true)]
    async fn a_go_on_before_the_late_hard_limit_of_cap_brings_one_more_warning() {
        let j = Job::parse(&example("assign")).unwrap();
        let (mut s, mut given, mut control) = script(&j);
        let run = control.beside(given.cap, given.limits, &mut given.out, || {
            panic!("stopped")
        });
        tokio::pin!(run);
        let first = s.warned(run.as_mut(), 0).await;

        at(s.t0, 7190).await;
        let go_on = |secs| json!({"action":"go-on","after_secs":secs});
        s.replies
            .try_send(answer(&j.turn_id, &first, go_on(20)))
            .unwrap();
        assert!(polled(run.as_mut()).await.is_pending());
        at(s.t0, 7209).await;
        assert!(polled(run.as_mut()).await.is_pending());
        assert!(s.warnings.try_recv().is_err());
        at(s.t0, 7210).await;
        assert!(polled(run.as_mut()).await.is_pending());
        let second = s.warnings.try_recv().expect("the follow-up at 7210");
        assert_ne!(first["warning"]["id"], second["warning"]["id"]);

        // Answered already, of another turn, and a go-on that would reach the hard limit.
        let end = json!({"action":"end"});
        for refused in [
            answer(&j.turn_id, &first, end.clone()),
            answer(&j.turn_id, &first, go_on(10)),
            answer("another", &second, end.clone()),
            answer(&j.turn_id, &second, go_on(HARD_AT - 7210)),
        ] {
            s.replies.try_send(refused).unwrap();
        }
        assert!(polled(run.as_mut()).await.is_pending());

        at(s.t0, HARD_AT).await;
        for refused in [go_on(1), end] {
            s.replies
                .try_send(answer(&j.turn_id, &second, refused))
                .unwrap();
        }
        assert!(polled(run.as_mut()).await.is_pending());
        at(s.t0, HARD_AT + 1).await;
        assert!(polled(run.as_mut()).await.is_pending());
        assert!(s.warnings.try_recv().is_err());
        s.exit.send(143).unwrap();
        assert_eq!(polled(run).await, Poll::Ready((Ok(143), None)));
    }

    /// hgl-ai#6387: the wait for the line is no part of the limit that cap gives in it. A line
    /// without one still counts from its arrival.
    #[tokio::test(start_paused = true)]
    async fn a_go_on_ends_strictly_before_the_hard_limit_that_cap_gives() {
        let legacy = json!({"cap":"soft","limit":"time","soft":format!("{SOFT_MINS}m")});
        for (line, late, secs, taken) in [
            (with_deadline(HARD_AT), 0, 49, true),
            (with_deadline(HARD_AT), 0, 50, false),
            (with_deadline(HARD_AT), 40, 49, true),
            (with_deadline(HARD_AT), 40, 50, false),
            (with_deadline(HARD_AT), 40, 51, false),
            (legacy.clone(), 0, 49, true),
            (legacy.clone(), 0, 50, false),
            (legacy, 40, 50, true),
        ] {
            let j = Job::parse(&example("assign")).unwrap();
            let (mut s, mut given, mut control) = script(&j);
            let case = format!("{line} {late} {secs}");
            {
                let run = control.beside(given.cap, given.limits, &mut given.out, || {
                    panic!("stopped")
                });
                tokio::pin!(run);
                let warning = s.warned_by(run.as_mut(), late, line).await;
                at(s.t0, 7210).await;
                let go_on = json!({"action":"go-on","after_secs":secs});
                let go_on = answer(&j.turn_id, &warning, go_on);
                s.replies.try_send(go_on).unwrap();
                assert!(polled(run.as_mut()).await.is_pending());
            }
            assert_eq!(control.next.is_some(), taken, "{case}");
        }
    }

    /// No reply to a warning counts once cap's limit is there, however late the line came.
    #[tokio::test(start_paused = true)]
    async fn a_late_line_does_not_move_the_hard_limit_that_cap_gives() {
        for (secs, ends) in [(HARD_AT - 1, true), (HARD_AT, false)] {
            let j = Job::parse(&example("assign")).unwrap();
            let (mut s, mut given, mut control) = script(&j);
            let ended = {
                let run = control.beside(given.cap, given.limits, &mut given.out, || ());
                tokio::pin!(run);
                let warning = s
                    .warned_by(run.as_mut(), 1000, with_deadline(HARD_AT))
                    .await;
                at(s.t0, secs).await;
                let end = answer(&j.turn_id, &warning, json!({"action":"end"}));
                s.replies.try_send(end).unwrap();
                assert!(polled(run.as_mut()).await.is_pending());
                s.exit.send(143).unwrap();
                let Poll::Ready((Ok(143), ended)) = polled(run).await else {
                    panic!("{secs}: the run goes on");
                };
                ended
            };
            assert_eq!(ended.is_some(), ends, "{secs}");
            // hgl-ai#6014: cap can still say that its limit came first.
            assert_eq!(control.settle(ended, true), None, "{secs}");
        }
    }

    /// A line of the command's, read ahead of cap's, takes no valid answer away.
    #[tokio::test(start_paused = true)]
    async fn an_expired_line_ahead_of_caps_leaves_the_warning_open_to_its_answer() {
        let j = Job::parse(&example("assign")).unwrap();
        let (mut s, mut given, mut control) = script(&j);
        let run = control.beside(given.cap, given.limits, &mut given.out, || ());
        tokio::pin!(run);
        s.warned_by(run.as_mut(), 0, with_deadline(0)).await;
        let warning = s.warned_by(run.as_mut(), 0, with_deadline(HARD_AT)).await;
        at(s.t0, HARD_AT - 1).await;
        let end = answer(&j.turn_id, &warning, json!({"action":"end"}));
        s.replies.try_send(end).unwrap();
        assert!(polled(run.as_mut()).await.is_pending());
        s.exit.send(143).unwrap();
        let Poll::Ready((Ok(143), ended)) = polled(run).await else {
            panic!("the run goes on");
        };
        assert_eq!(ended.unwrap().reason, "as asked");
    }

    /// A pause while the clocks are read makes cap's own limit neither foreign nor nearer,
    /// also where the command started at once. One of the two samples is without it.
    #[tokio::test(start_paused = true)]
    async fn a_pause_between_the_clocks_does_not_move_caps_own_limit() {
        let pause = Duration::from_secs(5);
        for (at_start, at_line) in [(Duration::ZERO, pause), (pause, Duration::ZERO)] {
            // The command starts after the first sample, so after its pause.
            let started = at_start.as_secs();
            for hard in [started + HARD_SECS, HARD_AT] {
                let j = Job::parse(&example("assign")).unwrap();
                let (mut s, mut given, mut control) = script(&j);
                control.watch = sample(s.t0, s.t0, at_start);
                s.pause = at_line;
                {
                    let run = control.beside(given.cap, given.limits, &mut given.out, || ());
                    tokio::pin!(run);
                    s.warned_by(run.as_mut(), 0, with_deadline(hard)).await;
                    // Cap's was the first, so this one gives nothing.
                    s.warned_by(run.as_mut(), 0, with_deadline(hard + 9)).await;
                }
                let found = control.hard_at - s.t0;
                assert_eq!(found, Duration::from_secs(hard), "{at_start:?} {at_line:?}");
            }
        }
    }

    /// Cap gives whole milliseconds, rounded down.
    #[tokio::test(start_paused = true)]
    async fn a_limit_that_is_rounded_down_is_still_caps() {
        let j = Job::parse(&example("assign")).unwrap();
        let (mut s, mut given, mut control) = script(&j);
        control.watch = sample(s.t0, s.t0, Duration::from_micros(700));
        {
            let run = control.beside(given.cap, given.limits, &mut given.out, || ());
            tokio::pin!(run);
            s.warned_by(run.as_mut(), 0, with_deadline(HARD_SECS)).await;
            s.warned_by(run.as_mut(), 0, with_deadline(HARD_AT)).await;
        }
        assert_eq!(control.hard_at - s.t0, Duration::from_secs(HARD_SECS));
    }

    /// The command shares cap's stderr, and can write such a line too.
    #[tokio::test(start_paused = true)]
    async fn only_the_first_time_line_gives_a_hard_limit_and_only_one_that_cap_can_have() {
        let mut memory = with_deadline(HARD_AT - 9);
        memory["limit"] = json!("memory");
        for (lines, hard) in [
            (vec![with_deadline(HARD_AT - 9)], HARD_AT - 9),
            (
                vec![with_deadline(HARD_AT - 9), with_deadline(HARD_AT - 5)],
                HARD_AT - 9,
            ),
            (vec![memory], HARD_SECS),
            (vec![with_deadline(HARD_AT + 9)], HARD_AT),
            // Earlier than cap can have set it. Cap's own line still counts after it.
            (vec![with_deadline(0)], HARD_SECS),
            (vec![with_deadline(HARD_SECS - 1)], HARD_SECS),
            (vec![with_deadline(0), with_deadline(HARD_AT)], HARD_AT),
        ] {
            let j = Job::parse(&example("assign")).unwrap();
            let (mut s, mut given, mut control) = script(&j);
            {
                let run = control.beside(given.cap, given.limits, &mut given.out, || ());
                tokio::pin!(run);
                for line in &lines {
                    s.warned_by(run.as_mut(), 0, line.clone()).await;
                }
            }
            let found = control.hard_at - s.t0;
            assert_eq!(found, Duration::from_secs(hard), "{lines:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_end_before_the_late_hard_limit_of_cap_stops_the_run_once() {
        // The last second of the run, and the first at which cap ends it.
        for (secs, ends) in [(7210, true), (HARD_AT - 1, true), (HARD_AT, false)] {
            let j = Job::parse(&example("assign")).unwrap();
            let (mut s, mut given, mut control) = script(&j);
            let stops = Cell::new(0);
            let mut end;
            let ended = {
                let run = control.beside(given.cap, given.limits, &mut given.out, || {
                    stops.set(stops.get() + 1)
                });
                tokio::pin!(run);
                let warning = s.warned(run.as_mut(), 0).await;
                at(s.t0, secs).await;
                end = answer(&j.turn_id, &warning, json!({"action":"end"}));
                s.replies.try_send(end.clone()).unwrap();
                s.replies.try_send(end.clone()).unwrap();
                assert!(polled(run.as_mut()).await.is_pending());
                assert_eq!(stops.get(), i32::from(ends), "{secs}");
                s.exit.send(143).unwrap();
                let Poll::Ready((Ok(143), ended)) = polled(run).await else {
                    panic!("{secs}: the run goes on");
                };
                ended
            };
            let reason = control.settle(ended, false);
            assert_eq!(reason.as_deref(), ends.then_some("as asked"), "{secs}");

            // The repeat, which came while cap stopped the run, does not end the push after it.
            next_step(&mut control).await;
            assert!(control.ended().is_none(), "{secs}");
            assert_eq!(s.replies.capacity(), s.replies.max_capacity());
            // An end of the turn does.
            end.as_object_mut().unwrap().remove("warning");
            s.replies.try_send(end).unwrap();
            next_step(&mut control).await;
            assert_eq!(control.ended().unwrap().0, "controller ended: as asked");
        }
    }

    // Cap reaches its limit at 7260. Its soft line was read a second late, so until 7261 the
    // role does not know. Cap's result tells.
    #[tokio::test(start_paused = true)]
    async fn an_answer_to_a_warning_yields_to_the_time_limit_that_cap_reports() {
        // Read while cap waits for the command to stop, or only once cap had finished.
        for finished in [false, true] {
            for scoped in [true, false] {
                let j = Job::parse(&example("assign")).unwrap();
                let (mut s, mut given, mut control) = script(&j);
                let ended = {
                    let run = control.beside(given.cap, given.limits, &mut given.out, || ());
                    tokio::pin!(run);
                    let warning = s.warned(run.as_mut(), 1000).await;
                    at(s.t0, HARD_AT).await;
                    tokio::time::advance(Duration::from_millis(200)).await;
                    let mut end = answer(&j.turn_id, &warning, json!({"action":"end"}));
                    if !scoped {
                        end.as_object_mut().unwrap().remove("warning");
                    }
                    s.replies.try_send(end).unwrap();
                    if !finished {
                        assert!(polled(run.as_mut()).await.is_pending());
                    }
                    s.exit.send(143).unwrap();
                    let Poll::Ready((Ok(143), ended)) = polled(run).await else {
                        panic!("the run goes on");
                    };
                    ended
                };
                assert_eq!(ended.is_some(), !finished);
                let reason = control.settle(ended, true);
                next_step(&mut control).await;
                // An end of the turn applies whenever the turn runs.
                let found = reason.or(control.ended().map(|(why, _)| why));
                assert_eq!(found.is_some(), !scoped, "{finished} {scoped}: {found:?}");
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn only_the_first_time_line_of_cap_itself_moves_the_hard_limit() {
        let j = Job::parse(&example("assign")).unwrap();
        assert!(Passed::read(&json!({"cap":"result"})).is_none());
        let own = ("time", "90m");
        // The lines of one run, in order, and the hard limit after them.
        for (lines, hard) in [
            // Before cap can have written it, and then cap's.
            (vec![(100, own)], HARD_SECS),
            (vec![(100, own), (SOFT_AT, own)], HARD_AT),
            (vec![(SOFT_AT, ("memory", "90m"))], HARD_SECS),
            (vec![(SOFT_AT, ("time", "1h"))], HARD_SECS),
            // After cap's.
            (vec![(SOFT_AT, own), (HARD_AT - 1, ("time", "1h"))], HARD_AT),
            (vec![(SOFT_AT, own), (HARD_AT - 1, own)], HARD_AT),
        ] {
            let (cross, limits) = mpsc::channel(1);
            let mut control = Control::new(&j, mpsc::channel(1).1);
            let t0 = Instant::now();
            {
                let mut out = Vec::new();
                let run = control.beside(std::future::pending::<()>(), limits, &mut out, || ());
                tokio::pin!(run);
                assert!(polled(run.as_mut()).await.is_pending());
                for (secs, (limit, soft)) in &lines {
                    at(t0, *secs).await;
                    let line = json!({"cap":"soft","limit":limit,"soft":soft});
                    cross.try_send(Passed::read(&line).unwrap()).unwrap();
                    assert!(polled(run.as_mut()).await.is_pending());
                }
            }
            let found = control.hard_at - t0;
            assert_eq!(found, Duration::from_secs(hard), "{lines:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn go_on_to_or_beyond_the_hard_limit_leaves_the_warning_open() {
        let j = Job::parse(&example("assign")).unwrap();
        let mut ctrl = Control::new(&j, mpsc::channel(1).1);
        let event = ctrl.event("still running");
        for secs in [0, HARD_SECS, HARD_SECS + 1, u64::MAX] {
            ctrl.apply(
                &json!({"turn":j.turn_id,"warning":event["warning"]["id"],"reason":"renew",
                "decision":{"action":"go-on","after_secs":secs}}),
            );
            assert!(ctrl.current.is_some());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn go_on_applies_to_the_live_turn_and_rejects_foreign_stale_and_duplicate_answers() {
        let j = Job::parse(&example("assign")).unwrap();
        let mut control = Control::new(&j, mpsc::channel(1).1);
        let first = control.event("working");
        let mut answer = json!({"turn":"wrong","warning":first["warning"]["id"],"decision":{"action":"go-on","after_secs":30},"reason":"more"});
        control.apply(&answer);
        assert!(control.current.is_some());
        answer["turn"] = json!(j.turn_id);
        control.apply(&answer);
        assert!(control.current.is_none());
        answer["decision"] = json!({"action":"end"});
        assert!(control.apply(&answer).is_none());
        tokio::time::advance(Duration::from_secs(30)).await;
        let second = control.event("again");
        assert_ne!(first["warning"]["id"], second["warning"]["id"]);
        assert!(control.apply(&answer).is_none());
        answer["warning"] = second["warning"]["id"].clone();
        tokio::time::advance(Duration::from_secs(HARD_SECS)).await;
        assert!(control.apply(&answer).is_none());
    }
    #[tokio::test(start_paused = true)]
    async fn end_stops_the_live_turn_once_with_controller_ended_and_no_retry() {
        use hgl_ai_kit::testing::player::Contracts;
        let req = example("assign");
        let j = Job::parse(&req).unwrap();
        let mut ctrl = Control::new(&j, mpsc::channel(1).1);
        let event = ctrl.event("still running");
        let mut end = json!({"turn":j.turn_id,"warning":event["warning"]["id"],"reason":"stop","decision":{"action":"end"}});
        assert_eq!(ctrl.apply(&end).unwrap().reason, "stop");
        let record = json!({"args":["--request","turn.json","--json"],"request":req,"control":{"out":[event],"in":[end]},"exit":0,
          "result":{"messages":[],"outcome":"failed","failure":{"turn_id":j.turn_id,"why":"stop","ending":{"kind":"controller-ended","reason":"stop"}}}});
        let dir = crate::inputs::staged(|name| name.ends_with(".schema.json"));
        let mut contracts = Contracts::open(&[dir.path().to_owned()]).unwrap();
        let errors = contracts.check("cmd.roles.turn.v2", &record);
        assert!(errors.is_empty(), "{errors:?}");
        end.as_object_mut().unwrap().remove("warning");
        assert_eq!(
            Control::new(&j, mpsc::channel(1).1).apply(&end),
            Some(End {
                reason: "stop".into(),
                scoped: false
            })
        );
    }

    crate::integration_items!("src_soft_limit.rs");
}
