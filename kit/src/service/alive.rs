//! `doc.<unit>.alive.<host>` (`alive.v1`): that this process runs and reaches the hub. A
//! service writes it as it starts and then every `alive_every`, in a task of its own, so
//! that a long unit of work does not hold it up. A write that fails is tried at the next
//! beat and stops nothing.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use crate::clock::utc_stamp;
use crate::hub::{Hub, HubError, Result, Revision};
use crate::settings::{self, ConfigError};
use crate::way::{Alive, Check, Up};

/// The table of the host file that the kit of every unit reads.
const TABLE: &str = "kit";

/// Seconds between two beats, where the host file does not say.
const DEFAULT: u64 = 60;

/// The most: a reader takes a service as silent after three beats.
const MOST: u64 = 600;

/// Why there is no beat, or not as the host file asks; for `health`.
#[derive(Clone, Default)]
pub(super) struct Trouble(Arc<Mutex<Option<String>>>);

impl Trouble {
    /// Logged as it changes, not at each beat.
    fn set(&self, now: Option<String>) {
        let mut last = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if *last != now {
            match &now {
                Some(why) => tracing::warn!(%why, "sign of life"),
                None => tracing::info!("sign of life: as it should be"),
            }
            *last = now;
        }
    }

    pub(super) fn check(&self) -> Option<Check> {
        let why = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let fix = "mend [kit] alive_every of the host file, or what the hub refuses";
        why.as_ref().map(|why| Check::warn("alive", why, fix))
    }
}

/// A wait of `[kit]` of the host file, such as `alive_every`, read again at each use. A bad
/// value keeps the last good one.
pub(super) struct Every {
    file: Option<PathBuf>,
    key: &'static str,
    /// In seconds, where the file does not say.
    default: u64,
    most: u64,
    /// In force.
    pub(super) secs: u64,
}

impl Every {
    pub(super) fn new(file: Option<PathBuf>, key: &'static str, default: u64, most: u64) -> Self {
        Self {
            file,
            key,
            default,
            most,
            secs: default,
        }
    }

    /// Why the file's value is not in force. It names the key and never the value.
    pub(super) fn reread(&mut self) -> Option<String> {
        match self.read() {
            Ok(secs) => {
                self.secs = secs;
                None
            }
            Err(why) => Some(format!("{why}; in force: {}s", self.secs)),
        }
    }

    /// Other keys of the table are not refused: units with newer kits read the same file.
    fn read(&self) -> std::result::Result<u64, String> {
        let Some(file) = &self.file else {
            return Ok(self.default);
        };
        let table: toml::Table = match settings::load_from(file, TABLE) {
            Ok(table) => table,
            Err(ConfigError::Read { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound =>
            {
                return Ok(self.default);
            }
            // The errors' own texts quote the file.
            Err(ConfigError::Read { source, .. }) => {
                return Err(format!("the host file cannot be read: {}", source.kind()));
            }
            Err(ConfigError::Parse { .. }) => return Err("the host file is not TOML".into()),
            Err(_) => return Err("[kit] of the host file is not a table".into()),
        };
        let Some(value) = table.get(self.key) else {
            return Ok(self.default);
        };
        let secs = value.as_str().and_then(settings::parse_duration);
        secs.map(|d| d.as_secs())
            .filter(|s| (1..=self.most).contains(s))
            .ok_or_else(|| {
                let (key, most) = (self.key, self.most);
                format!("[kit] {key} is not a duration from 1s to {most}s")
            })
    }
}

/// The task that writes the record. Dropped, as where the service is ended, it ends.
pub(super) struct Beats(tokio::task::JoinHandle<()>);

impl Beats {
    /// End it, and return once no write of it can follow.
    pub(super) async fn end(mut self) {
        self.0.abort();
        drop((&mut self.0).await);
    }
}

impl Drop for Beats {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Begin the beats of the process of `up`. `None`, with a line in the log, where the
/// record can have no name: its host has none.
pub(super) fn start(
    unit: &str,
    up: &Up,
    hub: Arc<dyn Hub>,
    file: Option<PathBuf>,
    trouble: Trouble,
) -> Option<Beats> {
    let Some(host) = up.host.clone() else {
        tracing::warn!(%unit, "no sign of life: this host has no name");
        return None;
    };
    let name = match Alive::name(unit, &host) {
        Ok(name) => name,
        Err(why) => {
            tracing::warn!(%unit, %why, "no sign of life: the host's name is no key");
            return None;
        }
    };
    let beat = Beat {
        hub,
        name,
        record: Alive {
            unit: unit.to_owned(),
            host,
            version: up.running_version.clone(),
            id: up.id.clone(),
            started_at: up.started_at.clone(),
            at: String::new(),
            every_s: DEFAULT,
        },
        every: Every::new(file, "alive_every", DEFAULT, MOST),
        last: None,
        trouble,
    };
    Some(Beats(tokio::spawn(beat.run())))
}

struct Beat {
    hub: Arc<dyn Hub>,
    name: String,
    record: Alive,
    every: Every,
    /// The revision that this process wrote last.
    last: Option<Revision>,
    trouble: Trouble,
}

impl Beat {
    async fn run(mut self) {
        let clock = self.hub.clock();
        loop {
            let refused = self.every.reread();
            let now = clock.now();
            self.record.at = utc_stamp(now);
            self.record.every_s = self.every.secs;
            let failed = match self.write().await {
                Ok(()) => None,
                Err(e) => Some(format!("{} is not written: {e}", self.name)),
            };
            self.trouble.set(failed.or(refused));
            let every = i64::try_from(self.every.secs).expect("at most MOST");
            clock.until(now + chrono::Duration::seconds(every)).await;
        }
    }

    /// Write the record over the last one, whoever wrote that: of a process that takes
    /// over and the one that leaves, a reader takes the last, and `id` tells them apart.
    async fn write(&mut self) -> Result<()> {
        if let Some(revision) = self.last.take() {
            match self.put(Some(revision)).await {
                // Another process wrote it.
                Err(HubError::Conflict { .. }) => {}
                written => return written,
            }
        }
        match self.over().await {
            Err(HubError::Conflict { .. }) => self.over().await,
            written => written,
        }
    }

    async fn over(&mut self) -> Result<()> {
        let there = self.hub.doc_get(&self.name).await?;
        // The builder kept a document of its own under this name, which its peers read
        // (hgl-ai#3889): one that is no `alive.v1` is the unit's, and stays.
        if let Some(doc) = &there
            && serde_json::from_value::<Alive>(doc.value.clone()).is_err()
        {
            let why = "the unit has a document of its own there";
            return Err(HubError::Invalid(why.into()));
        }
        self.put(there.map(|doc| doc.revision)).await
    }

    async fn put(&mut self, over: Option<Revision>) -> Result<()> {
        let value = super::to_value(&self.record);
        self.last = Some(match over {
            Some(revision) => self.hub.doc_update(&self.name, value, revision).await?,
            None => self.hub.doc_create(&self.name, value).await?,
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bad_value_keeps_the_last_good_one_and_says_so() {
        let dir = crate::testing::hub_process::OwnedDir::new("kit-alive").unwrap();
        let file = dir.path().join("host.toml");
        let mut every = Every::new(Some(file.clone()), "alive_every", DEFAULT, MOST);
        assert_eq!((every.reread(), every.secs), (None, 60), "no file");
        let mut with = |text: &str| {
            std::fs::write(&file, text).unwrap();
            (every.reread(), every.secs)
        };
        assert_eq!(
            with("[kit]\nalive_every = \"20s\"\nlater = 1\n"),
            (None, 20)
        );
        for bad in [
            "[kit]\nalive_every = \"0s\"\n",
            "[kit]\nalive_every = \"601s\"\n",
            "[kit]\nalive_every = \"soon\"\n",
            "[kit]\nalive_every = 30\n",
            "kit = 1\n",
            "[kit",
        ] {
            let (why, secs) = with(bad);
            let why = why.expect(bad);
            assert!(why.ends_with("; in force: 20s"), "{why}");
            assert!(!why.contains("soon"), "{why}");
            assert_eq!(secs, 20, "{bad}");
        }
        assert_eq!(with("[kit]\nalive_every = \"10m\"\n"), (None, 600));
        assert_eq!(with("[other]\n"), (None, 60));
    }
}
