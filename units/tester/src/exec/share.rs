//! The processor share of the steps (hgl-ai#6635). Where cap makes scopes, all steps of this
//! tester are below one slice, whose CPU weight is `cpu_weight` however many run. Elsewhere,
//! as on macOS, no group has a weight: each step starts with a nice value for it.
#[cfg(target_os = "linux")]
use hgl_ai_kit::slice_record::valid_slice;
use sha2::{Digest as _, Sha256};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, PoisonError};

/// Names the slice that a cap, and each cap that its command starts, puts its scope in.
pub const SLICE_ENV: &str = "HGL_AI_SLICE";

/// Gives a slice its weight.
type Setter = Box<dyn Fn(&str, u32) -> io::Result<()> + Send + Sync>;

pub struct Share {
    slice: Option<String>,
    /// Cap makes scopes, but the name of the slice that the tester is in leaves no room for
    /// one below it. The steps stay in that one: its limits hold for them.
    no_room: bool,
    set: Setter,
    now: Mutex<Now>,
}

/// What came of the last try.
#[derive(Clone, Default)]
struct Now {
    weight: Option<u32>,
    failed: Option<String>,
}

impl Default for Share {
    fn default() -> Self {
        Self::with(None, Box::new(set_property))
    }
}

impl Share {
    /// The share of the steps recorded in `dir`: with a slice of its own where cap makes
    /// `scopes`, inside the slice that the tester itself is in.
    pub fn of(dir: &Path, scopes: bool) -> Self {
        let outer = std::env::var(SLICE_ENV).ok();
        let slice = scopes.then(|| slice_name(dir, outer.as_deref())).flatten();
        let no_room = scopes && slice.is_none();
        if no_room {
            tracing::warn!("{NO_ROOM}, so cpu_weight has no effect");
        }
        Self {
            no_room,
            ..Self::with(slice, Box::new(set_property))
        }
    }

    fn with(slice: Option<String>, set: Setter) -> Self {
        Self {
            slice,
            no_room: false,
            set,
            now: Mutex::default(),
        }
    }

    pub fn slice(&self) -> Option<&str> {
        self.slice.as_deref()
    }

    /// Give the slice this weight, unless it has it. It holds at once for the steps that
    /// run. A failure keeps no step from running, and the next call tries again. Blocks.
    pub fn apply(&self, weight: u32) {
        let Some(slice) = &self.slice else { return };
        let before = self.now();
        if before.weight == Some(weight) {
            return;
        }
        let now = match (self.set)(slice, weight) {
            Ok(()) => {
                tracing::info!(%slice, weight, "CPU weight of the steps");
                Now {
                    weight: Some(weight),
                    failed: None,
                }
            }
            Err(e) => {
                let why = e.to_string();
                if before.failed.as_ref() != Some(&why) {
                    tracing::warn!(%slice, weight, %why, "the CPU weight of the steps is not set");
                }
                Now {
                    weight: None,
                    failed: Some(why),
                }
            }
        };
        self.keep(now);
    }

    /// The nice value for a new step by this weight. None where the steps have a slice.
    pub(super) fn nice(&self, weight: u32) -> Option<i32> {
        (self.slice.is_none() && !self.no_room).then(|| nice(weight))
    }

    /// Give the process `pid`, a child that has started nothing yet, this nice value, which
    /// all that it starts then has too. One that is as low already stays as it is, as only
    /// root may raise it. A failure keeps no step from running.
    pub(super) fn lower(&self, pid: u32, nice: i32) {
        let before = self.now();
        let failed = match nice > own_nice() {
            true => set_nice(pid, nice).err().map(|e| e.to_string()),
            false => None,
        };
        if let Some(why) = &failed
            && before.failed.as_ref() != Some(why)
        {
            tracing::warn!(nice, %why, "a step keeps the priority of the tester");
        }
        self.keep(Now {
            weight: None,
            failed,
        });
    }

    /// How the steps share the processors, for those who ask the running service.
    /// `weight` is the setting.
    pub(crate) fn check(&self, weight: u32) -> hgl_ai_kit::Check {
        use hgl_ai_kit::Check;
        const NAME: &str = "steps' CPU weight";
        if self.no_room {
            return Check::warn(
                NAME,
                format!("{weight} has no effect: {NO_ROOM}"),
                "start the tester in a slice with a shorter name",
            );
        }
        let now = self.now();
        let Some(slice) = &self.slice else {
            if let Some(why) = now.failed {
                return Check::warn(
                    NAME,
                    format!("{weight}: the last step kept the tester's priority: {why}"),
                    "see why the tester's account may not lower a priority",
                );
            }
            let nice = nice(weight).max(own_nice());
            return Check::ok(
                NAME,
                format!("{weight}: no slices here, so each new step has nice {nice}"),
            );
        };
        match (now.failed, now.weight) {
            (Some(why), _) => Check::warn(
                NAME,
                format!("{weight} is not set on {slice}: {why}"),
                "see that `systemctl --user` works for the tester's account; it tries again",
            ),
            (None, Some(set)) => Check::ok(NAME, format!("{set} for all steps, on {slice}")),
            (None, None) => Check::ok(NAME, format!("{weight}, set before the first step")),
        }
    }

    fn now(&self) -> Now {
        let now = self.now.lock().unwrap_or_else(PoisonError::into_inner);
        now.clone()
    }

    fn keep(&self, now: Now) {
        *self.now.lock().unwrap_or_else(PoisonError::into_inner) = now;
    }
}

const NO_ROOM: &str = "the name of the tester's own slice leaves no room for one of the steps";

/// The slice of the tester that records in `dir`, the same after a restart. systemd puts
/// `a-b.slice` in `a.slice`. `None` where cap would not take the name.
fn slice_name(dir: &Path, outer: Option<&str>) -> Option<String> {
    let tag = hex::encode(&Sha256::digest(dir.as_os_str().as_encoded_bytes())[..8]);
    let outer = outer
        .filter(|name| valid_slice(name))
        .and_then(|name| name.strip_suffix(".slice"))
        .unwrap_or("app");
    Some(format!("{outer}-hgl_ai_tester_{tag}.slice")).filter(|name| valid_slice(name))
}

/// Only Linux has slices.
#[cfg(not(target_os = "linux"))]
fn valid_slice(_: &str) -> bool {
    false
}

/// The nice value nearest to `weight`: 0 for 100, and one more for each fifth less, as Linux
/// weighs it. A weight above 100 gives 0, as only root may go below.
fn nice(weight: u32) -> i32 {
    let steps = (100.0 / f64::from(weight.max(1))).ln() / 1.25_f64.ln();
    steps.round().clamp(0.0, 19.0) as i32
}

/// The nice value of the tester, which a child begins with.
pub(crate) fn own_nice() -> i32 {
    // SAFETY: it only reads. For the caller itself it cannot fail. The type of the first
    // argument is the system's.
    #[allow(clippy::unnecessary_cast)]
    unsafe {
        libc::getpriority(libc::PRIO_PROCESS as _, 0)
    }
}

fn set_nice(pid: u32, nice: i32) -> io::Result<()> {
    // SAFETY: a system call on numbers.
    #[allow(clippy::unnecessary_cast)]
    let done = unsafe { libc::setpriority(libc::PRIO_PROCESS as _, pid, nice) };
    match done {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// A drop-in until the user's systemd or the host ends: systemd need not have the slice
/// yet, and gives the weight again to one that was empty and gone in between.
fn set_property(slice: &str, weight: u32) -> io::Result<()> {
    let runtime = match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        // SAFETY: getuid has no preconditions.
        _ => format!("/run/user/{}", unsafe { libc::getuid() }).into(),
    };
    let mut cmd = Command::new("systemctl");
    cmd.args(["--user", "set-property", "--runtime", slice])
        .arg(format!("CPUWeight={weight}"))
        .env("XDG_RUNTIME_DIR", runtime);
    let (status, _) = super::apple::bounded_output(&mut cmd, 1 << 16)?;
    if status.success() {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "`systemctl --user set-property` ended with {status}"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[cfg(target_os = "linux")]
    #[test]
    fn a_tester_has_one_slice_inside_the_one_it_is_in() {
        let (a, b) = (Path::new("a/records"), Path::new("b/records"));
        let own = slice_name(a, None).unwrap();
        assert!(own.starts_with("app-hgl_ai_tester_"), "{own}");
        assert_eq!(slice_name(a, None).as_ref(), Some(&own));
        assert_ne!(slice_name(b, None).as_ref(), Some(&own));
        let inner = slice_name(a, Some("app-turn.slice")).unwrap();
        assert!(inner.starts_with("app-turn-hgl_ai_tester_"), "{inner}");
        // cap ignores such a name too.
        assert_eq!(slice_name(a, Some("no slice")).as_ref(), Some(&own));
        let long = format!("{}.slice", "a".repeat(240));
        assert_eq!(slice_name(a, Some(&long)), None);
    }

    #[test]
    fn a_new_weight_is_set_once_and_a_failure_is_tried_again() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = calls.clone();
        let share = Share::with(
            Some("app-x.slice".into()),
            Box::new(move |slice, weight| {
                assert_eq!(slice, "app-x.slice");
                let mut seen = seen.lock().unwrap();
                seen.push(weight);
                match seen.len() {
                    2 => Err(io::Error::other("no bus")),
                    _ => Ok(()),
                }
            }),
        );
        share.apply(100);
        share.apply(100);
        assert!(share.check(100).line().contains("100 for all steps"));
        share.apply(50);
        let line = share.check(50).line();
        assert!(
            line.contains("not set") && line.contains("no bus"),
            "{line}"
        );
        share.apply(50);
        share.apply(50);
        assert!(share.check(50).line().contains("50 for all steps"));
        assert_eq!(*calls.lock().unwrap(), [100, 50, 50]);
    }

    #[test]
    fn without_a_slice_the_weight_is_a_nice_value() {
        let share = Share::with(None, Box::new(|_, _| panic!("no slice to set")));
        share.apply(50);
        assert_eq!(share.nice(50), Some(3));
        let shown = format!("nice {}", 3.max(own_nice()));
        assert!(share.check(50).line().ends_with(&shown));
        for (weight, value) in [(10000, 0), (100, 0), (80, 1), (50, 3), (10, 10), (1, 19)] {
            assert_eq!(nice(weight), value, "{weight}");
        }
    }

    #[test]
    fn a_slice_that_leaves_no_room_is_told_and_gives_no_nice_value() {
        let share = Share {
            no_room: true,
            ..Share::with(None, Box::new(|_, _| panic!("no slice to set")))
        };
        share.apply(50);
        assert_eq!((share.slice(), share.nice(50)), (None, None));
        let line = share.check(50).line();
        assert!(
            line.starts_with("warn") && line.contains("no room"),
            "{line}"
        );
    }

    #[test]
    fn a_priority_that_cannot_be_lowered_is_told() {
        let share = Share::with(None, Box::new(|_, _| panic!("no slice to set")));
        // No process has this number.
        share.lower(i32::MAX as u32, own_nice() + 1);
        assert!(
            share
                .check(50)
                .line()
                .contains("kept the tester's priority")
        );
        // One that is low enough already needs nothing.
        share.lower(i32::MAX as u32, own_nice());
        assert!(share.check(50).line().starts_with("ok"));
    }
}
