//! What the step pool holds and who waits for it, as the operator sees it (hgl-ai#8091).
//! It decides nothing: admission takes its own reading.
use super::figures::Rules;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;

/// How many holders are listed.
const LISTED: usize = 10;
/// From this share of the last ten seconds on in which a task stood still for memory, in
/// percent, the host is under pressure.
#[cfg(any(target_os = "linux", test))]
const PRESSED: f64 = 1.0;

/// A running step's reservation. Without a reading of its processes its use is not known.
#[derive(Clone, Debug)]
pub(crate) struct Holder {
    /// RUN/STEP. None: a step of another tester that did not name it.
    pub name: Option<String>,
    pub reserved: u64,
    /// The same with `step_count_percent` at 100. None: another tester did not say.
    pub full: Option<u64>,
    /// Whether that figure changes what such a step reserves.
    pub scales: bool,
    pub in_use: Option<u64>,
    /// What it may still grow to, and is kept free for it.
    pub growth: Option<u64>,
}

#[derive(Clone, Debug)]
pub(crate) struct Waiter {
    /// RUN/STEP.
    pub name: String,
    pub seconds: u64,
}

/// What is too small for a step that waits.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) enum Bound {
    Pool,
    /// What the host has free.
    Host,
}

/// The setting that makes what a waiting step asks for less. Its hard limit is none.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) enum Lever {
    /// `step_count_percent`: it was measured.
    Percent,
    /// Its jobs, each of which reserves the recipe's `memory_per_job_mib`.
    Jobs,
    /// `step_unmeasured_gib`: the recipe says nothing of its memory.
    Unmeasured,
    None,
}

/// A waiting step and the time of the host's monotonic clock from which its wait counts.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct Since {
    pub name: String,
    pub since: Duration,
}

impl Since {
    pub fn waiter(self, now: Duration) -> Waiter {
        Waiter {
            name: self.name,
            seconds: now.saturating_sub(self.since).as_secs(),
        }
    }
}

/// The longest waits of one tester. It stays the same while the same steps wait, so the
/// other testers of the host can read it at any time.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct Waits {
    pub waiting: usize,
    pub oldest: Option<Since>,
    /// Of those that only memory holds up.
    pub blocked: Option<(Since, Bound, Lever)>,
}

/// A step that only memory holds up, and for how long that was so.
#[derive(Clone, Debug)]
pub(crate) struct Blocked {
    pub waiter: Waiter,
    pub bound: Bound,
    pub lever: Lever,
}

#[derive(Clone, Debug)]
pub(crate) struct Memory {
    pub rules: Rules,
    /// The largest reservation first.
    pub holders: Vec<Holder>,
    pub waiting: usize,
    /// The step that has waited longest, for whatever reason.
    pub oldest: Option<Waiter>,
    /// The one that memory has held up longest.
    pub blocked: Option<Blocked>,
    /// What the host has free for steps, before growth is taken off.
    pub available: Option<u64>,
    /// None: the host does not say.
    pub pressure: Option<bool>,
}

impl Memory {
    fn reserved(&self) -> u64 {
        self.holders.iter().map(|h| h.reserved).sum()
    }

    /// The sum of `of`, if it is known of each holder.
    fn sum(&self, of: impl Fn(&Holder) -> Option<u64>) -> Option<u64> {
        self.holders.iter().map(of).sum()
    }

    /// The step that waits for longer than the limit for memory beside steps that hold
    /// some, while the host is not short of it.
    fn stuck(&self) -> Option<&Blocked> {
        let limit = u64::from(self.rules.memory_wait_minutes) * 60;
        self.blocked.as_ref().filter(|b| {
            limit > 0
                && b.waiter.seconds > limit
                && self.pressure != Some(true)
                && !self.holders.is_empty()
        })
    }

    fn alarm(&self, stuck: &Blocked) -> String {
        let size = crate::cap::format_size;
        let mut said = format!(
            "step {} has waited {} minutes for memory that running steps reserve, and {}: {} reserved",
            stuck.waiter.name,
            stuck.waiter.seconds / 60,
            match self.pressure {
                Some(_) => "the host is not short of memory",
                None => "the host does not say whether it is short of memory",
            },
            size(self.reserved()),
        );
        if let (Some(used), Some(growth)) = (self.sum(|h| h.in_use), self.sum(|h| h.growth)) {
            said += &format!(
                ", {} in use, {} counted as growth",
                size(used),
                size(growth)
            );
        }
        let names: Vec<_> = (self.holders.iter().take(LISTED))
            .map(|h| {
                let name = h.name.as_deref().unwrap_or("a step of another tester");
                format!("{name} ({})", size(h.reserved))
            })
            .collect();
        said += &format!("; held by {}", names.join(", "));
        if self.holders.len() > LISTED {
            said += &format!(" and {} more", self.holders.len() - LISTED);
        }
        said
    }

    /// The settings that can let the step start, as commands for `host`, or what it waits
    /// for where none can.
    fn fix(&self, stuck: &Blocked, host: &str) -> String {
        let set = |verb: &str, figure: &str, now: u64, unit: &str| {
            format!(
                "{verb} {figure} (now {now}): `hgl-ai rules set tester.{figure}.{host} {unit} --reason TEXT`"
            )
        };
        let rules = &self.rules;
        let percent = || {
            let now = rules.count_percent.into();
            set("lower", "step_count_percent", now, "PERCENT")
        };
        let mut ways = Vec::new();
        match stuck.lever {
            Lever::Percent if rules.count_percent > 1 => ways.push(percent()),
            Lever::Jobs => ways.push(format!(
                "give step {} fewer jobs in tester.jobs_by_step.{host}, as each reserves \
                 memory_per_job_mib until a run is measured",
                stuck.waiter.name
            )),
            Lever::Unmeasured if rules.unmeasured >> 30 > 1 => {
                let now = rules.unmeasured >> 30;
                ways.push(set("lower", "step_unmeasured_gib", now, "GIB"));
            }
            Lever::Percent | Lever::Unmeasured | Lever::None => {}
        }
        // What bounds the step's start. Where two do, one alone changes nothing.
        let mut bounds = Vec::new();
        let lowers = rules.reserve >> 30 > 0;
        // A larger pool needs room that the reserve leaves, or can leave.
        if stuck.bound == Bound::Pool && rules.capped && (lowers || !rules.reserve_binds) {
            bounds.push(set("raise", "step_pool_gib", rules.pool_gib.into(), "GIB"));
        }
        let reserve = stuck.bound == Bound::Host || rules.reserve_binds;
        if reserve && lowers {
            bounds.push(set("lower", "step_reserve_gib", rules.reserve >> 30, "GIB"));
        }
        if !bounds.is_empty() {
            ways.push(bounds.join(" and also "));
        }
        // A running step keeps its grant.
        if stuck.lever != Lever::Percent
            && rules.count_percent > 1
            && self.holders.iter().any(|h| h.scales)
        {
            ways.push(format!(
                "only for measured steps that start later, {}",
                percent()
            ));
        }
        if ways.is_empty() {
            ways.push(match rules.slots {
                // Steps of one run compete too.
                ..=1 => format!(
                    "wait: step {} can start once running steps end and enough memory is free",
                    stuck.waiter.name
                ),
                now => {
                    format!("run fewer tests at a time: lower tester.slots.{host} (now {now})")
                }
            });
        }
        ways.join(", or ")
    }

    /// The `memory` of the row of `host`.
    pub fn report(&self, host: &str) -> Value {
        let holders: Vec<_> = (self.holders.iter().take(LISTED))
            .map(|h| {
                json!({"step":h.name,"reserved_bytes":h.reserved,
                    "in_use_bytes":h.in_use,"growth_bytes":h.growth})
            })
            .collect();
        let waiter = |w: &Waiter| json!({"step":w.name,"seconds":w.seconds});
        let stuck = self.stuck();
        // These change all the time, and each change writes the row.
        let busy = self.waiting > 0 || !self.holders.is_empty();
        json!({
            "reserved_bytes": self.reserved(),
            "unscaled_bytes": self.sum(|h| h.full),
            "fixed_bytes": self.sum(|h| h.full.map(|full| if h.scales { 0 } else { full })),
            "in_use_bytes": self.sum(|h| h.in_use),
            "growth_bytes": self.sum(|h| h.growth),
            "available_bytes": self.available.filter(|_| busy),
            "pressure": self.pressure.filter(|_| busy),
            "waiting_steps": self.waiting,
            "oldest_wait": self.oldest.as_ref().map(waiter),
            "oldest_memory_wait": self.blocked.as_ref().map(|b| waiter(&b.waiter)),
            "holders": holders,
            "alarm": stuck.map(|b| self.alarm(b)),
            "fix": stuck.map(|b| self.fix(b, host)),
        })
    }
}

/// Whether the alarm began or ended.
#[derive(Debug, PartialEq)]
pub(crate) enum Turn {
    Begins,
    Ends,
}

/// The report to show after another look. One that failed (None) says nothing of the steps:
/// the last report stays, marked, and so does its alarm.
pub(crate) fn follow(before: &Value, now: Option<Value>) -> (Value, Option<Turn>) {
    let Some(now) = now else {
        let mut kept = before.clone();
        kept["unavailable"] = true.into();
        return (kept, None);
    };
    let turn = match (before["alarm"].is_string(), now["alarm"].is_string()) {
        (false, true) => Some(Turn::Begins),
        (true, false) => Some(Turn::Ends),
        _ => None,
    };
    (now, turn)
}

/// Whether the host is short of memory now.
pub(super) fn pressure() -> Option<bool> {
    #[cfg(target_os = "linux")]
    return stalled(&std::fs::read_to_string("/proc/pressure/memory").ok()?);
    #[cfg(target_os = "macos")]
    return level().map(|level| level > 1);
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    None
}

#[cfg(any(target_os = "linux", test))]
fn stalled(text: &str) -> Option<bool> {
    let some = text.lines().find_map(|l| l.strip_prefix("some "))?;
    let share = some
        .split_whitespace()
        .find_map(|f| f.strip_prefix("avg10="))?;
    Some(share.parse::<f64>().ok()? >= PRESSED)
}

/// 1: normal, 2: warning, 4: critical.
#[cfg(target_os = "macos")]
fn level() -> Option<i32> {
    let mut level: libc::c_int = 0;
    let mut len = size_of::<libc::c_int>();
    // SAFETY: a NUL-terminated name, and an output buffer of the stated size.
    let rc = unsafe {
        libc::sysctlbyname(
            c"kern.memorystatus_vm_pressure_level".as_ptr(),
            (&raw mut level).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && len == size_of::<libc::c_int>() && level > 0).then_some(level)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    fn busy() -> Memory {
        let holder = |name: &str, reserved: u64, used: u64| Holder {
            name: Some(name.into()),
            reserved: reserved * GIB,
            full: Some(2 * reserved * GIB),
            scales: true,
            in_use: Some(used * GIB),
            growth: Some(reserved.saturating_sub(used) * GIB),
        };
        let waiter = |name: &str, seconds| Waiter {
            name: name.into(),
            seconds,
        };
        Memory {
            rules: Rules {
                count_percent: 50,
                ..Rules::of(128 * GIB)
            },
            holders: vec![holder("run-a/core", 19, 4), holder("run-b/unit", 8, 9)],
            waiting: 2,
            oldest: Some(waiter("run-d/lint", 900)),
            blocked: Some(Blocked {
                waiter: waiter("run-c/suite", 301),
                bound: Bound::Host,
                lever: Lever::Percent,
            }),
            available: Some(67 * GIB),
            pressure: Some(false),
        }
    }

    fn fixed() -> Memory {
        let mut memory = busy();
        memory.blocked.as_mut().unwrap().lever = Lever::None;
        for h in &mut memory.holders {
            (h.scales, h.full) = (false, Some(h.reserved));
        }
        memory
    }

    fn fix(memory: &Memory) -> String {
        memory.report("test-a")["fix"].as_str().unwrap().to_owned()
    }

    #[test]
    fn the_alarm_names_the_step_that_memory_holds_up_and_the_holders() {
        let row = busy().report("test-a");
        assert_eq!(
            row["alarm"],
            "step run-c/suite has waited 5 minutes for memory that running steps reserve, and \
             the host is not short of memory: 27G reserved, 13G in use, 15G counted as growth; \
             held by run-a/core (19G), run-b/unit (8G)"
        );
        assert_eq!(row["oldest_wait"]["step"], "run-d/lint");
    }

    #[test]
    fn the_fix_is_a_setting_that_changes_what_holds_the_step_up() {
        let mut memory = busy();
        assert_eq!(
            fix(&memory),
            "lower step_count_percent (now 50): `hgl-ai rules set \
             tester.step_count_percent.test-a PERCENT --reason TEXT`"
        );
        // The pool's size says nothing where the host has too little free.
        memory.rules.pool_gib = 96;
        (memory.rules.capped, memory.rules.reserve_binds) = (true, false);
        memory.rules.reserve = 24 * GIB;
        let said = fix(&memory);
        assert!(said.contains("lower step_reserve_gib (now 24)") && !said.contains("pool_gib"));
        memory.blocked.as_mut().unwrap().bound = Bound::Pool;
        let said = fix(&memory);
        assert!(said.contains("raise step_pool_gib (now 96)") && !said.contains("reserve_gib"));
        // Where both hold the pool at its size, both have to change.
        memory.rules.reserve_binds = true;
        let said = fix(&memory);
        let (pool, reserve) = said.split_once(" and also ").unwrap();
        assert!(pool.contains("raise step_pool_gib") && reserve.contains("lower step_reserve_gib"));
        // The pool is all of the host's memory.
        memory.rules.reserve = 0;
        let said = fix(&memory);
        assert!(!said.contains("step_pool_gib") && !said.contains("step_reserve_gib"));
        // Without a reserve a smaller pool can still grow.
        memory.rules.reserve_binds = false;
        assert!(fix(&memory).contains("raise step_pool_gib"));
    }

    #[test]
    fn the_fix_begins_with_what_makes_the_request_of_the_waiting_step_less() {
        // Measured steps hold the memory, and a lower percentage takes none of it back.
        let with = |lever| {
            let mut memory = busy();
            memory.blocked.as_mut().unwrap().lever = lever;
            fix(&memory)
        };
        let later = "only for measured steps that start later, lower step_count_percent";
        assert!(with(Lever::None).starts_with(later));
        let said = with(Lever::Unmeasured);
        assert!(said.starts_with("lower step_unmeasured_gib (now 32)") && said.contains(later));
        let said = with(Lever::Jobs);
        assert!(said.starts_with("give step run-c/suite fewer jobs") && said.contains(later));
        assert!(!with(Lever::Percent).contains("start later"));
        // Nothing can be less, and no percentage changes what is held.
        let mut memory = fixed();
        memory.rules.slots = 2;
        let said = fix(&memory);
        assert!(said.contains("lower tester.slots.test-a (now 2)"), "{said}");
        assert!(!said.contains("step_count_percent"));
        // hgl-ai#8149: there is no lower number of slots than one.
        memory.rules.slots = 1;
        assert_eq!(
            fix(&memory),
            "wait: step run-c/suite can start once running steps end and enough memory is free"
        );
        // Another tester may have measured its step under a higher percentage.
        let mut memory = busy();
        memory.rules.count_percent = 1;
        assert!(!fix(&memory).contains("step_count_percent"));
        // A hard limit is never named.
        for lever in [Lever::Percent, Lever::Jobs, Lever::Unmeasured, Lever::None] {
            assert!(!with(lever).contains("memcap"));
        }
    }

    #[test]
    fn the_sums_tell_what_the_percentage_changes() {
        let sums = |memory: Memory| {
            let row = memory.report("test-a");
            ["reserved", "unscaled", "fixed"]
                .map(|name| row[format!("{name}_bytes")].as_u64().map(|n| n / GIB))
        };
        assert_eq!(sums(busy()), [Some(27), Some(54), Some(0)]);
        assert_eq!(sums(fixed()), [Some(27), Some(27), Some(27)]);
        let mut older = busy();
        older.holders[0].full = None;
        assert_eq!(sums(older), [Some(27), None, None]);
    }

    #[test]
    fn no_alarm_at_the_limit_under_pressure_without_a_holder_or_switched_off() {
        let quiet: [fn(&mut Memory); 5] = [
            |m| m.blocked.as_mut().unwrap().waiter.seconds = 300,
            // The oldest step waits behind another one.
            |m| m.blocked = None,
            |m| m.pressure = Some(true),
            |m| m.holders.clear(),
            |m| m.rules.memory_wait_minutes = 0,
        ];
        for change in quiet {
            let mut memory = busy();
            change(&mut memory);
            let row = memory.report("test-a");
            assert!(row["alarm"].is_null() && row["fix"].is_null(), "{row}");
        }
    }

    #[test]
    fn a_failed_look_neither_ends_the_alarm_nor_begins_it_again() {
        let alarm = busy().report("test-a");
        let quiet = Memory {
            blocked: None,
            ..busy()
        }
        .report("test-a");
        let (shown, turn) = follow(&Value::Null, Some(alarm.clone()));
        assert_eq!((&shown, turn), (&alarm, Some(Turn::Begins)));
        let (kept, turn) = follow(&shown, None);
        assert_eq!((&kept["alarm"], turn), (&alarm["alarm"], None));
        assert_eq!(kept["unavailable"], true);
        let (shown, turn) = follow(&kept, Some(alarm.clone()));
        assert_eq!((&shown, turn), (&alarm, None));
        let (shown, turn) = follow(&kept, Some(quiet.clone()));
        assert_eq!((&shown, turn), (&quiet, Some(Turn::Ends)));
        // Before the first good look nothing is known.
        let (first, turn) = follow(&Value::Null, None);
        assert_eq!((first, turn), (json!({"unavailable":true}), None));
    }

    #[test]
    fn an_idle_pool_shows_nothing_that_changes_by_itself() {
        let mut memory = busy();
        memory.holders.clear();
        (memory.waiting, memory.oldest, memory.blocked) = (0, None, None);
        let row = memory.report("test-a");
        memory.available = Some(3 * GIB);
        memory.pressure = Some(true);
        assert_eq!(memory.report("test-a"), row);
    }

    #[test]
    fn what_the_host_does_not_say_is_not_shown_as_zero() {
        let mut memory = busy();
        memory.pressure = None;
        (memory.holders[1].in_use, memory.holders[1].growth) = (None, None);
        let row = memory.report("test-a");
        assert_eq!(row["reserved_bytes"], 27 * GIB);
        assert!(row["in_use_bytes"].is_null() && row["growth_bytes"].is_null());
        let alarm = row["alarm"].as_str().unwrap();
        assert!(
            alarm.contains("does not say") && !alarm.contains("in use"),
            "{alarm}"
        );
    }

    #[test]
    fn pressure_is_read_from_the_share_of_stalled_tasks() {
        let text = |share: &str| {
            format!("some avg10={share} avg60=9.00 avg300=9.00 total=5\nfull avg10=0.00 total=0\n")
        };
        assert_eq!(stalled(&text("0.00")), Some(false));
        assert_eq!(stalled(&text("0.99")), Some(false));
        assert_eq!(stalled(&text("1.00")), Some(true));
        assert_eq!(stalled("full avg10=5.00\n"), None);
    }
}
