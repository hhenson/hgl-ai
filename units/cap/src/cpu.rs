//! The processor share of author runs (hgl-ai#6632). The operating system shares the
//! processors out; cap only says how much the runs of the turns count for together.
//!
//! On Linux every run that a turn or a login starts gets its slice inside one common slice,
//! [`AUTHOR_SLICE`], beside the builder's. However many run, the others on the host see one
//! slice with one weight (`author_cpu_weight` in `[cap]` of the host file). A command of the
//! builder or the tester stays outside it, and a cap inside another stays in that one's.
//!
//! macOS has no such groups. There a run gets a nice value made from the same setting.
//!
//! The operator's text is `PROCESSORS.md`.

use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use crate::settings::CpuWeight;
use crate::{POOLED_ENV, PREFIX, SYSTEMCTL_WAIT, container};

/// Holds the slices of all author runs of a login.
pub(crate) const AUTHOR_SLICE: &str = "app-hgl_ai_author.slice";
/// Time between two looks of a running cap at the setting.
const RECHECK: Duration = Duration::from_secs(30);
/// Longest wait for the user manager while a command runs: its limits wait as long.
const RECHECK_WAIT: Duration = Duration::from_secs(2);

/// Whether this cap runs for an author: in no other slice, and for neither the builder nor
/// the tester, which name each command that they start.
pub(crate) fn author_run() -> bool {
    let has = |name: &str| std::env::var_os(name).is_some();
    stands_alone(&container::parent_slice(), has)
}

fn stands_alone(parent: &str, has: impl Fn(&str) -> bool) -> bool {
    parent == "app.slice" && !has(POOLED_ENV) && !has(container::NONCE_ENV)
}

/// Keeps the weight of [`AUTHOR_SLICE`] at the setting while a run in it lasts.
pub(crate) struct AuthorSlice {
    setting: CpuWeight,
    /// What this cap last gave the slice.
    given: Option<u32>,
    next: Instant,
}

impl AuthorSlice {
    /// Give the slice its weight. Where that fails the run goes on: its slice is still in
    /// the common one, which then keeps the weight it had, at first that of any other.
    pub fn start() -> Self {
        let mut new = Self::new(hgl_ai_kit::settings::default_path().ok());
        let given = new.follow(|weight| give(weight, SYSTEMCTL_WAIT));
        if let Some(refused) = new.setting.refused() {
            eprintln!("{PREFIX}: {refused}");
        }
        if !given {
            eprintln!("{PREFIX}: could not set the CPU weight of {AUTHOR_SLICE}");
        }
        new
    }

    fn new(file: Option<PathBuf>) -> Self {
        Self {
            setting: CpuWeight::new(file),
            given: None,
            next: Instant::now() + RECHECK,
        }
    }

    /// Follow a changed setting, so that it holds for the runs that have started too.
    pub fn recheck(&mut self, now: Instant) {
        if now >= self.next {
            self.next = now + RECHECK;
            self.follow(|weight| give(weight, RECHECK_WAIT));
        }
    }

    /// Read the setting, and `give` it where it is not what was given last. Whether the
    /// slice has it.
    fn follow(&mut self, give: impl FnOnce(u32) -> bool) -> bool {
        let weight = self.setting.read();
        if self.given != Some(weight) && give(weight) {
            self.given = Some(weight);
        }
        self.given == Some(weight)
    }
}

/// A runtime drop-in: it lasts until the next one, and at most until the host restarts.
fn give(weight: u32, wait: Duration) -> bool {
    crate::run_quiet(
        Command::new("systemctl")
            .args(["--user", "set-property", "--runtime", AUTHOR_SLICE])
            .arg(format!("CPUWeight={weight}"))
            .env("XDG_RUNTIME_DIR", crate::runtime_dir()),
        wait,
    )
}

/// The nice value for an author run on macOS; `None` where this process has it already, or
/// runs for the builder or the tester.
#[cfg(target_os = "macos")]
pub(crate) fn author_nice() -> Option<libc::c_int> {
    if !author_run() {
        return None;
    }
    let mut setting = CpuWeight::new(hgl_ai_kit::settings::default_path().ok());
    let nice = nice_of(setting.read());
    if let Some(refused) = setting.refused() {
        eprintln!("{PREFIX}: {refused}");
    }
    // SAFETY: getpriority has no preconditions.
    let own = unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) };
    (nice > own).then_some(nice)
}

/// The nice value that stands for a weight: 0 for 100, the weight of everything else, and
/// one more for each fifth less, as Linux weighs them. Only root can go below 0.
#[cfg(any(target_os = "macos", test))]
fn nice_of(weight: u32) -> i32 {
    let steps = (100.0 / f64::from(weight)).log(1.25);
    steps.round().clamp(0.0, 19.0) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_run_of_no_service_and_in_no_slice_is_an_authors() {
        assert!(stands_alone("app.slice", |_| false));
        for service in [POOLED_ENV, container::NONCE_ENV] {
            assert!(!stands_alone("app.slice", |name| name == service));
        }
        for parent in [
            "app-hgl_ai_builder_1_2.slice",
            "app-hgl_ai_author-hgl_ai_cap_1_0_2.slice",
        ] {
            assert!(!stands_alone(parent, |_| false), "{parent}");
        }
    }

    #[test]
    fn a_running_cap_gives_a_changed_weight_once_and_tries_a_failed_one_again() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");
        let set = |line: &str| std::fs::write(&file, format!("[cap]\n{line}\n")).unwrap();
        let mut slice = AuthorSlice::new(Some(file.clone()));
        let never = |weight: u32| -> bool { panic!("{weight} was given again") };
        assert!(slice.follow(|weight| weight == 25));
        assert!(slice.follow(never));
        set("author_cpu_weight = 60");
        assert!(!slice.follow(|_| false));
        assert!(slice.follow(|weight| weight == 60));
        assert!(slice.follow(never));
        // A bad value changes nothing.
        set("author_cpu_weight = 0");
        assert!(slice.follow(never));
    }

    #[test]
    fn a_smaller_weight_is_a_higher_nice_value() {
        let nice = [10_000, 100, 80, 50, 25, 1].map(nice_of);
        assert_eq!(nice, [0, 0, 1, 3, 6, 19]);
    }
}
