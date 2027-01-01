//! Host settings with live operating overrides from the owner section of the rules.

use std::{
    ops::RangeInclusive,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, PoisonError},
};

use hgl_ai_kit::{Check, Hub, hub::nats::MAX_MESSAGE_BYTES, settings};
use serde_json::Value as Json;
use toml::{Table, Value};

use crate::{
    find::Bounds,
    model::Limits,
    store::{ENVELOPE_ROOM, RULES},
};

/// The console's address, for the link to a thread in a task that the deputy files.
const CONSOLE: &str = "console_url";
/// The forge's address, with the owner of its repositories, for the links to issues.
const FORGE: &str = "forge_url";
const FIX: &str = "correct [owner] in the host file, no restart is needed";

/// `[owner.tuning]`, each figure with a default and a range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tuning {
    /// The newest messages that a thread's record keeps.
    pub messages_kept: u32,
    /// The decisions, and the changes, that a thread's record keeps: those written last.
    pub decisions_kept: u32,
    pub changes_kept: u32,
    /// The proposals that a thread's record keeps, and the most that can be open in it.
    pub proposals_kept: u32,
    /// KiB of one text in a record: a message, the context, the question. A release question's
    /// context uses `record_kib` instead.
    pub text_kib: u32,
    /// KiB of a whole record.
    pub record_kib: u32,
    /// KiB of the question, and of the chosen option, that a note quotes.
    pub quote_kib: u32,
    /// Seconds for which a command waits for the unit's answer.
    pub answer_wait_seconds: u32,
    /// KiB of the terminal's words that the operator's machine keeps while they are not
    /// recorded.
    pub waiting_kib: u32,
    /// The rows of one answer to a search, where it names no number, and at most.
    pub find_rows: u32,
    /// The hits of one thread in it.
    pub find_hits: u32,
    /// Characters of a hit's sentence on each side of it.
    pub find_side_chars: u32,
    /// The messages on each side of a place in a thread, as `find_rows`.
    pub find_messages: u32,
    /// Milliseconds of a search from which the health check warns.
    pub find_slow_ms: u32,
    /// The lines of `hgl-ai thread since` at most.
    pub since_lines: u32,
    /// Seconds until the lines of the day are followed again, where the hub ended that, and until the
    /// first read of the threads goes on, where the hub gave no answer.
    pub days_again_seconds: u32,
    /// Seconds for which the unit waits for the reply to an act's request, and until it asks
    /// again.
    pub act_wait_seconds: u32,
    /// Seconds for which a touch of the passkey counts, for a change of `powers`.
    pub touch_seconds: u32,
    /// The last cards of an act that are counted, and that are enough where all were taken.
    pub acts_cards: u32,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            messages_kept: 50,
            decisions_kept: 50,
            changes_kept: 50,
            proposals_kept: 50,
            text_kib: 16,
            record_kib: 256,
            quote_kib: 256,
            answer_wait_seconds: 300,
            waiting_kib: 4096,
            find_rows: 50,
            find_hits: 10,
            find_side_chars: 200,
            find_messages: 20,
            find_slow_ms: 500,
            since_lines: 20,
            days_again_seconds: 30,
            act_wait_seconds: 60,
            touch_seconds: 60,
            acts_cards: 20,
        }
    }
}

struct Key {
    name: &'static str,
    range: RangeInclusive<u32>,
    slot: fn(&mut Tuning) -> &mut u32,
}

impl Key {
    fn set(&self, tuning: &mut Tuning, number: Option<u32>) -> bool {
        let Some(number) = number.filter(|n| self.range.contains(n)) else {
            return false;
        };
        *(self.slot)(tuning) = number;
        true
    }
}

const KEYS: [Key; 19] = [
    Key {
        name: "messages_kept",
        range: 1..=500,
        slot: |t| &mut t.messages_kept,
    },
    Key {
        name: "decisions_kept",
        range: 1..=500,
        slot: |t| &mut t.decisions_kept,
    },
    Key {
        name: "changes_kept",
        range: 1..=500,
        slot: |t| &mut t.changes_kept,
    },
    Key {
        name: "proposals_kept",
        range: 1..=500,
        slot: |t| &mut t.proposals_kept,
    },
    Key {
        name: "text_kib",
        // The least is `model::TEXT_MIN`.
        range: 1..=64,
        slot: |t| &mut t.text_kib,
    },
    Key {
        name: "record_kib",
        // An override's record holds the thread twice, and the hub takes 1 MiB.
        range: 64..=384,
        slot: |t| &mut t.record_kib,
    },
    Key {
        name: "quote_kib",
        // The question and the option, and the owner's own words beside them.
        range: 1..=384,
        slot: |t| &mut t.quote_kib,
    },
    Key {
        name: "answer_wait_seconds",
        range: 5..=3600,
        slot: |t| &mut t.answer_wait_seconds,
    },
    Key {
        name: "waiting_kib",
        // One message is up to 1 MiB.
        range: 1024..=65536,
        slot: |t| &mut t.waiting_kib,
    },
    Key {
        name: "find_rows",
        range: 1..=1000,
        slot: |t| &mut t.find_rows,
    },
    Key {
        name: "find_hits",
        range: 1..=100,
        slot: |t| &mut t.find_hits,
    },
    Key {
        name: "find_side_chars",
        range: 1..=2000,
        slot: |t| &mut t.find_side_chars,
    },
    Key {
        name: "find_messages",
        range: 1..=1000,
        slot: |t| &mut t.find_messages,
    },
    Key {
        name: "find_slow_ms",
        range: 1..=60000,
        slot: |t| &mut t.find_slow_ms,
    },
    Key {
        name: "since_lines",
        range: 1..=500,
        slot: |t| &mut t.since_lines,
    },
    Key {
        name: "days_again_seconds",
        range: 1..=3600,
        slot: |t| &mut t.days_again_seconds,
    },
    Key {
        name: "act_wait_seconds",
        range: 5..=3600,
        slot: |t| &mut t.act_wait_seconds,
    },
    Key {
        name: "touch_seconds",
        range: 5..=600,
        slot: |t| &mut t.touch_seconds,
    },
    Key {
        name: "acts_cards",
        range: 1..=500,
        slot: |t| &mut t.acts_cards,
    },
];

impl Tuning {
    /// Take each good value of the table, and the default of each key it leaves out.
    fn apply(&mut self, table: &Table) -> Vec<String> {
        let mut bad = Vec::new();
        for name in table
            .keys()
            .filter(|k| !["hub", "tuning", CONSOLE, FORGE].contains(&k.as_str()))
        {
            bad.push(format!("unknown key {name:?}"));
        }
        let empty = Table::new();
        let table = match table.get("tuning") {
            None => &empty,
            Some(Value::Table(t)) => t,
            Some(_) => {
                bad.push("tuning is not a table".into());
                return bad;
            }
        };
        for key in &KEYS {
            let Key { name, range, slot } = key;
            let given = match table.get(*name) {
                None => {
                    *slot(self) = *slot(&mut Self::default());
                    continue;
                }
                Some(Value::Integer(n)) => {
                    if key.set(self, u32::try_from(*n).ok()) {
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
        for name in table.keys().filter(|n| !KEYS.iter().any(|k| k.name == *n)) {
            bad.push(format!("unknown key {name:?}"));
        }
        bad
    }

    fn with_rules(mut self, rules: &Json) -> Result<Self, String> {
        let Some(rules) = rules.as_object() else {
            return Err("the rules document is not an object".into());
        };
        let Some(owner) = rules.get("owner") else {
            return Ok(self);
        };
        let owner = owner.as_object().ok_or("owner is not an object")?;
        // The outbox admits words before contacting the hub.
        for key in KEYS.iter().filter(|key| key.name != "waiting_kib") {
            let Some(value) = owner.get(key.name) else {
                continue;
            };
            let number = value.as_u64().and_then(|n| u32::try_from(n).ok());
            if !key.set(&mut self, number) {
                return Err(format!(
                    "owner.{} needs an integer from {} to {}",
                    key.name,
                    key.range.start(),
                    key.range.end()
                ));
            }
        }
        Ok(self)
    }

    pub fn limits(&self) -> Limits {
        let kib = |n: u32| (n as usize) << 10;
        Limits {
            messages: self.messages_kept as usize,
            decisions: self.decisions_kept as usize,
            changes: self.changes_kept as usize,
            proposals: self.proposals_kept as usize,
            text: kib(self.text_kib),
            record: kib(self.record_kib),
            quote: kib(self.quote_kib),
            touch: self.touch_seconds.into(),
        }
    }

    pub fn answer_wait(&self) -> chrono::Duration {
        chrono::Duration::seconds(self.answer_wait_seconds.into())
    }

    /// Bytes of the terminal's words that wait on the operator's machine at most.
    pub fn waiting(&self) -> usize {
        (self.waiting_kib as usize) << 10
    }

    /// The bounds of an answer to `req.owner.find`.
    pub fn found(&self) -> Bounds {
        Bounds {
            rows: self.find_rows as usize,
            hits: self.find_hits as usize,
            side: self.find_side_chars as usize,
            around: self.find_messages as usize,
            size: MAX_MESSAGE_BYTES - ENVELOPE_ROOM,
        }
    }

    pub fn slow(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.find_slow_ms.into())
    }

    pub fn days_again(&self) -> chrono::Duration {
        chrono::Duration::seconds(self.days_again_seconds.into())
    }

    pub fn act_wait(&self) -> chrono::Duration {
        chrono::Duration::seconds(self.act_wait_seconds.into())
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
}

/// The address `key` of `[owner]`, without a trailing slash. As the notifier reads its own.
fn address(table: &Table, key: &str) -> Result<Option<String>, String> {
    let Some(value) = table.get(key) else {
        return Ok(None);
    };
    let url = value.as_str().filter(|s| {
        (s.starts_with("https://") || s.starts_with("http://"))
            && !s.contains(|c: char| c.is_whitespace() || "<>".contains(c))
            // It stands in the parentheses of a link.
            && !(key == FORGE && s.contains(['(', ')']))
    });
    url.map(|s| Some(s.trim_end_matches('/').to_owned()))
        .ok_or_else(|| format!("{key} is not an http(s) address"))
}

#[derive(Default)]
struct Operating {
    last: Option<Tuning>,
    problem: Option<String>,
}

/// The settings in force, with their local fallbacks.
#[derive(Default)]
pub struct Live {
    path: Option<PathBuf>,
    state: Mutex<(Tuning, Vec<String>)>,
    operating: tokio::sync::Mutex<Operating>,
    console: Mutex<Option<String>>,
    forge: Mutex<Option<String>>,
}

impl Live {
    pub fn at(path: &Path) -> Self {
        Self {
            path: Some(path.to_owned()),
            ..Self::default()
        }
    }

    /// Without a file: for a test.
    pub fn fixed(tuning: Tuning) -> Self {
        Self {
            state: Mutex::new((tuning, Vec::new())),
            ..Self::default()
        }
    }

    fn state(&self) -> MutexGuard<'_, (Tuning, Vec<String>)> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The console's address, as the last [`Live::refresh`] read it.
    pub fn console(&self) -> Option<String> {
        let url = self.console.lock();
        url.unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// The forge's address, as the last [`Live::refresh`] read it.
    pub fn forge(&self) -> Option<String> {
        let url = self.forge.lock();
        url.unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Read the file again. One that cannot be read whole, such as one half written,
    /// changes nothing.
    pub fn refresh(&self) -> Tuning {
        let read = self
            .path
            .as_ref()
            .map(|path| settings::load_from::<Table>(path, "owner"));
        let mut state = self.state();
        match read {
            None => {}
            Some(Ok(table)) => {
                state.1 = state.0.apply(&table);
                for (key, slot) in [(CONSOLE, &self.console), (FORGE, &self.forge)] {
                    match address(&table, key) {
                        Ok(url) => *slot.lock().unwrap_or_else(PoisonError::into_inner) = url,
                        Err(why) => state.1.push(why),
                    }
                }
            }
            // The parser's error can quote the file, so it is not shown.
            Some(Err(_)) => {
                state.1 = vec!["the host file does not hold a readable [owner]".into()];
            }
        }
        state.0
    }

    async fn read_rules(&self, hub: &dyn Hub, operating: &mut Operating) -> Tuning {
        let local = self.refresh();
        let candidate = match hub.doc_get(RULES).await {
            Ok(Some(doc)) => local.with_rules(&doc.value),
            Ok(None) => Ok(local),
            Err(_) => Err("the rules document could not be read".into()),
        };
        match candidate {
            Ok(tuning) => {
                operating.last = Some(tuning);
                operating.problem = None;
                tuning
            }
            Err(why) => {
                operating.problem = Some(why);
                Tuning {
                    waiting_kib: local.waiting_kib,
                    ..operating.last.unwrap_or(local)
                }
            }
        }
    }

    /// Use the current rules at an operation boundary.
    pub async fn effective(&self, hub: &dyn Hub) -> Tuning {
        let mut operating = self.operating.lock().await;
        self.read_rules(hub, &mut operating).await
    }

    pub async fn check_effective(&self, hub: &dyn Hub) -> (Tuning, Check) {
        let mut operating = self.operating.lock().await;
        let tuning = self.read_rules(hub, &mut operating).await;
        (
            tuning,
            self.report(tuning.shown(), operating.problem.as_deref()),
        )
    }

    /// The values in force, and what the file asks for in vain.
    pub fn check(&self) -> Check {
        let shown = self.refresh().shown();
        self.report(shown, None)
    }

    fn report(&self, shown: String, rules_problem: Option<&str>) -> Check {
        let state = self.state();
        let mut bad: Vec<_> = state.1.iter().map(String::as_str).collect();
        bad.extend(rules_problem);
        if bad.is_empty() {
            Check::ok("settings", shown)
        } else {
            let fix = if rules_problem.is_some() {
                "check the owner section with hgl-ai rules show and check hub access"
            } else {
                FIX
            };
            Check::warn(
                "settings",
                format!("{}; in force: {shown}", bad.join("; ")),
                fix,
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bad_value_keeps_the_last_good_one_of_its_key() {
        let mut t = Tuning::default();
        let apply = |t: &mut Tuning, text: &str| t.apply(&toml::from_str(text).unwrap());
        assert!(apply(&mut t, "[tuning]\nmessages_kept = 7\ntext_kib = 2").is_empty());
        let bad =
            "other = 1\n[tuning]\nmessages_kept = 0\ntext_kib = 3\nrecord_kib = \"x\"\nmore = 1";
        assert_eq!(
            apply(&mut t, bad),
            [
                "unknown key \"other\"",
                "messages_kept is 0, not an integer from 1 to 500",
                "record_kib is a string, not an integer from 64 to 384",
                "unknown key \"more\"",
            ]
        );
        let want = Tuning {
            messages_kept: 7,
            text_kib: 3,
            ..Tuning::default()
        };
        assert_eq!(t, want);
        for k in &KEYS {
            assert!(k.range.contains((k.slot)(&mut Tuning::default())));
        }
        // Taken out of the file, a value is the default again.
        assert!(apply(&mut t, "").is_empty());
        assert_eq!(t, Tuning::default());
    }

    #[tokio::test]
    async fn rules_replace_and_restore_local_values_and_reject_a_bad_update() {
        use hgl_ai_kit::hub::memory::MemoryHub;
        use serde_json::json;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.toml");
        std::fs::write(&path, "[owner.tuning]\nfind_rows = 25").unwrap();
        let live = Live::at(&path);
        let (bus, _) = MemoryHub::scripted();
        let hub = bus.connect("owner");
        let rules = bus.connect("rules");
        assert_eq!(live.effective(&hub).await.find_rows, 25);

        let revision = rules
            .doc_create(
                RULES,
                json!({"owner": {
                    "find_rows": 100, "answer_wait_seconds": 15, "waiting_kib": "ignored"
                }}),
            )
            .await
            .unwrap();
        let (applied, check) = live.check_effective(&hub).await;
        assert_eq!(applied.find_rows, 100);
        assert_eq!(applied.answer_wait_seconds, 15);
        assert_eq!(applied.waiting_kib, Tuning::default().waiting_kib);
        assert!(check.detail.contains("find_rows 100 (default 50)"));

        let revision = rules
            .doc_update(
                RULES,
                json!({"owner": {
                    "find_rows": 1001, "answer_wait_seconds": 20
                }}),
                revision,
            )
            .await
            .unwrap();
        let (kept, check) = live.check_effective(&hub).await;
        assert_eq!(kept, applied);
        assert_eq!(check.level, hgl_ai_kit::Level::Warn);
        assert!(check.detail.contains("owner.find_rows"));

        rules.doc_update(RULES, json!({}), revision).await.unwrap();
        let (restored, check) = live.check_effective(&hub).await;
        assert_eq!(
            restored,
            Tuning {
                find_rows: 25,
                ..Tuning::default()
            }
        );
        assert_eq!(check.level, hgl_ai_kit::Level::Ok);
    }

    #[test]
    fn a_file_changed_or_broken_while_the_unit_runs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.toml");
        let write = |text: &str| std::fs::write(&path, text).unwrap();
        write("[owner.tuning]\nmessages_kept = 40\n[other]\nx = 1");
        let live = Live::at(&path);
        assert_eq!(live.refresh().messages_kept, 40);
        write("[owner.tuning]\nmessages_kept = 41");
        assert_eq!(live.refresh().messages_kept, 41);
        write("[owner]\nconsole_url = \"https://console.example/\"");
        live.refresh();
        let url = Some("https://console.example".to_owned());
        assert_eq!(live.console(), url);
        write("[owner]\nconsole_url = \"console\"\n[owner.tuning]\nmessages_kept = 41");
        assert!(live.check().detail.contains("console_url is not"));
        assert_eq!(live.console(), url);
        assert_eq!(live.forge(), None);
        write("[owner]\nforge_url = \"https://forge.example/team/\"");
        live.refresh();
        let forge = Some("https://forge.example/team".to_owned());
        assert_eq!((live.forge(), live.console()), (forge.clone(), None));
        for bad in [
            "\"forge\"",
            "7",
            "\"https://forge.example/a b\"",
            "\"https://forge.example/(a\"",
        ] {
            write(&format!(
                "[owner]\nforge_url = {bad}\n[owner.tuning]\nmessages_kept = 41"
            ));
            assert!(live.check().detail.contains("forge_url is not"), "{bad}");
            assert_eq!(live.forge(), forge);
        }
        write("[owner\ntoken = \"SECRET\"");
        let check = live.check();
        assert_eq!(check.level, hgl_ai_kit::Level::Warn);
        assert!(check.detail.contains("messages_kept 41 (default 50)"));
        assert!(!check.detail.contains("SECRET"));
    }
}
