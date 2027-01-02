//! The builder's waits. Live rules override individual fields of the host file.
use hgl_ai_kit::{Clock, settings};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::watch;

/// The longest that a sign of life may hold.
pub(crate) const MOST_ALIVE_FOR: Duration = Duration::from_secs(3600);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReadyMode {
    Head,
    Merged,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Waits {
    /// Recent artifact inventories to retain.
    pub artifact_cache: usize,
    /// Ordinary progress events per rolling minute, per build.
    pub progress_per_minute: usize,
    /// Total room for unique reserved packs on this host. Zero disables new charges.
    pub kept_bytes: u64,
    #[serde(with = "text")]
    pub keep_limit: Duration,
    #[serde(with = "text")]
    pub keep_sweep: Duration,
    /// Grace for an interrupted transfer with no run record.
    #[serde(with = "text")]
    pub transfer_idle: Duration,
    /// Non-transient refusals allowed while replacing a piece.
    pub reply_refusals: usize,
    /// Minimum number of taken entries before sweeping expired entries.
    pub reply_sweep_floor: usize,
    /// Ask the coordinator to place new Ready builds with their tests.
    pub ready_placement: bool,
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub ready_mode: std::collections::BTreeMap<String, ReadyMode>,
    /// How long the coordinator has to choose the host of a Ready. The asker's own deadline
    /// ends it earlier.
    #[serde(with = "text")]
    pub ready_ask: Duration,
    /// The longest expected wait on the host that holds the compiled files of an author's
    /// change, for which its next build still goes there.
    #[serde(with = "text")]
    pub warm_wait: Duration,
    /// Between two reads of this table.
    #[serde(with = "text")]
    pub reread: Duration,
    /// Between two tries to free a checkout that a command may still write.
    #[serde(with = "text")]
    pub kept_retry: Duration,
    /// Between two tries to take a queued build after the hub did not answer.
    #[serde(with = "text")]
    pub owner_retry: Duration,
    /// Slot to result, excluding idle resource waits. Zero selects the historical limit.
    #[serde(with = "text")]
    pub build_limit: Duration,
    /// The limit of one fetch of main. It holds locks that other builds wait for.
    #[serde(with = "text")]
    pub fetch_main: Duration,
    /// Between TERM and KILL for what a remote command left.
    #[serde(with = "text")]
    pub remote_grace: Duration,
    /// For the rest of a remote step's output once its session has ended. What still runs
    /// there can hold the output open.
    #[serde(with = "text")]
    pub step_output: Duration,
    /// How long a former builder's cap has after its TERM to end its command.
    #[serde(with = "text")]
    pub cap_grace: Duration,
    /// Between two signs of life.
    #[serde(with = "text")]
    pub alive_every: Duration,
    /// How long a sign of life holds. It goes with the sign, so the peers use this
    /// builder's value and not their own.
    #[serde(with = "text")]
    pub alive_for: Duration,
    /// How long another builder may give no sign of life, counted from the end of its last
    /// one, before this one takes over the builds that it had. 0: never.
    #[serde(with = "text")]
    pub absent_for: Duration,
    /// Before the rules document is watched again after its watch ended, and between two
    /// tries to show the step figures in force.
    #[serde(with = "text")]
    pub rules_retry: Duration,
    /// Between two tries to save the result of an ended build, to free a taken reply, to
    /// tell a fault of main and to serve requests again, after the hub did not take a write.
    #[serde(with = "text")]
    pub result_retry: Duration,
    /// How long the hub keeps a piece of an artifact that nobody said was taken, after
    /// its asker's wait ended. It covers the difference between two hosts' clocks.
    #[serde(with = "text")]
    pub reply_kept: Duration,
    /// Before the landings, the queue and the left checkouts are looked at again after a
    /// look that failed.
    #[serde(with = "text")]
    pub look_retry: Duration,
    /// Between two looks through the landed artifacts that another builder claimed for this
    /// one, beside the wake that the other sends.
    #[serde(with = "text")]
    pub claim_look: Duration,
    /// How long such a claim may wait for its build before the log and `health` warn of it.
    #[serde(with = "text")]
    pub claim_late: Duration,
    /// How long an author's own build may wait for a place before it ends with that answer.
    /// 0: for good, and the coordinator asks again for one that the operator ended.
    /// setting: 0s | file | rules: fallback for builder.waits.*.author_wait
    #[serde(with = "text")]
    pub author_wait: Duration,
    /// How long the oldest of them may wait before `health` warns.
    /// setting: 1800s | file | rules: fallback for builder.waits.*.author_late
    #[serde(with = "text")]
    pub author_late: Duration,
    /// Between two looks for the places of finished tasks that nothing removes any more,
    /// beside the look after each change.
    #[serde(with = "text")]
    pub left_look: Duration,
    /// How long the size of such a place counts while nothing uses the place.
    #[serde(with = "text")]
    pub left_measure: Duration,
    /// How long the copy of an artifact is tried again after a fault of the host. 0: once.
    #[serde(with = "text")]
    pub artifact_copy: Duration,
    /// Between two of those tries.
    #[serde(with = "text")]
    pub artifact_retry: Duration,
    /// How long a fault of main is known after the last build that met it. One that comes
    /// back later is told again.
    #[serde(with = "text")]
    pub fault_known: Duration,
    /// Retired: compatibility only. Standby request return delay now comes from
    /// `[kit] return_after_s` / `kit.return_after_s`.
    #[serde(with = "text")]
    pub standby_return: Duration,
}

impl Default for Waits {
    fn default() -> Self {
        Self {
            ready_placement: false,
            ready_mode: Default::default(),
            ready_ask: Duration::from_secs(30),
            // About what compiling afresh costs.
            warm_wait: Duration::from_secs(300),
            reread: Duration::from_secs(30),
            kept_retry: Duration::from_secs(30),
            owner_retry: Duration::from_secs(30),
            build_limit: Duration::ZERO,
            fetch_main: Duration::from_secs(600),
            remote_grace: Duration::from_secs(10),
            step_output: Duration::from_secs(5),
            cap_grace: Duration::from_secs(25),
            alive_every: Duration::from_secs(30),
            // Four signs: a slow hub, or a builder that is soon back after it was killed,
            // does not move work. An orderly stop withdraws the sign, so then a claim that
            // is not submitted moves at once, or ends as not run if no other builder is up.
            alive_for: Duration::from_secs(120),
            // As v2's `sleep_grace`: a laptop that is closed for a while keeps its builds.
            absent_for: Duration::from_secs(45 * 60),
            rules_retry: Duration::from_secs(30),
            artifact_cache: 16,
            progress_per_minute: 4,
            kept_bytes: 64 << 30,
            keep_limit: Duration::from_secs(86400),
            keep_sweep: Duration::from_secs(60),
            transfer_idle: Duration::from_secs(300),
            reply_refusals: 5,
            reply_sweep_floor: 1000,
            result_retry: Duration::from_secs(15),
            reply_kept: Duration::from_secs(30),
            look_retry: Duration::from_secs(30),
            claim_look: Duration::from_secs(120),
            // A release waits for the builds of its packages first.
            claim_late: Duration::from_secs(3600),
            author_wait: Duration::ZERO,
            author_late: Duration::from_secs(1800),
            left_look: Duration::from_secs(600),
            left_measure: Duration::from_secs(6 * 3600),
            artifact_copy: Duration::from_secs(60),
            artifact_retry: Duration::from_secs(5),
            fault_known: Duration::from_secs(7 * 86400),
            standby_return: Duration::from_secs(2),
        }
    }
}

impl Waits {
    /// Its refusals name a field and never a value: whatever was pasted there by mistake
    /// must not reach a log or the hub.
    fn of(table: &toml::Table) -> Result<Self, String> {
        let mut waits = Self::default();
        for (key, value) in table {
            if key == "ready_mode" {
                waits.ready_mode = value
                    .clone()
                    .try_into()
                    .map_err(|_| "waits.ready_mode must map repositories to head or merged")?;
                continue;
            }
            if key == "ready_placement" {
                waits.ready_placement = value
                    .as_bool()
                    .ok_or("waits.ready_placement must be a boolean")?;
                continue;
            }
            if key == "kept_bytes" {
                waits.kept_bytes = value
                    .as_integer()
                    .and_then(|n| u64::try_from(n).ok())
                    .ok_or("waits.kept_bytes must be a nonnegative integer")?;
                continue;
            }
            if key == "progress_per_minute" {
                waits.progress_per_minute = value
                    .as_integer()
                    .and_then(|n| usize::try_from(n).ok())
                    .ok_or("waits.progress_per_minute must be a nonnegative integer")?;
                continue;
            }
            let count = match key.as_str() {
                "artifact_cache" => Some(&mut waits.artifact_cache),
                "reply_refusals" => Some(&mut waits.reply_refusals),
                "reply_sweep_floor" => Some(&mut waits.reply_sweep_floor),
                _ => None,
            };
            if let Some(count) = count {
                *count = value
                    .as_integer()
                    .and_then(|n| usize::try_from(n).ok())
                    .ok_or_else(|| format!("waits.{key} must be a positive integer"))?;
                continue;
            }
            let field = match key.as_str() {
                "keep_limit" => &mut waits.keep_limit,
                "keep_sweep" => &mut waits.keep_sweep,
                "transfer_idle" => &mut waits.transfer_idle,
                "ready_ask" => &mut waits.ready_ask,
                "warm_wait" => &mut waits.warm_wait,
                "reread" => &mut waits.reread,
                "kept_retry" => &mut waits.kept_retry,
                "owner_retry" => &mut waits.owner_retry,
                "build_limit" => &mut waits.build_limit,
                "fetch_main" => &mut waits.fetch_main,
                "remote_grace" => &mut waits.remote_grace,
                "step_output" => &mut waits.step_output,
                "cap_grace" => &mut waits.cap_grace,
                "alive_every" => &mut waits.alive_every,
                "alive_for" => &mut waits.alive_for,
                "absent_for" => &mut waits.absent_for,
                "rules_retry" => &mut waits.rules_retry,
                "result_retry" => &mut waits.result_retry,
                "reply_kept" => &mut waits.reply_kept,
                "look_retry" => &mut waits.look_retry,
                "claim_look" => &mut waits.claim_look,
                "claim_late" => &mut waits.claim_late,
                "author_wait" => &mut waits.author_wait,
                "author_late" => &mut waits.author_late,
                "left_look" => &mut waits.left_look,
                "left_measure" => &mut waits.left_measure,
                "artifact_copy" => &mut waits.artifact_copy,
                "artifact_retry" => &mut waits.artifact_retry,
                "fault_known" => &mut waits.fault_known,
                "standby_return" => &mut waits.standby_return,
                _ => return Err("waits has a key that is not known".into()),
            };
            *field = value
                .as_str()
                .and_then(settings::parse_duration)
                .ok_or_else(|| format!("waits.{key} is not a duration such as 30s or 2m"))?;
        }
        waits.check().map(|()| waits)
    }

    fn with_rules(&self, rules: &Value) -> Result<Self, String> {
        let rules = rules.as_object().ok_or("builder.waits must be a table")?;
        if rules.is_empty() {
            return Ok(self.clone());
        }
        let mut merged = serde_json::to_value(self).expect("waits serialize");
        merged["ready_mode"] = serde_json::json!(self.ready_mode);
        for (key, value) in rules {
            let field = merged
                .get_mut(key)
                .ok_or("builder.waits has an unknown field")?;
            *field = match field {
                Value::String(_) => {
                    let seconds = value.as_u64().ok_or("builder.waits needs whole seconds")?;
                    Value::String(format!("{seconds}s"))
                }
                _ => value.clone(),
            };
        }
        let waits: Self =
            serde_json::from_value(merged).map_err(|_| "builder.waits has an invalid value")?;
        for (key, max) in [
            ("artifact_cache", u64::from(u32::MAX)),
            ("progress_per_minute", u64::from(u32::MAX)),
            ("reply_refusals", u64::from(u32::MAX)),
            ("reply_sweep_floor", u64::from(u32::MAX)),
            ("kept_bytes", (1 << 53) - 1),
        ] {
            if rules
                .get(key)
                .is_some_and(|n| n.as_u64().is_none_or(|n| n > max))
            {
                return Err(format!("builder.waits.{key} is out of range"));
            }
        }
        if rules
            .get("cap_grace")
            .is_some_and(|n| n.as_u64().is_none_or(|n| !(21..=300).contains(&n)))
        {
            return Err("builder.waits.cap_grace is out of range".into());
        }
        waits.check()?;
        Ok(waits)
    }

    fn check(&self) -> Result<(), String> {
        if self
            .ready_mode
            .keys()
            .any(|repo| !hgl_ai_kit::hub::is_repo(repo))
        {
            return Err("invalid repository in waits.ready_mode".into());
        }
        for (name, count) in [
            ("artifact_cache", self.artifact_cache),
            ("reply_refusals", self.reply_refusals),
            ("reply_sweep_floor", self.reply_sweep_floor),
        ] {
            if count == 0 {
                return Err(format!("waits.{name} must be a positive integer"));
            }
        }
        let within = |name: &str, value: Duration, least: u64, most: u64| {
            if (least..=most).contains(&value.as_secs()) {
                Ok(())
            } else {
                Err(format!("waits.{name} is not from {least}s to {most}s"))
            }
        };
        within("ready_ask", self.ready_ask, 1, 300)?;
        within("warm_wait", self.warm_wait, 0, 86400)?;
        within("reread", self.reread, 1, 3600)?;
        within("kept_retry", self.kept_retry, 1, 3600)?;
        within("owner_retry", self.owner_retry, 1, 3600)?;
        within("build_limit", self.build_limit, 0, 7 * 86400)?;
        within("fetch_main", self.fetch_main, 10, 3600)?;
        // cap gives its own command 5 s after a TERM, and the remote kill as a whole has
        // 30 s to answer.
        within("remote_grace", self.remote_grace, 6, 20)?;
        within("step_output", self.step_output, 1, 60)?;
        // cap uses its own grace once for the command and once for what that left.
        #[cfg(unix)]
        {
            let cap = 2 * crate::cap::CapSpec::DEFAULT_KILL_AFTER.as_secs();
            within("cap_grace", self.cap_grace, cap + 1, 300)?;
        }
        within("rules_retry", self.rules_retry, 1, 3600)?;
        within("result_retry", self.result_retry, 1, 3600)?;
        within("reply_kept", self.reply_kept, 1, 3600)?;
        within("look_retry", self.look_retry, 1, 3600)?;
        within("keep_limit", self.keep_limit, 1, 86400)?;
        within("keep_sweep", self.keep_sweep, 1, 86400)?;
        within("transfer_idle", self.transfer_idle, 1, 86400)?;
        within("claim_look", self.claim_look, 1, 3600)?;
        within("claim_late", self.claim_late, 60, 7 * 86400)?;
        within("author_wait", self.author_wait, 0, 7 * 86400)?;
        within("author_late", self.author_late, 60, 7 * 86400)?;
        within("left_look", self.left_look, 60, 86400)?;
        within("left_measure", self.left_measure, 60, 30 * 86400)?;
        within("artifact_copy", self.artifact_copy, 0, 600)?;
        within("artifact_retry", self.artifact_retry, 1, 60)?;
        within("fault_known", self.fault_known, 3600, 90 * 86400)?;
        within("standby_return", self.standby_return, 1, 300)?;
        within("absent_for", self.absent_for, 0, 7 * 86400)?;
        within("alive_every", self.alive_every, 1, 1800)?;
        // One sign may be late or lost.
        let two = 2 * self.alive_every.as_secs();
        within("alive_for", self.alive_for, two, MOST_ALIVE_FOR.as_secs())
    }
}

/// `30s`, `2m`, as the kit reads a duration.
mod text {
    use super::*;
    use serde::{Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(d: &Duration, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&format!("{}s", d.as_secs()))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
        let s = String::deserialize(d)?;
        settings::parse_duration(&s)
            .ok_or_else(|| D::Error::custom("not a duration such as 30s or 2m"))
    }
}

/// What the hub shows of the waits.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shown {
    pub in_force: Waits,
    /// Last valid host table, independent of live rules and their effective values.
    #[serde(default)]
    pub(crate) host_file: Option<Waits>,
    /// Why the host file's table is not in force.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
}

/// The waits in force, shared by everything that waits. Without a file, the defaults.
#[derive(Debug, Clone, Default)]
pub struct Live {
    file: Option<PathBuf>,
    shown: Arc<watch::Sender<Shown>>,
    sources: Arc<std::sync::Mutex<Sources>>,
}

#[derive(Debug)]
struct Sources {
    read_valid_file: bool,
    file_refused: Option<String>,
    rules: Value,
}

impl Default for Sources {
    fn default() -> Self {
        Self {
            read_valid_file: false,
            file_refused: None,
            rules: serde_json::json!({}),
        }
    }
}

impl Live {
    /// The waits of the host file `file`, read at once.
    pub fn of(file: PathBuf) -> Self {
        let live = Self {
            file: Some(file),
            ..Self::default()
        };
        live.reread();
        live
    }

    #[cfg(unix)]
    pub(crate) fn file(&self) -> Option<&std::path::Path> {
        self.file.as_deref()
    }

    /// Also waits that a table may not have.
    #[cfg(all(unix, test))]
    pub(crate) fn set(&self, in_force: Waits) {
        let _sources = self.sources.lock().unwrap();
        self.shown.send_modify(|shown| {
            shown.host_file = Some(in_force.clone());
            shown.in_force = in_force;
        });
    }

    pub fn get(&self) -> Waits {
        self.shown.borrow().in_force.clone()
    }

    pub fn shown(&self) -> Shown {
        self.shown.borrow().clone()
    }

    /// Recover the last valid host table if startup could not read one.
    pub fn restore(&self, last: Waits) {
        let sources = self.sources.lock().unwrap();
        if sources.read_valid_file || sources.file_refused.is_none() || last.check().is_err() {
            return;
        }
        self.shown.send_if_modified(|shown| {
            if shown.host_file.as_ref() == Some(&last) {
                return false;
            }
            if let Ok(effective) = last.with_rules(&sources.rules) {
                shown.in_force = effective;
            }
            shown.host_file = Some(last);
            true
        });
    }

    /// Commit a rules update only if the effective waits and the rest of the policy validate.
    #[cfg(unix)]
    pub(crate) fn apply_rules(
        &self,
        rules: Value,
        apply: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        let mut sources = self.sources.lock().unwrap();
        let shown = self.shown.borrow();
        let effective = shown
            .host_file
            .clone()
            .unwrap_or_default()
            .with_rules(&rules)?;
        drop(shown);
        apply()?;
        sources.rules = rules;
        self.shown.send_if_modified(|shown| {
            let changed = shown.in_force != effective || shown.refused != sources.file_refused;
            shown.in_force = effective;
            shown.refused.clone_from(&sources.file_refused);
            changed
        });
        Ok(())
    }

    /// Read the table again. A bad one is refused as a whole.
    pub fn reread(&self) {
        #[derive(Deserialize)]
        struct Table {
            #[serde(default)]
            waits: toml::Table,
        }
        let Some(file) = &self.file else { return };
        let read = settings::load_from::<Table>(file, "builder")
            // The errors' own texts quote the file.
            .map_err(|e| match e {
                settings::ConfigError::Read { source, .. } => {
                    format!("the host file cannot be read: {}", source.kind())
                }
                settings::ConfigError::Parse { .. } => "the host file is not TOML".into(),
                _ => "builder or its waits is not a table".into(),
            })
            .and_then(|table| Waits::of(&table.waits));
        let mut sources = self.sources.lock().unwrap();
        sources.read_valid_file |= read.is_ok();
        sources.file_refused = read.as_ref().err().cloned();
        self.shown.send_if_modified(|shown| {
            let mut new = shown.clone();
            match read {
                Ok(file) => {
                    match file.with_rules(&sources.rules) {
                        Ok(effective) => {
                            new.in_force = effective;
                            new.refused = None;
                        }
                        Err(why) => new.refused = Some(why),
                    }
                    new.host_file = Some(file);
                }
                Err(why) => new.refused = Some(why),
            }
            let changed = *shown != new;
            if changed {
                match &new.refused {
                    None => tracing::info!(waits = ?new.in_force, "waits changed"),
                    Some(why) => tracing::warn!(%why, in_force = ?new.in_force, "waits refused"),
                }
                *shown = new;
            }
            changed
        });
    }

    /// Its `changed` returns at the next change of the waits.
    pub fn changes(&self) -> watch::Receiver<Shown> {
        self.shown.subscribe()
    }

    /// Wait for the time that `pick` takes from the waits in force. A change counts from
    /// the start of the wait.
    pub async fn pause(&self, clock: &dyn Clock, pick: impl Fn(&Waits) -> Duration) {
        self.pause_since(clock, clock.now(), pick).await;
    }

    pub(crate) async fn pause_since(
        &self,
        clock: &dyn Clock,
        start: hgl_ai_kit::clock::Time,
        pick: impl Fn(&Waits) -> Duration,
    ) {
        let mut shown = self.shown.subscribe();
        loop {
            let wait = pick(&shown.borrow_and_update().in_force);
            tokio::select! {
                () = clock.until(start + wait) => return,
                changed = shown.changed() => changed.expect("the sender lives in self"),
            }
        }
    }
}

/// Track host-file changes without publishing the owner's waits document.
pub(crate) async fn follow_waits(clock: &dyn Clock, waits: &Live) {
    loop {
        waits.pause(clock, |w| w.reread).await;
        waits.reread();
    }
}

#[cfg(all(unix, test))]
mod tests {
    use super::*;
    use futures::FutureExt as _;
    use hgl_ai_kit::clock::ScriptedClock;

    fn file(dir: &tempfile::TempDir, waits: &str) -> PathBuf {
        let path = dir.path().join("host.toml");
        let text = format!("[builder]\nhost = 'host-a'\n{waits}");
        std::fs::write(&path, text).unwrap();
        path
    }

    /// hgl-ai#8629: the list of settings names each wait that a live rule can change.
    #[test]
    fn the_list_of_settings_has_each_live_wait() {
        let schema = include_str!("../../../contracts/rules/doc.rules.v2.schema.json");
        let schema: Value = serde_json::from_str(schema).unwrap();
        let waits = schema
            .pointer("/properties/builder/properties/waits/additionalProperties/properties")
            .and_then(Value::as_object)
            .unwrap();
        let listed: Vec<Vec<&str>> = include_str!("../settings.tsv")
            .lines()
            .map(|line| line.split('\t').collect())
            .collect();
        for key in waits.keys() {
            let name = format!("builder.waits.*.{key}");
            let row = listed.iter().find(|row| row[1] == name);
            let row = row.unwrap_or_else(|| panic!("{name} is not listed"));
            if key == "standby_return" {
                assert_eq!(row[2], "ignored", "{name}");
                assert_eq!(
                    row[3..6],
                    ["rules", "no", "retired: compatibility only"],
                    "{name}"
                );
            } else {
                assert_eq!(row[3..5], ["rules", "yes"], "{name}");
            }
        }
    }

    #[test]
    fn pack_settings_bound_the_lifetime_and_allow_zero_room() {
        let table = "keep_limit='1h'\nkeep_sweep='15s'\ntransfer_idle='3m'\nkept_bytes=0"
            .parse()
            .unwrap();
        let waits = Waits::of(&table).unwrap();
        assert_eq!(waits.keep_limit, Duration::from_secs(3600));
        assert_eq!(waits.keep_sweep, Duration::from_secs(15));
        assert_eq!(waits.transfer_idle, Duration::from_secs(180));
        assert_eq!(waits.kept_bytes, 0);
        for bad in [
            "keep_limit='25h'",
            "keep_sweep='0s'",
            "transfer_idle='0s'",
            "kept_bytes=-1",
        ] {
            assert!(Waits::of(&bad.parse().unwrap()).is_err());
        }
    }

    #[test]
    fn ready_mode_is_live_and_per_repository() {
        let dir = tempfile::tempdir().unwrap();
        let live = Live::of(file(&dir, ""));
        assert!(live.get().ready_mode.is_empty());
        for (value, mode, bad) in [
            ("merged", ReadyMode::Merged, false),
            ("other", ReadyMode::Merged, true),
            ("head", ReadyMode::Head, false),
        ] {
            file(
                &dir,
                &format!("[builder.waits.ready_mode]\ndemo = '{value}'"),
            );
            live.reread();
            assert_eq!(live.get().ready_mode["demo"], mode);
            assert!(!live.get().ready_mode.contains_key("another"));
            assert_eq!(live.shown().refused.is_some(), bad);
        }
    }

    #[test]
    fn ready_placement_is_live_and_off_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let live = Live::of(file(&dir, ""));
        assert!(!live.get().ready_placement);
        for (value, enabled, bad) in [
            ("true", true, false),
            ("'yes'", true, true),
            ("false", false, false),
        ] {
            file(&dir, &format!("[builder.waits]\nready_placement = {value}"));
            live.reread();
            assert_eq!(live.get().ready_placement, enabled);
            assert_eq!(live.shown().refused.is_some(), bad);
        }
    }

    #[test]
    fn a_bad_table_keeps_the_last_good_one() {
        let dir = tempfile::tempdir().unwrap();
        let live = Live::of(file(&dir, ""));
        assert_eq!(live.get(), Waits::default());
        assert!(live.shown().refused.is_none());
        file(
            &dir,
            "[builder.waits]\nkept_retry = '2m'\nremote_grace = '12s'\nstep_output = '8s'\n",
        );
        live.reread();
        let good = live.get();
        assert_eq!(good.kept_retry, Duration::from_secs(120));
        assert_eq!(good.remote_grace, Duration::from_secs(12));
        assert_eq!(good.step_output, Duration::from_secs(8));
        assert_eq!(good.reread, Waits::default().reread);
        for (bad, why) in [
            (
                "[builder.waits]\nkept_retry = '0s'\n",
                "waits.kept_retry is not from 1s to 3600s",
            ),
            (
                "[builder.waits]\nready_ask = '6m'\n",
                "waits.ready_ask is not from 1s to 300s",
            ),
            (
                "[builder.waits]\nwarm_wait = '25h'\n",
                "waits.warm_wait is not from 0s to 86400s",
            ),
            (
                "[builder.waits]\nfetch_main = '9s'\n",
                "waits.fetch_main is not from 10s to 3600s",
            ),
            (
                "[builder.waits]\nremote_grace = '5s'\n",
                "waits.remote_grace is not from 6s",
            ),
            (
                "[builder.waits]\nstep_output = '2m'\n",
                "waits.step_output is not from 1s to 60s",
            ),
            (
                "[builder.waits]\ncap_grace = '20s'\n",
                "waits.cap_grace is not from 21s to 300s",
            ),
            (
                "[builder.waits]\nlook_retry = '0s'\n",
                "waits.look_retry is not from 1s to 3600s",
            ),
            (
                "[builder.waits]\nclaim_look = '0s'\n",
                "waits.claim_look is not from 1s to 3600s",
            ),
            (
                "[builder.waits]\nclaim_late = '59s'\n",
                "waits.claim_late is not from 60s to 604800s",
            ),
            (
                "[builder.waits]\nartifact_copy = '11m'\n",
                "waits.artifact_copy is not from 0s to 600s",
            ),
            (
                "[builder.waits]\nartifact_retry = '0s'\n",
                "waits.artifact_retry is not from 1s to 60s",
            ),
            (
                "[builder.waits]\nfault_known = '59m'\n",
                "waits.fault_known is not from 3600s to 7776000s",
            ),
            (
                "[builder.waits]\nbuild_limit = '8d'\n",
                "waits.build_limit is not from 0s to 604800s",
            ),
            (
                "[builder.waits]\nstandby_return = '0s'\n",
                "waits.standby_return is not from 1s to 300s",
            ),
            (
                "[builder.waits]\nabsent_for = '8d'\n",
                "waits.absent_for is not from 0s to 604800s",
            ),
            (
                "[builder.waits]\nalive_every = '70s'\n",
                "waits.alive_for is not from 140s to 3600s",
            ),
            (
                "[builder.waits]\nkept_retry = 'credential'\n",
                "waits.kept_retry is not a duration such as 30s or 2m",
            ),
            (
                "[builder.waits]\nkept_retry = ['credential']\n",
                "waits.kept_retry is not a duration such as 30s or 2m",
            ),
            (
                "[builder.waits]\ncredential = '1s'\n",
                "waits has a key that is not known",
            ),
            (
                "waits = 'credential'\n",
                "builder or its waits is not a table",
            ),
            ("credential = 'x\n", "the host file is not TOML"),
            (
                "credential = 1\ncredential = 2\n",
                "the host file is not TOML",
            ),
        ] {
            file(&dir, bad);
            live.reread();
            let shown = live.shown();
            assert_eq!(shown.in_force, good, "{bad}");
            let refused = shown.refused.unwrap();
            assert!(refused.contains(why), "{refused}");
            assert!(!refused.contains("credential"), "{refused}");
        }
        file(&dir, "");
        live.reread();
        assert_eq!(live.get(), Waits::default());
        assert!(live.shown().refused.is_none());
    }

    #[test]
    fn a_restart_with_a_bad_table_takes_up_the_last_good_one() {
        let dir = tempfile::tempdir().unwrap();
        let last = Waits {
            kept_retry: Duration::from_secs(90),
            ..Default::default()
        };
        let live = Live::of(file(&dir, ""));
        live.restore(last.clone());
        assert_eq!(live.get(), Waits::default());
        let live = Live::of(file(&dir, "[builder.waits]\nreread = '0s'\n"));
        live.restore(last.clone());
        assert_eq!(live.get(), last);
        assert!(live.shown().refused.is_some());
    }

    #[test]
    fn rules_overlay_the_latest_host_file() {
        let dir = tempfile::tempdir().unwrap();
        let live = Live::of(file(&dir, "[builder.waits]\nkept_retry = '2m'\n"));
        let apply = |rules| live.apply_rules(rules, || Ok(()));
        apply(serde_json::json!({"kept_retry": 45, "ready_mode": {"demo":"merged"}})).unwrap();
        assert_eq!(live.get().kept_retry, Duration::from_secs(45));
        assert_eq!(live.get().ready_mode["demo"], ReadyMode::Merged);
        file(
            &dir,
            "[builder.waits]\nkept_retry = '3m'\nowner_retry = '4m'\n",
        );
        live.reread();
        assert_eq!(live.get().kept_retry, Duration::from_secs(45));
        assert_eq!(live.get().owner_retry, Duration::from_secs(240));
        assert!(apply(serde_json::json!({"alive_every": 61})).is_err());
        assert_eq!(live.get().kept_retry, Duration::from_secs(45));
        apply(serde_json::json!({})).unwrap();
        assert_eq!(live.get().kept_retry, Duration::from_secs(180));
        assert!(live.get().ready_mode.is_empty());
    }

    #[test]
    fn removing_rules_uses_a_host_table_that_conflicted_with_the_overlay() {
        let dir = tempfile::tempdir().unwrap();
        let live = Live::of(file(&dir, ""));
        live.apply_rules(serde_json::json!({"alive_every": 60}), || Ok(()))
            .unwrap();
        file(&dir, "[builder.waits]\nalive_for = '90s'\n");
        live.reread();
        assert_eq!(live.get().alive_for, Duration::from_secs(120));
        assert!(live.shown().refused.is_some());

        live.apply_rules(serde_json::json!({}), || Ok(())).unwrap();
        assert_eq!(live.get().alive_for, Duration::from_secs(90));
        assert!(live.shown().refused.is_none());
    }

    #[test]
    fn restoring_a_host_table_keeps_current_rule_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let live = Live::of(file(&dir, "[builder.waits]\nreread = '0s'\n"));
        live.apply_rules(serde_json::json!({"kept_retry": 45}), || Ok(()))
            .unwrap();
        live.restore(Waits {
            owner_retry: Duration::from_secs(90),
            ..Waits::default()
        });
        assert_eq!(live.get().owner_retry, Duration::from_secs(90));
        assert_eq!(live.get().kept_retry, Duration::from_secs(45));
        live.apply_rules(serde_json::json!({}), || Ok(())).unwrap();
        assert_eq!(live.get().kept_retry, Waits::default().kept_retry);
    }

    #[tokio::test(start_paused = true)]
    async fn a_change_counts_from_the_start_of_a_wait() {
        let dir = tempfile::tempdir().unwrap();
        let clock = ScriptedClock::at_epoch();
        let live = Live::of(file(&dir, "[builder.waits]\nkept_retry = '1h'\n"));
        let mut wait = std::pin::pin!(live.pause(&clock, |w| w.kept_retry));
        assert!(wait.as_mut().now_or_never().is_none());
        clock.advance(chrono::Duration::seconds(40));
        assert!(wait.as_mut().now_or_never().is_none());
        file(&dir, "[builder.waits]\nkept_retry = '50s'\n");
        live.reread();
        assert!(wait.as_mut().now_or_never().is_none());
        clock.advance(chrono::Duration::seconds(10));
        wait.await;
    }
}
