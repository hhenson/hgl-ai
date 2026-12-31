//! cmd.cap.run.v2 records. One warning per threshold, even if the next
//! sample is below it and a later sample crosses it again.
use super::{CapOutcome, CapSpec, PREFIX};
use serde_json::{Value, json};
use std::io::{self, Write};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

/// The two thresholds can both fire before the writer runs. Only progress
/// can follow them during supervision, and may be dropped under backpressure.
#[derive(Default)]
pub(super) struct Output {
    pending: Vec<String>,
    writer: Option<Writer>,
}

struct Writer {
    sender: mpsc::SyncSender<String>,
    thread: thread::JoinHandle<()>,
}

impl Writer {
    fn start(mut write: impl FnMut(&str) -> io::Result<()> + Send + 'static) -> io::Result<Self> {
        let (sender, lines) = mpsc::sync_channel::<String>(2);
        let thread = thread::Builder::new().spawn(move || {
            for line in lines {
                let _ = write(&line);
            }
        })?;
        Ok(Self { sender, thread })
    }
}

impl Output {
    pub(super) fn queue(&mut self, line: String, warning: bool) {
        self.queue_with(line, warning, || {
            Writer::start(|line| writeln!(io::stderr(), "{line}"))
        });
    }

    fn queue_with(
        &mut self,
        line: String,
        warning: bool,
        start: impl FnOnce() -> io::Result<Writer>,
    ) {
        if self.writer.is_none() {
            self.writer = start().ok();
        }
        let Some(writer) = &self.writer else {
            // Task slots may become available as workers exit. Only the two
            // soft warnings need to survive until the next diagnostic.
            if warning {
                self.pending.push(line);
            }
            return;
        };
        for pending in self.pending.drain(..) {
            let _ = writer.sender.try_send(pending);
        }
        let _ = writer.sender.try_send(line);
    }

    /// Only wait for stderr after cleanup, before returning the result.
    pub(super) fn finish(self) {
        self.finish_to(|line| {
            let _ = writeln!(io::stderr(), "{line}");
        });
    }

    fn finish_to(self, write: impl FnMut(String)) {
        if let Some(writer) = self.writer {
            drop(writer.sender);
            let _ = writer.thread.join();
        }
        self.pending.into_iter().for_each(write);
    }
}

#[derive(Default)]
pub(super) struct KillProgress {
    started: Option<Duration>,
    last: Duration,
    error: Option<String>,
}

impl KillProgress {
    /// Every signal inspects the tree. A later success can prove membership
    /// again, but must not erase the last failure from the operator's report.
    pub(super) fn signal(
        &mut self,
        sig: libc::c_int,
        dispatch: impl FnOnce() -> io::Result<()>,
        now: impl FnOnce() -> Duration,
    ) -> Option<io::Error> {
        let error = dispatch().err();
        if sig == libc::SIGKILL {
            self.started.get_or_insert_with(now);
        }
        if let Some(error) = &error {
            self.error = Some(error.to_string());
        }
        error
    }

    pub(super) fn report(&mut self, pid: u32, now: Duration) -> Option<String> {
        let elapsed = now.saturating_sub(self.started?);
        if elapsed.saturating_sub(self.last) < crate::REPORT_GRACE {
            return None;
        }
        self.last = elapsed;
        let error = self.error.as_deref().unwrap_or("none");
        Some(format!(
            "{PREFIX}: still waiting for PID {pid} {elapsed:?} after KILL, last inspection error: {}",
            error.escape_debug()
        ))
    }
}

#[derive(Clone, Default)]
pub struct SoftLimits {
    pub memory: Option<(u64, String)>,
    pub time: Option<(Duration, String)>,
}

impl SoftLimits {
    pub(super) fn observe(
        &mut self,
        elapsed: Duration,
        peak: Option<u64>,
        hard_at_ms: Option<u64>,
        output: &mut Output,
    ) {
        for line in self
            .crossings(elapsed, peak, hard_at_ms)
            .into_iter()
            .flatten()
        {
            output.queue(line.to_string(), true);
        }
    }

    pub(super) fn observe_peak(&mut self, peak: Option<u64>) {
        self.time = None;
        if let Some(line) = self.crossings(Duration::ZERO, peak, None)[1].as_ref() {
            let _ = writeln!(io::stderr(), "{line}");
        }
    }

    fn crossings(
        &mut self,
        elapsed: Duration,
        peak: Option<u64>,
        hard_at_ms: Option<u64>,
    ) -> [Option<Value>; 2] {
        let time = self.time.take_if(|(t, _)| elapsed >= *t);
        let time = time.map(|(_, s)| {
            let mut line = warning("time", s);
            if let Some(at) = hard_at_ms {
                line["hard_at_ms"] = json!(at);
            }
            line
        });
        let memory = self.memory.take_if(|(n, _)| peak.is_some_and(|p| p >= *n));
        [time, memory.map(|(_, s)| warning("memory", s))]
    }
}

fn warning(limit: &str, soft: String) -> Value {
    json!({"cap": "soft", "limit": limit, "soft": soft,
        "text": format!("{PREFIX}: the {soft} soft {limit} limit was passed")})
}

impl CapOutcome {
    /// `refused` says which socket calls of the run a limit of cap's own refused.
    pub(super) fn result_line(&self, spec: &CapSpec, refused: Option<String>) -> Value {
        let mut line = json!(self);
        line["cap"] = json!("result");
        line["mem_bytes"] = json!(spec.mem_bytes);
        let text = self
            .report(spec)
            .into_iter()
            .next()
            .or_else(|| self.peak_line(spec));
        let text = match (text, refused) {
            (Some(text), Some(refused)) => Some(format!("{text}; {refused}")),
            (None, Some(refused)) => Some(format!("{PREFIX}: {refused}")),
            (text, None) => text,
        };
        if let Some(text) = text {
            line["text"] = json!(text);
        }
        line
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stalled_warning_does_not_hold_up_supervision() {
        let supervisor = std::thread::current().id();
        let (entered, writing) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        let (sent, lines) = mpsc::channel();
        let writer = Writer::start(move |line| {
            assert_ne!(std::thread::current().id(), supervisor);
            if line.contains("time") {
                entered.send(()).unwrap();
                resume.recv().unwrap();
            }
            sent.send(line.to_owned()).unwrap();
            Err(io::Error::from(io::ErrorKind::BrokenPipe))
        })
        .unwrap();
        let mut output = Output {
            writer: Some(writer),
            ..Output::default()
        };
        let mut soft = SoftLimits {
            time: Some((Duration::ZERO, "0s".into())),
            memory: Some((512, "512B".into())),
        };
        soft.observe(Duration::ZERO, None, None, &mut output);
        writing.recv().unwrap();
        soft.observe(Duration::ZERO, Some(512), None, &mut output);
        for _ in 0..10 {
            output.queue("still waiting".into(), false);
        }
        release.send(()).unwrap();
        output.finish();
        let records: Vec<_> = lines.into_iter().collect();
        assert_eq!(records.len(), 3);
        assert!(records[0].contains("time"));
        assert!(records[1].contains("memory"));
        assert_eq!(records[2], "still waiting");
    }

    #[test]
    fn failed_start_retries_without_losing_warnings() {
        let mut output = Output::default();
        output.queue_with(
            "time".into(),
            true,
            || Err(io::ErrorKind::WouldBlock.into()),
        );
        let (sent, lines) = mpsc::channel();
        output.queue_with("memory".into(), true, || {
            Writer::start(move |line| {
                sent.send(line.to_owned()).unwrap();
                Ok(())
            })
        });
        output.finish_to(|_| panic!("writer recovered"));
        assert_eq!(lines.into_iter().collect::<Vec<_>>(), ["time", "memory"]);
    }

    #[test]
    fn cleanup_flushes_warnings_if_writer_never_started() {
        let mut output = Output::default();
        for (line, warning) in [("time", true), ("memory", true), ("progress", false)] {
            output.queue_with(line.into(), warning, || {
                Err(io::ErrorKind::WouldBlock.into())
            });
        }
        let mut lines = Vec::new();
        output.finish_to(|line| lines.push(line));
        assert_eq!(lines, ["time", "memory"]);
    }

    #[test]
    fn slow_discovery_does_not_count_towards_kill_grace() {
        let mut progress = KillProgress::default();
        let grace = crate::REPORT_GRACE;
        let clock = std::cell::Cell::new(Duration::ZERO);
        progress.signal(
            libc::SIGKILL,
            || {
                clock.set(grace);
                Ok(())
            },
            || clock.get(),
        );
        assert!(progress.report(42, clock.get() + crate::POLL).is_none());
        let first = progress.report(42, grace * 2).unwrap();
        assert!(first.contains("PID 42"));
        assert!(first.contains(&format!("{grace:?}")));
        assert!(progress.report(42, grace * 2 + crate::POLL).is_none());
        assert!(
            progress
                .report(42, grace * 3)
                .unwrap()
                .contains(&format!("{:?}", grace * 2))
        );
    }

    #[test]
    fn successful_kill_scan_keeps_the_forwarded_signal_error() {
        let mut progress = KillProgress::default();
        let grace = crate::REPORT_GRACE;
        progress.signal(
            libc::SIGKILL,
            || Err(io::Error::other("old")),
            || Duration::ZERO,
        );
        progress.signal(
            libc::SIGTERM,
            || Err(io::Error::other("list failed")),
            || grace,
        );
        let unproven = progress.signal(libc::SIGKILL, || Ok(()), || grace);
        assert!(unproven.is_none());
        assert!(progress.report(42, grace).unwrap().contains("list failed"));
    }

    #[test]
    fn thresholds_are_independent_and_keep_the_callers_spelling() {
        let mut soft = SoftLimits {
            memory: Some((512, ".5kiB".into())),
            time: Some((Duration::from_secs(60), "1m".into())),
        };
        assert_eq!(
            soft.crossings(Duration::ZERO, Some(511), None),
            [None, None]
        );
        let [time, memory] = soft.crossings(Duration::ZERO, Some(512), None);
        assert!(time.is_none());
        assert_eq!(memory.unwrap()["soft"], ".5kiB");
        let [time, memory] = soft.crossings(Duration::from_secs(60), Some(513), None);
        assert!(memory.is_none());
        let time = time.unwrap();
        assert_eq!(time["soft"], "1m");
        assert!(time.get("hard_at_ms").is_none());
        assert_eq!(
            soft.crossings(Duration::from_secs(70), Some(514), None),
            [None, None]
        );
    }

    #[test]
    fn delayed_observation_keeps_the_launch_deadline() {
        for elapsed in [60, 75] {
            let mut soft = SoftLimits {
                time: Some((Duration::from_secs(60), "1m".into())),
                memory: Some((512, "512B".into())),
            };
            let [time, memory] =
                soft.crossings(Duration::from_secs(elapsed), Some(512), Some(70_000));
            assert_eq!(time.unwrap()["hard_at_ms"], 70_000);
            assert!(memory.unwrap().get("hard_at_ms").is_none());
        }
    }
}
