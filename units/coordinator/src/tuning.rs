//! Host figures and the operating overlay from the rules document. A bad
//! host value keeps the last good value of its key. A bad rules section
//! keeps the last usable overlay. Health shows the effective values.
use crate::{LandingSettings, Settings};
use hgl_ai_kit::{
    Check, Hub, command,
    settings::{self, ConfigError},
};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::BTreeMap,
    io::ErrorKind,
    ops::RangeInclusive,
    path::PathBuf,
    sync::{Mutex, PoisonError},
};

const FIX: &str = "correct [coordinator.tuning] in the host file";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tuning {
    /// EVT places asked for at once while history is read.
    pub history_reads: usize,
    /// Stage assignments the judge tries on one path before it gives up.
    pub review_search_limit: usize,
    /// Bytes of one finding's evidence kept for a later round's note.
    pub round_evidence_bytes: usize,
    /// Bytes of an escalation's reason in its decision and note, and of the
    /// reason a pin update's send-back waits for.
    pub escalation_bytes: usize,
    /// Author correction rounds allowed per read or sign-off on a pull request.
    pub contract_rounds: usize,
    /// Bytes of a seat, model or other value, or a list of them, in the
    /// judge's text.
    pub review_value_bytes: usize,
    /// Bytes of one reason in the judge's text.
    pub review_reason_bytes: usize,
    /// Bytes of an id quoted from review rows that are refused.
    pub policy_id_bytes: usize,
    /// Bytes of the decoder's error for review rows it cannot read.
    pub policy_error_bytes: usize,
    /// Bytes of one review's evidence, or of its limitations, in a
    /// send-back's note, and of the author's text in a review's.
    pub sendback_evidence_bytes: usize,
    /// Bytes of a whole send-back text, as its note encodes it.
    pub sendback_note_bytes: usize,
    /// Bytes kept of the text that comes with a lander's answer, and of a
    /// line or a path in the forge's refusal of a Ready.
    pub lander_text_bytes: usize,
    /// Seconds that one land request waits for the lander's reply.
    pub land_ask_seconds: usize,
    /// Seconds until a land request that waits for the lander is tried again.
    pub land_retry_seconds: usize,
    /// Seconds for which the lander can take a land request that was sent.
    pub land_valid_seconds: usize,
    /// How often one operator's step is tried before it is answered.
    pub step_tries: usize,
    /// Seconds until an operator's step that is still open is tried again.
    pub step_retry_seconds: usize,
    /// Bytes of an operator's reason in the note and the decision of a step.
    pub step_reason_bytes: usize,
    /// How often work that was not run is asked for again.
    pub not_run_tries: usize,
    /// How often in a row a worker's failed turn is run again.
    pub failed_turn_tries: usize,
    /// Consecutive failing turns before the operator is told.
    pub seat_failure_threshold: usize,
    /// Seconds before a failed triage pass is tried once more.
    pub triage_retry_seconds: usize,
    /// Paths of one task in hand that a request for more work names, at most.
    pub refill_files: usize,
    /// Seconds between retries of failed watches and between looks at the accounts' state.
    pub accounts_look_seconds: usize,
    /// Seconds that an implementor's note may still wait for its account. Where the
    /// stated end is further off, the worker goes to another account.
    pub account_wait_seconds: usize,
    /// 1 if the forge adaptor states that a head does not merge only once the
    /// forge has checked it. Such a statement then sends work back by itself.
    pub forge_conflicts: usize,
    /// Seconds for which a statement of a reviewer's seat stands for each
    /// repeat of it. The next one after that routes the task again.
    pub seat_repeat_s: usize,
    /// Documents asked for at once.
    pub document_reads: usize,
    /// Seconds before work that was not run is first asked for again, where
    /// the rules name no wait.
    pub not_run_wait_seconds: usize,
    /// Seconds from a worker stop escalation to its one reminder.
    pub worker_stop_reminder_seconds: usize,
    /// Seconds that the command `override` waits for its answer, without
    /// `--wait`.
    pub override_request_seconds: usize,
    /// Seconds that the command `again` waits for its answer. In a turn the
    /// bridge sets the request's own deadline, and this ends only the command.
    pub again_request_seconds: usize,
    /// Relative shares for ready builds eligible to run on either OS.
    pub ready_linux_weight: usize,
    pub ready_macos_weight: usize,
    /// setting: 300 | file | rules: fallback for coordinator.wait_look_seconds
    /// Seconds before a retry wait record wakes its task for another look.
    pub wait_look_seconds: usize,
}

/// The part of the unit's table that a command needs. The host file of an
/// operator can have no such table.
#[derive(serde::Deserialize)]
struct Own {
    tuning: Option<toml::Value>,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            history_reads: 64,
            review_search_limit: 100_000,
            round_evidence_bytes: 1200,
            escalation_bytes: 1024,
            contract_rounds: 4,
            review_value_bytes: 128,
            review_reason_bytes: 256,
            policy_id_bytes: 80,
            policy_error_bytes: 512,
            sendback_evidence_bytes: 16_384,
            sendback_note_bytes: 262_144,
            lander_text_bytes: 1024,
            land_ask_seconds: 30,
            land_retry_seconds: 300,
            land_valid_seconds: 1_209_600,
            step_tries: 3,
            step_retry_seconds: 300,
            step_reason_bytes: 4096,
            not_run_tries: 3,
            failed_turn_tries: 3,
            seat_failure_threshold: 3,
            triage_retry_seconds: 600,
            refill_files: 200,
            accounts_look_seconds: 5,
            account_wait_seconds: 1800,
            forge_conflicts: 0,
            seat_repeat_s: 300,
            document_reads: 64,
            not_run_wait_seconds: 60,
            worker_stop_reminder_seconds: 86_400,
            override_request_seconds: 300,
            again_request_seconds: 70,
            ready_linux_weight: 1,
            ready_macos_weight: 1,
            wait_look_seconds: 300,
        }
    }
}

struct Key {
    name: &'static str,
    range: RangeInclusive<usize>,
    slot: fn(&mut Tuning) -> &mut usize,
}

const KEYS: [Key; 35] = [
    Key {
        name: "history_reads",
        range: 1..=1024,
        slot: |t| &mut t.history_reads,
    },
    Key {
        name: "review_search_limit",
        range: 1..=10_000_000,
        slot: |t| &mut t.review_search_limit,
    },
    Key {
        name: "round_evidence_bytes",
        // note.review.v2 refuses a longer finding text.
        range: 64..=1200,
        slot: |t| &mut t.round_evidence_bytes,
    },
    Key {
        name: "escalation_bytes",
        range: 64..=16_384,
        slot: |t| &mut t.escalation_bytes,
    },
    Key {
        name: "contract_rounds",
        range: 0..=1024,
        slot: |t| &mut t.contract_rounds,
    },
    Key {
        name: "review_value_bytes",
        range: 16..=16_384,
        slot: |t| &mut t.review_value_bytes,
    },
    Key {
        name: "review_reason_bytes",
        range: 16..=16_384,
        slot: |t| &mut t.review_reason_bytes,
    },
    Key {
        name: "policy_id_bytes",
        range: 16..=16_384,
        slot: |t| &mut t.policy_id_bytes,
    },
    Key {
        name: "policy_error_bytes",
        range: 16..=16_384,
        slot: |t| &mut t.policy_error_bytes,
    },
    Key {
        name: "sendback_evidence_bytes",
        range: 64..=65_536,
        slot: |t| &mut t.sendback_evidence_bytes,
    },
    Key {
        name: "sendback_note_bytes",
        // The hub takes a message of 1048576 bytes with its envelope.
        range: 4096..=1_000_000,
        slot: |t| &mut t.sendback_note_bytes,
    },
    Key {
        name: "lander_text_bytes",
        range: 64..=16_384,
        slot: |t| &mut t.lander_text_bytes,
    },
    Key {
        name: "land_ask_seconds",
        range: 1..=3600,
        slot: |t| &mut t.land_ask_seconds,
    },
    Key {
        name: "land_retry_seconds",
        range: 1..=86_400,
        slot: |t| &mut t.land_retry_seconds,
    },
    Key {
        name: "land_valid_seconds",
        // Longer than the day in which the hub takes an id sent again for a
        // repeat: a retry is then either a repeat of an ask that is still
        // good or a good one itself (#3310).
        range: 86_401..=31_536_000,
        slot: |t| &mut t.land_valid_seconds,
    },
    Key {
        name: "step_tries",
        range: 1..=100,
        slot: |t| &mut t.step_tries,
    },
    Key {
        name: "step_retry_seconds",
        range: 1..=86_400,
        slot: |t| &mut t.step_retry_seconds,
    },
    Key {
        name: "step_reason_bytes",
        range: 64..=65_536,
        slot: |t| &mut t.step_reason_bytes,
    },
    Key {
        name: "not_run_tries",
        range: 0..=20,
        slot: |t| &mut t.not_run_tries,
    },
    Key {
        name: "failed_turn_tries",
        range: 0..=20,
        slot: |t| &mut t.failed_turn_tries,
    },
    Key {
        name: "accounts_look_seconds",
        range: 1..=3600,
        slot: |t| &mut t.accounts_look_seconds,
    },
    Key {
        name: "forge_conflicts",
        range: 0..=1,
        slot: |t| &mut t.forge_conflicts,
    },
    Key {
        name: "seat_repeat_s",
        // 0 routes each repeat.
        range: 0..=86_400,
        slot: |t| &mut t.seat_repeat_s,
    },
    Key {
        name: "document_reads",
        range: 1..=1024,
        slot: |t| &mut t.document_reads,
    },
    Key {
        name: "not_run_wait_seconds",
        range: 1..=86_400,
        slot: |t| &mut t.not_run_wait_seconds,
    },
    Key {
        name: "worker_stop_reminder_seconds",
        range: 1..=86_400,
        slot: |t| &mut t.worker_stop_reminder_seconds,
    },
    Key {
        name: "override_request_seconds",
        range: 1..=86_400,
        slot: |t| &mut t.override_request_seconds,
    },
    Key {
        name: "again_request_seconds",
        range: 1..=3600,
        slot: |t| &mut t.again_request_seconds,
    },
    Key {
        name: "ready_linux_weight",
        range: 1..=1000,
        slot: |t| &mut t.ready_linux_weight,
    },
    Key {
        name: "ready_macos_weight",
        range: 1..=1000,
        slot: |t| &mut t.ready_macos_weight,
    },
    Key {
        name: "seat_failure_threshold",
        range: 1..=10_000,
        slot: |t| &mut t.seat_failure_threshold,
    },
    Key {
        name: "triage_retry_seconds",
        range: 1..=86_400,
        slot: |t| &mut t.triage_retry_seconds,
    },
    Key {
        name: "refill_files",
        range: 0..=10_000,
        slot: |t| &mut t.refill_files,
    },
    Key {
        name: "account_wait_seconds",
        // The longest window of an account is a week.
        range: 60..=604_800,
        slot: |t| &mut t.account_wait_seconds,
    },
    Key {
        name: "wait_look_seconds",
        range: 1..=86_400,
        slot: |t| &mut t.wait_look_seconds,
    },
];

impl Tuning {
    /// The figures of a command that ends, and what its host file asks for in
    /// vain. A turn can have no host file: then the defaults.
    pub fn of_command(ctx: &command::Ctx) -> (Self, Vec<String>) {
        let Ok(path) = ctx.host_file() else {
            return (Self::default(), Vec::new());
        };
        match settings::load_from::<Own>(&path, "coordinator") {
            Ok(own) => Self::from_table(own.tuning.as_ref()),
            Err(ConfigError::Read { source, .. }) if source.kind() == ErrorKind::NotFound => {
                (Self::default(), Vec::new())
            }
            Err(ConfigError::Read { source, .. }) => {
                let why = format!("the host file cannot be read ({})", source.kind());
                (Self::default(), vec![why])
            }
            // The parser's error can quote the file, so it is not shown.
            Err(_) => {
                let why = "the host file does not hold valid coordinator settings".into();
                (Self::default(), vec![why])
            }
        }
    }

    /// These figures with the rules over them, as in the service. Rules that
    /// cannot be used change nothing, and standard error says why.
    pub(crate) async fn for_command(self, hub: &dyn Hub) -> Self {
        match Overrides::load(hub).await {
            Ok(rules) => rules.over(self),
            Err(why) => {
                eprintln!(
                    "coordinator: {why}; the host file's figures are in force for this command"
                );
                self
            }
        }
    }

    /// Validate a parsed `[coordinator.tuning]` table with the same rules as
    /// [`Self::of_command`], without re-reading the host file.
    pub(crate) fn from_table(table: Option<&toml::Value>) -> (Self, Vec<String>) {
        let mut tuning = Self::default();
        let bad = tuning.apply(table);
        (tuning, bad)
    }

    /// The same figures, with the text a review quotes left whole.
    pub(crate) fn uncut(self) -> Self {
        Self {
            review_value_bytes: usize::MAX,
            review_reason_bytes: usize::MAX,
            policy_id_bytes: usize::MAX,
            policy_error_bytes: usize::MAX,
            ..self
        }
    }

    /// Take each good value of the table, and the default of each key it
    /// leaves out. Gives what is wrong with the rest, which stay as they are.
    fn apply(&mut self, table: Option<&toml::Value>) -> Vec<String> {
        let empty = toml::Table::new();
        let table = match table {
            None => &empty,
            Some(toml::Value::Table(t)) => t,
            Some(_) => return vec!["tuning is not a table".into()],
        };
        let mut bad = Vec::new();
        for Key { name, range, slot } in &KEYS {
            let given = match table.get(*name) {
                None => {
                    *slot(self) = *slot(&mut Self::default());
                    continue;
                }
                Some(toml::Value::Integer(n)) => {
                    if let Some(n) = usize::try_from(*n).ok().filter(|n| range.contains(n)) {
                        *slot(self) = n;
                        continue;
                    }
                    n.to_string()
                }
                Some(other) => format!("a {}", other.type_str()),
            };
            bad.push(format!(
                "{name} is {given}, not an integer from {} to {}",
                range.start(),
                range.end()
            ));
        }
        for name in table.keys() {
            if !KEYS.iter().any(|k| k.name == name) {
                bad.push(format!("unknown key {}", crate::redact::line(name)));
            }
        }
        bad
    }

    fn shown(mut self) -> String {
        let mut default = Self::default();
        KEYS.iter()
            .map(|k| {
                let (now, default) = (*(k.slot)(&mut self), *(k.slot)(&mut default));
                format!("{} {now} (default {default})", k.name)
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The `tuning` health check for the values in force and any rejected keys.
    pub(crate) fn check(self, bad: &[String]) -> Check {
        let shown = self.shown();
        if bad.is_empty() {
            Check::ok("tuning", shown)
        } else {
            let bad = bad.join("; ");
            Check::warn("tuning", format!("{bad}; in force: {shown}"), FIX)
        }
    }
}

/// The values in force. Without a file, the defaults.
#[derive(Default)]
pub struct Live {
    path: Option<PathBuf>,
    state: Mutex<InForce>,
    rules_read: tokio::sync::Mutex<()>,
}

#[derive(Default)]
struct InForce {
    follow: BTreeMap<String, crate::Follow>,
    rules: Overrides,
    rules_error: Option<&'static str>,
    /// Whether usable rules were read since the start.
    rules_used: bool,
    tuning: Tuning,
    bad: Vec<String>,
    /// The last that could be read whole.
    landing: Option<LandingSettings>,
    landing_unread: bool,
}

/// The optional operating fields of the existing rules record.
#[derive(Default)]
struct Overrides {
    tuning: BTreeMap<&'static str, usize>,
    bind_seconds: Option<u32>,
    follow: BTreeMap<String, FollowOverride>,
}

#[derive(Deserialize)]
struct FollowOverride {
    enabled: Option<bool>,
    interval_seconds: Option<u32>,
}

impl Overrides {
    fn read(value: Option<&Value>) -> Result<Self, &'static str> {
        let Some(value) = value else {
            return Ok(Self::default());
        };
        const INVALID: &str = "invalid coordinator operating settings";
        if !crate::schema::accepts_at("doc.rules.v2", "#/properties/coordinator", value) {
            return Err(INVALID);
        }

        let mut tuning = BTreeMap::new();
        for Key { name, range, .. } in &KEYS {
            // Not-run overrides already use stall_limits. Contract rounds
            // have no live rules key.
            if matches!(
                *name,
                "contract_rounds" | "not_run_tries" | "not_run_wait_seconds"
            ) {
                continue;
            }
            if let Some(value) = value.get(*name) {
                let number = value
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .filter(|n| range.contains(n))
                    .ok_or(INVALID)?;
                tuning.insert(*name, number);
            }
        }

        let follow: BTreeMap<String, FollowOverride> = match value.get("follow") {
            Some(value) => serde_json::from_value(value.clone()).map_err(|_| INVALID)?,
            None => BTreeMap::new(),
        };
        if follow.keys().any(|repo| !hgl_ai_kit::hub::is_repo(repo)) {
            return Err("invalid repository key in coordinator follow settings");
        }
        let bind_seconds = match value.get("bind_seconds") {
            Some(value) => Some(serde_json::from_value(value.clone()).map_err(|_| INVALID)?),
            None => None,
        };
        Ok(Self {
            tuning,
            bind_seconds,
            follow,
        })
    }

    async fn load(hub: &dyn Hub) -> Result<Self, &'static str> {
        match hub.doc_get(crate::dispatch::RULES).await {
            Ok(Some(doc)) if !doc.value.is_object() => Err("invalid rules document"),
            Ok(doc) => Self::read(doc.as_ref().and_then(|doc| doc.value.get("coordinator"))),
            Err(_) => Err("could not read the rules document"),
        }
    }

    fn over(&self, mut tuning: Tuning) -> Tuning {
        for Key { name, slot, .. } in &KEYS {
            if let Some(value) = self.tuning.get(name) {
                *slot(&mut tuning) = *value;
            }
        }
        tuning
    }
}

impl InForce {
    fn effective_tuning(&self) -> Tuning {
        self.rules.over(self.tuning)
    }

    fn effective_follow(&self) -> BTreeMap<String, crate::Follow> {
        let mut follow = self.follow.clone();
        for (repo, over) in &self.rules.follow {
            let setting = follow.entry(repo.clone()).or_default();
            setting.enabled = over.enabled.unwrap_or(setting.enabled);
            setting.interval_seconds = over.interval_seconds.unwrap_or(setting.interval_seconds);
        }
        follow
    }
}

impl Live {
    pub fn at(path: PathBuf) -> Self {
        let live = Self {
            path: Some(path),
            ..Self::default()
        };
        live.refresh();
        live
    }

    fn state(&self) -> std::sync::MutexGuard<'_, InForce> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn follow(&self) -> BTreeMap<String, crate::Follow> {
        self.state().effective_follow()
    }

    pub fn get(&self) -> Tuning {
        self.state().effective_tuning()
    }

    /// The landing settings in force. None: they were never read here.
    pub(crate) fn landing(&self) -> Option<LandingSettings> {
        self.state().landing.clone()
    }

    /// Whether the landing file could not be read at the last look.
    pub(crate) fn landing_unread(&self) -> bool {
        self.state().landing_unread
    }

    /// Read both files again. One that cannot be read or parsed changes nothing.
    /// A landing file cut between two rows can still parse. The owner's command
    /// puts a new one in place whole, and the lander relies on that too.
    pub fn refresh(&self) {
        let Some(path) = &self.path else { return };
        // Held over the reading, so that no older one is kept over a newer one.
        let mut state = self.state();
        let read = settings::load_from::<Settings>(path, "coordinator");
        let landing = read.as_ref().ok().map(|s| {
            let text = std::fs::read_to_string(&s.landing).ok()?;
            toml::from_str::<LandingSettings>(&text).ok()
        });
        if let Some(landing) = landing {
            state.landing_unread = landing.is_none();
            if landing.is_some() {
                state.landing = landing;
            }
        }
        state.bad = match read {
            Ok(s) => {
                state.follow = s.follow;
                state.tuning.apply(s.tuning.as_ref())
            }
            // The parser's error can quote the file, so it is not shown.
            Err(_) => vec!["the host file does not hold valid coordinator settings".into()],
        };
    }

    /// Refresh file defaults and the overlay from the rules document. A failed
    /// read or invalid section leaves the last usable overlay in force.
    /// Other callers use that overlay while a lookup is in flight.
    pub(crate) async fn refresh_from(&self, hub: &dyn Hub) {
        self.refresh();
        let Ok(_read) = self.rules_read.try_lock() else {
            return;
        };
        self.read_rules(hub).await;
    }

    /// A rules notification must read after any lookup already in flight.
    pub(crate) async fn rules_changed(&self, hub: &dyn Hub) {
        self.refresh();
        let _read = self.rules_read.lock().await;
        self.read_rules(hub).await;
    }

    /// For how long a seat's statement stands for its repeats. The overlay in
    /// memory tells, and the rules are read only until usable ones were since the start.
    /// Without them no repeat is skipped: they can set a shorter time.
    pub(crate) async fn seat_repeat(&self, hub: &dyn Hub) -> usize {
        let used = self.state().rules_used;
        if used {
            self.refresh();
        } else {
            // This waits for a lookup in flight, such as the first health check's.
            self.rules_changed(hub).await;
        }
        let state = self.state();
        if state.rules_used {
            state.effective_tuning().seat_repeat_s
        } else {
            0
        }
    }

    async fn read_rules(&self, hub: &dyn Hub) {
        let read = Overrides::load(hub).await;
        let mut state = self.state();
        state.rules_error = match read {
            Ok(rules) => {
                state.rules = rules;
                state.rules_used = true;
                None
            }
            Err(error) => Some(error),
        };
    }

    pub(crate) fn bind_seconds(&self, local: u32) -> u32 {
        self.state().rules.bind_seconds.unwrap_or(local)
    }

    pub(crate) fn check_rules(&self, local_bind_seconds: u32) -> Check {
        let state = self.state();
        let bind = state.rules.bind_seconds.unwrap_or(local_bind_seconds);
        let follow = state
            .effective_follow()
            .into_iter()
            .map(|(repo, follow)| {
                format!(
                    "{} enabled {} interval_seconds {}",
                    crate::redact::line(&repo),
                    follow.enabled,
                    follow.interval_seconds
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        let follow = if follow.is_empty() {
            "no repositories"
        } else {
            &follow
        };
        let detail = format!("bind_seconds {bind}, follow {follow}");
        match state.rules_error {
            Some(error) => Check::warn(
                "operating-rules",
                format!("{error}; last usable settings in force: {detail}"),
                "check the coordinator section of doc.rules.rules",
            ),
            None => Check::ok("operating-rules", detail),
        }
    }

    /// The values in force, and what the file asks for in vain.
    pub fn check(&self) -> Check {
        self.refresh();
        let state = self.state();
        state.effective_tuning().check(&state.bad)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn concurrent_refresh_uses_the_overlay_until_the_read_finishes() {
        use futures::FutureExt;
        use hgl_ai_kit::hub::memory::MemoryHub;
        use serde_json::json;

        let (bus, _) = MemoryHub::scripted();
        let key = crate::dispatch::RULES;
        let writer = bus.connect("rules");
        writer
            .doc_create(key, json!({"coordinator": {"document_reads": 8}}))
            .await
            .unwrap();
        let reader = bus.connect("coordinator");
        let live = Live::default();
        live.refresh_from(&reader).await;

        let pending = live.rules_read.lock().await;
        assert_eq!(live.refresh_from(&reader).now_or_never(), Some(()));
        assert_eq!(live.get().document_reads, 8);
        drop(pending);

        let old = writer.doc_get(key).await.unwrap().unwrap();
        writer
            .doc_update(
                key,
                json!({"coordinator": {"document_reads": 4}}),
                old.revision,
            )
            .await
            .unwrap();
        live.rules_changed(&reader).await;
        assert_eq!(live.get().document_reads, 4);
    }

    #[tokio::test]
    async fn a_command_waits_as_long_as_the_rules_say() {
        use hgl_ai_kit::hub::memory::MemoryHub;
        use serde_json::json;

        let (bus, _) = MemoryHub::scripted();
        let hub = bus.connect("operator");
        let file = Tuning {
            override_request_seconds: 40,
            ..Tuning::default()
        };
        assert_eq!(file.for_command(&hub).await, file);
        let key = crate::dispatch::RULES;
        let rules = bus.connect("rules");
        let at = rules
            .doc_create(key, json!({"coordinator": {"again_request_seconds": 600}}))
            .await
            .unwrap();
        let live = Tuning {
            again_request_seconds: 600,
            ..file
        };
        assert_eq!(file.for_command(&hub).await, live);
        let bad = json!({"coordinator": {"again_request_seconds": 0}});
        rules.doc_update(key, bad, at).await.unwrap();
        assert_eq!(file.for_command(&hub).await, file);
    }

    fn table(text: &str) -> toml::Value {
        toml::Value::Table(toml::from_str(text).unwrap())
    }

    #[test]
    fn each_key_is_taken_alone_and_a_bad_value_keeps_the_last_good_one() {
        let mut t = Tuning::default();
        let good = "history_reads = 8\nreview_search_limit = 500000\n\
                    round_evidence_bytes = 400\nescalation_bytes = 2048\n\
                    review_value_bytes = 300\nreview_reason_bytes = 700\n\
                    policy_id_bytes = 90\npolicy_error_bytes = 600\n\
                    sendback_evidence_bytes = 4096\nsendback_note_bytes = 5000\n\
                    lander_text_bytes = 200\nland_ask_seconds = 45\n\
                    land_retry_seconds = 90\nland_valid_seconds = 172800\n\
                    step_tries = 5\nstep_retry_seconds = 70\nstep_reason_bytes = 500\n\
                    not_run_tries = 1\nfailed_turn_tries = 2\n\
                    accounts_look_seconds = 9\nforge_conflicts = 1\n\
                    seat_repeat_s = 60\ndocument_reads = 16\n\
                    not_run_wait_seconds = 20\nworker_stop_reminder_seconds = 3600\n\
                    override_request_seconds = 40\n\
                    again_request_seconds = 50\n\
                    ready_linux_weight = 3\nready_macos_weight = 2\n\
                    account_wait_seconds = 900\nwait_look_seconds = 120";
        assert!(t.apply(Some(&table(good))).is_empty());
        let first = Tuning {
            history_reads: 8,
            review_search_limit: 500_000,
            round_evidence_bytes: 400,
            escalation_bytes: 2048,
            contract_rounds: 4,
            review_value_bytes: 300,
            review_reason_bytes: 700,
            policy_id_bytes: 90,
            policy_error_bytes: 600,
            sendback_evidence_bytes: 4096,
            sendback_note_bytes: 5000,
            lander_text_bytes: 200,
            land_ask_seconds: 45,
            land_retry_seconds: 90,
            land_valid_seconds: 172_800,
            step_tries: 5,
            step_retry_seconds: 70,
            step_reason_bytes: 500,
            not_run_tries: 1,
            failed_turn_tries: 2,
            seat_failure_threshold: 3,
            triage_retry_seconds: 600,
            refill_files: 200,
            accounts_look_seconds: 9,
            account_wait_seconds: 900,
            forge_conflicts: 1,
            seat_repeat_s: 60,
            document_reads: 16,
            not_run_wait_seconds: 20,
            worker_stop_reminder_seconds: 3600,
            override_request_seconds: 40,
            again_request_seconds: 50,
            ready_linux_weight: 3,
            ready_macos_weight: 2,
            wait_look_seconds: 120,
        };
        assert_eq!(t, first);

        // Good keys beside bad ones still apply.
        let mixed = "history_reads = 0\nreview_search_limit = -1\n\
                     round_evidence_bytes = 1201\nescalation_bytes = 512\n\
                     review_value_bytes = 15\nreview_reason_bytes = 16385\n\
                     policy_id_bytes = 0\npolicy_error_bytes = 1.5\n\
                     sendback_evidence_bytes = 65537\nsendback_note_bytes = 1000001\n\
                     lander_text_bytes = 63\nland_ask_seconds = 0\n\
                     land_retry_seconds = 86401\nland_valid_seconds = 86400\n\
                     step_tries = 0\nstep_retry_seconds = 0\nstep_reason_bytes = 63\n\
                     not_run_tries = 21\nfailed_turn_tries = 21\n\
                     accounts_look_seconds = 0\nforge_conflicts = 2\n\
                     seat_repeat_s = 86401\ndocument_reads = 0\n\
                     not_run_wait_seconds = 0\nworker_stop_reminder_seconds = 0\n\
                     override_request_seconds = 0\n\
                     again_request_seconds = 3601\n\
                     ready_linux_weight = 0\nready_macos_weight = 4\n\
                     account_wait_seconds = 59\nwait_look_seconds = 0\nother = 1";
        let bad = t.apply(Some(&table(mixed)));
        assert_eq!(
            t,
            Tuning {
                escalation_bytes: 512,
                ready_macos_weight: 4,
                ..first
            }
        );
        assert_eq!(
            bad,
            [
                "history_reads is 0, not an integer from 1 to 1024",
                "review_search_limit is -1, not an integer from 1 to 10000000",
                "round_evidence_bytes is 1201, not an integer from 64 to 1200",
                "review_value_bytes is 15, not an integer from 16 to 16384",
                "review_reason_bytes is 16385, not an integer from 16 to 16384",
                "policy_id_bytes is 0, not an integer from 16 to 16384",
                "policy_error_bytes is a float, not an integer from 16 to 16384",
                "sendback_evidence_bytes is 65537, not an integer from 64 to 65536",
                "sendback_note_bytes is 1000001, not an integer from 4096 to 1000000",
                "lander_text_bytes is 63, not an integer from 64 to 16384",
                "land_ask_seconds is 0, not an integer from 1 to 3600",
                "land_retry_seconds is 86401, not an integer from 1 to 86400",
                "land_valid_seconds is 86400, not an integer from 86401 to 31536000",
                "step_tries is 0, not an integer from 1 to 100",
                "step_retry_seconds is 0, not an integer from 1 to 86400",
                "step_reason_bytes is 63, not an integer from 64 to 65536",
                "not_run_tries is 21, not an integer from 0 to 20",
                "failed_turn_tries is 21, not an integer from 0 to 20",
                "accounts_look_seconds is 0, not an integer from 1 to 3600",
                "forge_conflicts is 2, not an integer from 0 to 1",
                "seat_repeat_s is 86401, not an integer from 0 to 86400",
                "document_reads is 0, not an integer from 1 to 1024",
                "not_run_wait_seconds is 0, not an integer from 1 to 86400",
                "worker_stop_reminder_seconds is 0, not an integer from 1 to 86400",
                "override_request_seconds is 0, not an integer from 1 to 86400",
                "again_request_seconds is 3601, not an integer from 1 to 3600",
                "ready_linux_weight is 0, not an integer from 1 to 1000",
                "account_wait_seconds is 59, not an integer from 60 to 604800",
                "wait_look_seconds is 0, not an integer from 1 to 86400",
                "unknown key other",
            ]
        );
        for value in ["\"9\"", "9.0", "true", "[9]"] {
            let bad = t.apply(Some(&table(&format!("history_reads = {value}"))));
            assert_eq!((t.history_reads, bad.len()), (8, 1), "{value}");
        }
        let before = t;
        assert_eq!(t.apply(Some(&toml::Value::Integer(3))).len(), 1);
        assert_eq!(t, before);

        // A key taken out of the file, or the whole table, is the default.
        assert!(t.apply(None).is_empty());
        assert_eq!(t, Tuning::default());
    }

    #[test]
    fn a_command_takes_the_figures_of_a_host_file_or_the_defaults() {
        let name = format!("coordinator-{}-command.toml", std::process::id());
        let path = std::env::temp_dir().join(name);
        let ctx = command::Ctx {
            host_file: Some(path.clone()),
            ..Default::default()
        };
        let _ = std::fs::remove_file(&path);
        assert_eq!(Tuning::of_command(&ctx), (Tuning::default(), Vec::new()));

        // An operator's file has no table of this unit, or a part of one.
        for (text, wait, bad) in [
            ("[hub]\n", 300, 0),
            ("[coordinator.tuning]\noverride_request_seconds = 7\n", 7, 0),
            (
                "[coordinator.tuning]\noverride_request_seconds = 0\n",
                300,
                1,
            ),
            ("[coord", 300, 1),
        ] {
            std::fs::write(&path, text).unwrap();
            let (tuning, found) = Tuning::of_command(&ctx);
            assert_eq!(
                (tuning.override_request_seconds, found.len()),
                (wait, bad),
                "{text}"
            );
        }
        std::fs::remove_file(&path).unwrap();

        // A file that is there and cannot be read is no missing one.
        let ctx = command::Ctx {
            host_file: Some(std::env::temp_dir()),
            ..Default::default()
        };
        let (tuning, found) = Tuning::of_command(&ctx);
        assert_eq!((tuning, found.len()), (Tuning::default(), 1));
        assert!(found[0].contains("cannot be read"), "{}", found[0]);
    }

    #[test]
    fn a_land_request_outlasts_the_hubs_window_for_repeats() {
        let window = hgl_ai_kit::testing::layout::DUPLICATE_WINDOW.as_secs() as usize;
        let valid = KEYS.iter().find(|k| k.name == "land_valid_seconds");
        assert_eq!(*valid.unwrap().range.start(), window + 1);
    }

    #[test]
    fn the_ends_of_each_range_and_the_defaults_are_accepted() {
        for k in &KEYS {
            for n in [*k.range.start(), *k.range.end()] {
                let mut t = Tuning::default();
                assert!(
                    t.apply(Some(&table(&format!("{} = {n}", k.name))))
                        .is_empty()
                );
                assert_eq!(*(k.slot)(&mut t), n);
            }
            assert!(k.range.contains((k.slot)(&mut Tuning::default())));
        }
    }
}
