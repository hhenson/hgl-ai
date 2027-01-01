//! What the step pool holds and who waits for it, as the operator sees it (hgl-ai#8091).
//! It decides nothing: admission takes its own reading.
use super::figures::Rules;
use serde_json::{Value, json};

/// How many holders are listed.
const LISTED: usize = 10;
/// From this share of the last ten seconds on in which a task stood still for memory, in
/// percent, the host is under pressure.
#[cfg(any(target_os = "linux", test))]
const PRESSED: f64 = 1.0;

/// A running step's reservation. Without a reading of its processes only `reserved` is known.
#[derive(Clone, Debug)]
pub(crate) struct Holder {
    /// RUN/STEP. None: a step of another tester that did not name it.
    pub name: Option<String>,
    pub reserved: u64,
    pub in_use: Option<u64>,
}

impl Holder {
    /// What it may still grow to, and is kept free for it.
    fn growth(&self) -> Option<u64> {
        self.in_use.map(|used| self.reserved.saturating_sub(used))
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Waiter {
    /// RUN/STEP.
    pub name: String,
    pub seconds: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct Memory {
    pub rules: Rules,
    /// The largest reservation first.
    pub holders: Vec<Holder>,
    pub waiting: usize,
    /// The step that has waited longest.
    pub oldest: Option<Waiter>,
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

    /// Why a person should look: a step waits for longer than the limit for what running
    /// steps hold, and the host is not short of memory.
    fn alarm(&self) -> Option<String> {
        let minutes = u64::from(self.rules.memory_wait_minutes);
        let oldest = self.oldest.as_ref()?;
        if minutes == 0
            || oldest.seconds <= minutes * 60
            || self.pressure == Some(true)
            || self.holders.is_empty()
        {
            return None;
        }
        let size = crate::cap::format_size;
        let mut said = format!(
            "step {} has waited {} minutes for memory that running steps reserve, and {}: {} reserved",
            oldest.name,
            oldest.seconds / 60,
            match self.pressure {
                Some(_) => "the host is not short of memory",
                None => "the host does not say whether it is short of memory",
            },
            size(self.reserved()),
        );
        if let (Some(used), Some(growth)) = (self.sum(|h| h.in_use), self.sum(Holder::growth)) {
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
        Some(said)
    }

    /// The setting to change, as a command for `host`.
    fn fix(&self, host: &str) -> String {
        let mut fix = format!(
            "lower step_count_percent (now {}): `hgl-ai rules set tester.step_count_percent.{host} PERCENT --reason TEXT`",
            self.rules.count_percent
        );
        if self.rules.pool_gib > 0 {
            fix += &format!(", or raise step_pool_gib (now {})", self.rules.pool_gib);
        }
        fix
    }

    /// The `memory` of the row of `host`.
    pub fn report(&self, host: &str) -> Value {
        let holders: Vec<_> = (self.holders.iter().take(LISTED))
            .map(|h| {
                json!({"step":h.name,"reserved_bytes":h.reserved,
                    "in_use_bytes":h.in_use,"growth_bytes":h.growth()})
            })
            .collect();
        let oldest = (self.oldest.as_ref()).map(|w| json!({"step":w.name,"seconds":w.seconds}));
        let alarm = self.alarm();
        // These change all the time, and each change writes the row.
        let busy = self.waiting > 0 || !self.holders.is_empty();
        json!({
            "reserved_bytes": self.reserved(),
            "in_use_bytes": self.sum(|h| h.in_use),
            "growth_bytes": self.sum(Holder::growth),
            "available_bytes": self.available.filter(|_| busy),
            "pressure": self.pressure.filter(|_| busy),
            "waiting_steps": self.waiting,
            "oldest_wait": oldest,
            "holders": holders,
            "fix": alarm.as_ref().map(|_| self.fix(host)),
            "alarm": alarm,
        })
    }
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
        let holder = |name: &str, reserved, used| Holder {
            name: Some(name.into()),
            reserved: reserved * GIB,
            in_use: Some(used * GIB),
        };
        Memory {
            rules: Rules::of(128 * GIB),
            holders: vec![holder("run-a/core", 19, 4), holder("run-b/unit", 8, 9)],
            waiting: 2,
            oldest: Some(Waiter {
                name: "run-c/suite".into(),
                seconds: 301,
            }),
            available: Some(67 * GIB),
            pressure: Some(false),
        }
    }

    #[test]
    fn the_alarm_names_the_holders_and_the_setting() {
        let row = busy().report("test-a");
        assert_eq!(
            row["alarm"],
            "step run-c/suite has waited 5 minutes for memory that running steps reserve, and \
             the host is not short of memory: 27G reserved, 13G in use, 15G counted as growth; \
             held by run-a/core (19G), run-b/unit (8G)"
        );
        let fix = row["fix"].as_str().unwrap();
        assert!(
            fix.contains("(now 100)")
                && fix.contains("tester.step_count_percent.test-a")
                && !fix.contains("step_pool_gib"),
            "{fix}"
        );
        let mut capped = busy();
        capped.rules.pool_gib = 96;
        let fix = capped.report("test-a")["fix"].to_string();
        assert!(fix.contains("raise step_pool_gib (now 96)"), "{fix}");
    }

    #[test]
    fn no_alarm_at_the_limit_under_pressure_without_a_holder_or_switched_off() {
        let quiet: [fn(&mut Memory); 5] = [
            |m| m.oldest.as_mut().unwrap().seconds = 300,
            |m| m.oldest = None,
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
    fn an_idle_pool_shows_nothing_that_changes_by_itself() {
        let mut memory = busy();
        memory.holders.clear();
        (memory.waiting, memory.oldest) = (0, None);
        let row = memory.report("test-a");
        memory.available = Some(3 * GIB);
        memory.pressure = Some(true);
        assert_eq!(memory.report("test-a"), row);
    }

    #[test]
    fn what_the_host_does_not_say_is_not_shown_as_zero() {
        let mut memory = busy();
        memory.pressure = None;
        memory.holders[1].in_use = None;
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
