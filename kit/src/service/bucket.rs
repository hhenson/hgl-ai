//! How much the unit's own bucket holds, for `health` (hgl-ai#8071). The row warns above the
//! limits of `[kit]` and where the hub does not say, and never fails.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::task::JoinSet;
use tokio::time::{Instant, timeout};

use crate::clock::{Time, utc_stamp};
use crate::hub::{self, Hub, Result, StreamState};
use crate::settings::Count;
use crate::way::Check;

/// The least time from one read to the next, also where the first one failed.
const EVERY: Duration = Duration::from_secs(600);

/// How long the health that begins a read waits for it. A later one only looks.
const WAIT: Duration = Duration::from_secs(2);

const GB: u64 = 1_000_000_000;

/// Where the host file does not say.
const KEYS: u64 = 150_000;
const GBS: u64 = 10;

pub(super) struct Bucket {
    hub: Arc<dyn Hub>,
    /// What the hub is asked for, and the stream that has it.
    of: String,
    stream: String,
    limits: Limits,
    /// When the last read began.
    asked: Option<Instant>,
    /// The read that waits: one at most. It ends with this.
    reading: JoinSet<Result<StreamState>>,
    /// The last answer, and when it came.
    last: Option<(StreamState, Time)>,
    /// Why there is no newer one.
    missing: Option<String>,
}

struct Limits {
    keys: Count,
    gb: Count,
}

impl Limits {
    /// Read at once, so that a value that turns bad later leaves this one in force.
    fn new(file: Option<PathBuf>) -> Self {
        let mut this = Self {
            keys: Count::new(file.clone(), "bucket_keys", KEYS, 1..=1_000_000_000),
            gb: Count::new(file, "bucket_gb", GBS, 1..=100_000),
        };
        this.reread();
        this
    }

    fn reread(&mut self) -> Vec<String> {
        let refused = [self.keys.reread(), self.gb.reread()];
        refused.into_iter().flatten().collect()
    }

    /// The figures of `state`, and the settings that they are above.
    fn figures(&self, state: &StreamState) -> (String, Vec<&'static str>) {
        let (keys, gb) = (self.keys.n, self.gb.n);
        let text = format!(
            "{} keys (limit {keys}), {} messages, {:.3} GB (limit {gb})",
            state.keys,
            state.messages,
            state.bytes as f64 / GB as f64,
        );
        let above = [
            (state.keys > keys, "bucket_keys"),
            (state.bytes > gb * GB, "bucket_gb"),
        ];
        let above = above.into_iter().filter(|(is, _)| *is);
        (text, above.map(|(_, key)| key).collect())
    }
}

impl Bucket {
    pub(super) fn new(unit: &str, hub: Arc<dyn Hub>, file: Option<PathBuf>) -> Self {
        Self {
            hub,
            of: format!("doc.{unit}.>"),
            stream: format!("KV_{}", hub::nats::bucket(unit)),
            limits: Limits::new(file),
            asked: None,
            reading: JoinSet::new(),
            last: None,
            missing: None,
        }
    }

    pub(super) async fn check(&mut self) -> Check {
        let refused = self.limits.reread();
        self.read().await;
        let (mut parts, mut fixes) = (Vec::new(), Vec::new());
        if let Some(why) = &self.missing {
            parts.push(format!("the hub does not say what it holds: {why}"));
            fixes
                .push("see that the hub answers: it is asked again 10 minutes after the last time");
        }
        if let Some((state, at)) = &self.last {
            let (text, above) = self.limits.figures(state);
            parts.push(format!("{text}, read {}", utc_stamp(*at)));
            if !above.is_empty() {
                parts.push(format!("above [kit] {}", above.join(" and ")));
                fixes
                    .push("summarise and archive its history, or raise the limit in the host file");
            }
        }
        if !refused.is_empty() {
            parts.extend(refused);
            fixes.push("mend [kit] bucket_keys or bucket_gb of the host file");
        }
        let detail = format!("{}: {}", self.stream, parts.join("; "));
        match fixes.is_empty() {
            true => Check::ok("bucket", detail),
            false => Check::warn("bucket", detail, fixes.join("; ")),
        }
    }

    /// Take the answer that came, or ask where it is time to.
    async fn read(&mut self) {
        let mut done = self.reading.try_join_next();
        let due = self.asked.is_none_or(|at| at.elapsed() >= EVERY);
        if done.is_none() && self.reading.is_empty() && due {
            self.asked = Some(Instant::now());
            let (hub, of) = (self.hub.clone(), self.of.clone());
            self.reading
                .spawn(async move { hub.stream_state(&of).await });
            done = timeout(WAIT, self.reading.join_next()).await.ok().flatten();
        }
        match done {
            Some(Ok(Ok(state))) => {
                self.last = Some((state, self.hub.clock().now()));
                self.missing = None;
            }
            Some(Ok(Err(e))) => self.missing = Some(e.to_string()),
            Some(Err(e)) => self.missing = Some(format!("the read stopped: {e}")),
            None if !self.reading.is_empty() => self.missing = Some("no answer yet".into()),
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(keys: u64, bytes: u64) -> StreamState {
        StreamState {
            stream: "KV_doc_sample".into(),
            subject: "$KV.doc_sample.>".into(),
            created: Time::UNIX_EPOCH,
            last: 9,
            keys,
            messages: 7,
            bytes,
        }
    }

    #[test]
    fn each_limit_warns_above_it_alone() {
        let limits = Limits::new(None);
        let above = |keys, bytes| limits.figures(&state(keys, bytes)).1;
        for keys in [KEYS - 1, KEYS] {
            for bytes in [10 * GB - 1, 10 * GB] {
                assert!(above(keys, bytes).is_empty(), "{keys} {bytes}");
            }
        }
        assert_eq!(above(KEYS + 1, 10 * GB), ["bucket_keys"]);
        assert_eq!(above(KEYS, 10 * GB + 1), ["bucket_gb"]);
        assert_eq!(above(KEYS + 1, 10 * GB + 1), ["bucket_keys", "bucket_gb"]);
        assert_eq!(
            limits.figures(&state(3, 1_234_567_890)).0,
            "3 keys (limit 150000), 7 messages, 1.235 GB (limit 10)"
        );
    }

    #[test]
    fn a_bad_limit_keeps_the_last_good_one_and_says_so() {
        let dir = crate::testing::hub_process::OwnedDir::new("kit-bucket").unwrap();
        let file = dir.path().join("host.toml");
        let write = |text: &str| std::fs::write(&file, text).unwrap();
        write("[kit]\nbucket_keys = 5\nbucket_gb = 2\n");
        let mut limits = Limits::new(Some(file.clone()));
        for bad in [
            "[kit]\nbucket_keys = 0\nbucket_gb = 0\n",
            "[kit]\nbucket_keys = \"many\"\nbucket_gb = 1.5\n",
            "[kit]\nbucket_keys = -1\nbucket_gb = 100001\n",
            "[kit",
        ] {
            write(bad);
            let why = limits.reread();
            assert_eq!(why.len(), 2, "{bad}");
            assert!(why[0].ends_with("; in force: 5"), "{why:?}");
            assert!(why[1].ends_with("; in force: 2"), "{why:?}");
            assert_eq!((limits.keys.n, limits.gb.n), (5, 2), "{bad}");
        }
        write("[kit]\nbucket_keys = 6\n");
        assert!(limits.reread().is_empty());
        assert_eq!((limits.keys.n, limits.gb.n), (6, GBS));
    }
}
