//! Settings in force: a unit's host-file table with its live rules over it.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::sync::watch;

use crate::contract::Contract;
use crate::hub::Hub;
use crate::settings::{self, ConfigError};
use crate::way::Check;

const RULES: &str = "doc.rules.rules";

/// One unit's settings, checked as a whole after its live rules are applied.
pub trait Settings: Contract + Default + Clone + PartialEq + Send + Sync + 'static {
    /// The unit's table in the host file and section of `doc.rules.rules`.
    const UNIT: &'static str;

    /// Check rules between fields. Name keys at fault, never their values.
    fn check(&self) -> Result<(), String> {
        Ok(())
    }
}

struct Inner<T: Settings> {
    hub: Option<Arc<dyn Hub>>,
    host_file: Option<PathBuf>,
    values: watch::Sender<T>,
    refused: Mutex<Option<String>>,
    refreshing: tokio::sync::Mutex<()>,
}

/// The last usable settings of one process. A refused refresh changes none of them.
pub struct Live<T: Settings> {
    inner: Arc<Inner<T>>,
}

impl<T: Settings> Clone for Live<T> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<T: Settings> Live<T> {
    /// Start with the defaults. [`refresh`](Self::refresh) reads both sources again.
    pub fn new(hub: Arc<dyn Hub>, host_file: Option<PathBuf>) -> Self {
        Self::from_sources(Some(hub), host_file, T::default())
    }

    /// Fixed settings for a test. Refreshing one changes nothing and does no I/O.
    pub fn fixed(value: T) -> Self {
        Self::from_sources(None, None, value)
    }

    fn from_sources(hub: Option<Arc<dyn Hub>>, host_file: Option<PathBuf>, value: T) -> Self {
        Self {
            inner: Arc::new(Inner {
                hub,
                host_file,
                values: watch::Sender::new(value),
                refused: Mutex::new(None),
                refreshing: tokio::sync::Mutex::new(()),
            }),
        }
    }

    fn refusal(&self) -> MutexGuard<'_, Option<String>> {
        self.inner
            .refused
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Read the host file and rules again. Keep the last good value if either is refused.
    pub async fn refresh(&self) -> T {
        let Some(hub) = self.inner.hub.clone() else {
            return self.get();
        };
        // A read that started later must not be committed before one that started earlier.
        let _refresh = self.inner.refreshing.lock().await;
        match self.read(hub).await {
            Ok(value) => {
                *self.refusal() = None;
                self.inner.values.send_if_modified(|now| {
                    if *now == value {
                        return false;
                    }
                    tracing::info!(unit = T::UNIT, "new settings are in force");
                    *now = value;
                    true
                });
            }
            Err(why) => {
                let mut refused = self.refusal();
                if refused.as_deref() != Some(&why) {
                    tracing::warn!(unit = T::UNIT, %why, "kept the last good settings");
                }
                *refused = Some(why);
            }
        }
        self.get()
    }

    async fn read(&self, hub: Arc<dyn Hub>) -> Result<T, String> {
        let local: T = match self.inner.host_file.as_deref() {
            Some(path) => settings::load_from(path, T::UNIT).map_err(host_refusal)?,
            None => T::default(),
        };
        let mut effective = serde_json::to_value(local)
            .map_err(|_| "the host settings do not serialize to JSON".to_owned())?;
        let object = effective
            .as_object_mut()
            .ok_or_else(|| "the host settings are not an object".to_owned())?;
        let rules = hub
            .doc_get(RULES)
            .await
            .map_err(|_| "cannot read deployment rules".to_owned())?;
        if let Some(rules) = rules {
            let root = rules
                .value
                .as_object()
                .ok_or_else(|| "deployment rules are not an object".to_owned())?;
            if let Some(overrides) = root.get(T::UNIT) {
                let overrides = overrides
                    .as_object()
                    .ok_or_else(|| format!("rules {} must be an object", T::UNIT))?;
                for (key, value) in overrides {
                    object.insert(key.clone(), value.clone());
                }
            }
        }
        let value: T = crate::contract::read(&effective).map_err(|e| e.to_string())?;
        value.check()?;
        Ok(value)
    }

    /// The settings in force, without I/O.
    pub fn get(&self) -> T {
        self.inner.values.borrow().clone()
    }

    /// A receiver notified only when the settings in force change.
    pub fn changes(&self) -> watch::Receiver<T> {
        self.inner.values.subscribe()
    }

    /// The settings in force and, where the last refresh was refused, why.
    pub fn check(&self) -> Check {
        let shown = serde_json::to_string(&self.get())
            .unwrap_or_else(|_| "settings cannot be shown".to_owned());
        match self.refusal().clone() {
            Some(why) => Check::warn(
                "settings",
                format!("{why}; in force: {shown}"),
                "correct the host file or deployment rules",
            ),
            None => Check::ok("settings", shown),
        }
    }
}

fn host_refusal(error: ConfigError) -> String {
    match error {
        ConfigError::Read { source, .. } => {
            format!("the host file cannot be read: {}", source.kind())
        }
        ConfigError::Parse { fault, at, .. } => match at {
            Some((line, column)) => {
                format!("the host file is not TOML: {fault} at line {line}, column {column}")
            }
            None => format!("the host file is not TOML: {fault}"),
        },
        ConfigError::Table { unit, fault, .. } => {
            format!("the host file's [{unit}] table: {fault}")
        }
        ConfigError::Invalid(_) => "the host file's unit table is not a table".to_owned(),
        ConfigError::NoHome => "no home directory".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use serde::{Deserialize, Serialize};
    use serde_json::json;

    use super::*;
    use crate::hub::memory::MemoryHub;
    use crate::testing::hub_process::OwnedDir;
    use crate::way::Level;

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(default, deny_unknown_fields)]
    struct Sample {
        running_version: String,
        boot: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        pid: Option<u64>,
    }

    impl Default for Sample {
        fn default() -> Self {
            Self {
                running_version: "one".into(),
                boot: "20270101T000000Z".into(),
                pid: None,
            }
        }
    }

    impl Contract for Sample {
        const ID: &'static str = "up.v1";
        const KIND: &'static str = "up";
        const V: u32 = 1;
    }

    impl Settings for Sample {
        const UNIT: &'static str = "sample";

        fn check(&self) -> Result<(), String> {
            if self.pid.is_some_and(|pid| pid > 10) {
                return Err("pid must be at most its limit".into());
            }
            Ok(())
        }
    }

    fn write(path: &std::path::Path, text: &str) {
        std::fs::write(path, text).unwrap();
    }

    fn host(path: &std::path::Path, version: &str, pid: Option<u64>) {
        let pid = pid.map_or(String::new(), |pid| format!("pid = {pid}\n"));
        write(
            path,
            &format!("[sample]\nrunning_version = '{version}'\nboot = '20270102T000000Z'\n{pid}"),
        );
    }

    #[tokio::test]
    async fn fixed_settings_never_do_io_or_change() {
        let value = Sample {
            running_version: "fixed".into(),
            ..Sample::default()
        };
        let live = Live::fixed(value.clone());
        let changes = live.changes();
        assert_eq!(live.refresh().await, value);
        assert_eq!(live.get(), value);
        assert!(!changes.has_changed().unwrap());
        assert_eq!(live.check().level, Level::Ok);
    }

    #[tokio::test]
    async fn file_and_rules_make_one_effective_value() {
        let root = OwnedDir::new("kit-live-settings").unwrap();
        let path = root.path().join("host.toml");
        host(&path, "file", Some(2));
        let (memory, _) = MemoryHub::scripted();
        let rules = memory.connect("rules");
        rules
            .doc_create(RULES, json!({"sample": {"pid": 4}}))
            .await
            .unwrap();
        let live = Live::<Sample>::new(Arc::new(memory.connect("sample")), Some(path.clone()));
        let mut changes = live.changes();

        let effective = live.refresh().await;
        assert_eq!(effective.running_version, "file");
        assert_eq!(effective.pid, Some(4));
        assert!(changes.has_changed().unwrap());
        assert_eq!(changes.borrow_and_update().pid, Some(4));
        assert_eq!(live.refresh().await, effective);
        assert!(!changes.has_changed().unwrap());

        let revision = rules.doc_get(RULES).await.unwrap().unwrap().revision;
        rules
            .doc_update(
                RULES,
                json!({"sample": {"running_version": "rules"}}),
                revision,
            )
            .await
            .unwrap();
        let effective = live.refresh().await;
        assert_eq!(effective.running_version, "rules");
        assert_eq!(
            effective.pid,
            Some(2),
            "removing an override restores the file"
        );
        assert!(changes.has_changed().unwrap());
    }

    #[tokio::test]
    async fn a_refused_set_keeps_the_last_good_one_and_health_says_why() {
        let root = OwnedDir::new("kit-live-refusal").unwrap();
        let path = root.path().join("host.toml");
        const SECRET: &str = "SECRETMARK";
        host(&path, "good", Some(3));
        let (memory, _) = MemoryHub::scripted();
        let rules = memory.connect("rules");
        let mut revision = rules.doc_create(RULES, json!({})).await.unwrap();
        let live = Live::<Sample>::new(Arc::new(memory.connect("sample")), Some(path.clone()));
        let good = live.refresh().await;
        let changes = live.changes();

        for (overrides, why) in [
            (json!({"sample": {"pid": 0}}), "/pid"),
            (json!({"sample": {"pid": 11}}), "pid must"),
            (json!({"sample": []}), "must be an object"),
        ] {
            revision = rules
                .doc_update(
                    RULES,
                    json!({ "other": SECRET, "sample": overrides["sample"] }),
                    revision,
                )
                .await
                .unwrap();
            assert_eq!(live.refresh().await, good);
            assert!(!changes.has_changed().unwrap());
            let check = live.check();
            assert_eq!(check.level, Level::Warn);
            assert!(check.detail.contains(why), "{check:?}");
            assert!(check.detail.contains("in force:"), "{check:?}");
            assert!(!check.detail.contains(SECRET), "{check:?}");
            assert!(!check.detail.contains("host.toml"), "{check:?}");
        }

        rules.doc_update(RULES, json!({}), revision).await.unwrap();
        assert_eq!(live.refresh().await, good);
        assert_eq!(live.check().level, Level::Ok);
    }

    #[tokio::test]
    async fn a_bad_file_never_leaks_its_values_or_path() {
        let root = OwnedDir::new("kit-live-file-refusal").unwrap();
        let path = root.path().join("host.toml");
        host(&path, "good", Some(3));
        let (memory, _) = MemoryHub::scripted();
        let live = Live::<Sample>::new(Arc::new(memory.connect("sample")), Some(path.clone()));
        let good = live.refresh().await;

        for text in [
            "[sample]\nrunning_version = 'SECRETMARK\n",
            "[sample]\nrunning_version = 12\nboot = '20270102T000000Z'\n",
            "[sample]\nunknown = 'SECRETMARK'\n",
            "sample = 'SECRETMARK'\n",
        ] {
            write(&path, text);
            assert_eq!(live.refresh().await, good);
            let detail = live.check().detail;
            assert!(!detail.contains("SECRETMARK"), "{detail}");
            assert!(!detail.contains("host.toml"), "{detail}");
            assert!(!detail.contains(root.path().to_str().unwrap()), "{detail}");
        }

        std::fs::remove_file(&path).unwrap();
        assert_eq!(live.refresh().await, good);
        assert!(live.check().detail.contains("cannot be read"));
    }

    #[tokio::test]
    async fn without_a_file_or_rules_document_the_defaults_apply() {
        let (memory, _) = MemoryHub::scripted();
        let live = Live::<Sample>::new(Arc::new(memory.connect("sample")), None);
        assert_eq!(live.refresh().await, Sample::default());
        let check = live.check();
        assert_eq!(check.level, Level::Ok, "{check:?}");
    }
}
