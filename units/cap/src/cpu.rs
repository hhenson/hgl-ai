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

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use crate::settings::{CapSettings, author_cpu_weight, author_weight_recheck};
use crate::{POOLED_ENV, PREFIX, SYSTEMCTL_WAIT, container};

/// Holds the slices of all author runs of a login.
const AUTHOR_SLICE: &str = "app-hgl_ai_author.slice";

/// Whether this cap runs for an author: in no other slice, and for neither the builder nor
/// the tester, which name each command that they start.
pub(crate) fn author_run() -> bool {
    let has = |name: &str| std::env::var_os(name).is_some();
    stands_alone(&container::parent_slice(), has)
}

fn stands_alone(parent: &str, has: impl Fn(&str) -> bool) -> bool {
    parent == "app.slice" && !has(POOLED_ENV) && !has(container::NONCE_ENV)
}

/// Keeps the weight of the common slice at the setting while a run in it lasts. Many caps do
/// so at once, so each goes by the weight that the slice has, not by what it gave itself. A
/// setting that cannot be read gives none, and the slice keeps what it has.
pub(crate) struct AuthorSlice {
    name: String,
    file: Option<PathBuf>,
    /// What this cap gave the slice last, once that is known to have worked. It counts where
    /// the slice's own weight cannot be read.
    given: Option<u32>,
    /// When to look again, counted from the start of the command.
    next: Duration,
    interval: Duration,
    /// The `systemctl` of the last look, which nothing waits for, and its weight.
    helper: Option<(Child, u32)>,
}

impl AuthorSlice {
    /// Give the common slice its weight before the command starts. Where that fails the run
    /// goes on: its slice is still in the common one.
    pub fn start() -> Self {
        Self::start_in(AUTHOR_SLICE, hgl_ai_kit::settings::default_path().ok())
    }

    fn start_in(name: &str, file: Option<PathBuf>) -> Self {
        let mut new = Self::new(name, file);
        match author_cpu_weight(new.file.as_deref()) {
            Ok(weight) if crate::run_quiet(&mut give(name, weight), SYSTEMCTL_WAIT) => {
                new.given = Some(weight);
            }
            Ok(_) => eprintln!("{PREFIX}: could not set the CPU weight of {name}"),
            Err(why) => {
                let kept = format!("{name} keeps its CPU weight");
                eprintln!("{PREFIX}: {kept}; [cap] author_cpu_weight is refused: {why}");
            }
        }
        new
    }

    fn new(name: &str, file: Option<PathBuf>) -> Self {
        let interval = author_weight_recheck(file.as_deref())
            .unwrap_or_else(|| CapSettings::default().author_weight_recheck);
        Self {
            name: name.to_owned(),
            file,
            given: None,
            next: interval,
            interval,
            helper: None,
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Follow a changed setting, so that it holds for the runs that have started too. The
    /// command has run for `elapsed`, and `group` is the cgroup of its slice. This is called
    /// between the checks of the command's limits, so it waits for no helper.
    pub fn recheck(&mut self, elapsed: Duration, group: Option<&Path>) {
        let name = self.name.clone();
        let shared = || author_weight(&name, group?);
        self.look(elapsed, shared, |weight| give(&name, weight));
    }

    /// Start the helper that `give` makes, where the slice needs another weight.
    fn look(
        &mut self,
        elapsed: Duration,
        shared: impl FnOnce() -> Option<u32>,
        give: impl FnOnce(u32) -> Command,
    ) {
        self.settle();
        if let Some(weight) = self.due(elapsed, shared) {
            let helper = give(weight).spawn();
            self.helper = helper.ok().map(|helper| (helper, weight));
        }
    }

    pub(crate) fn helper_pid(&self) -> Option<u32> {
        self.helper.as_ref().map(|(child, _)| child.id())
    }

    /// Only this owner collects the status, even when the subreaper sees the exit first.
    pub(crate) fn settle(&mut self) {
        let Some((helper, weight)) = &mut self.helper else {
            return;
        };
        let worked = match helper.try_wait() {
            Ok(None) => return,
            Ok(Some(status)) => status.success(),
            Err(_) => false,
        };
        self.given = worked.then_some(*weight);
        self.helper = None;
    }

    /// The weight to give now: the setting, where the slice's own, `shared`, is another. Each
    /// look first ends a helper that still runs, so that none brings an old weight later.
    fn due(&mut self, elapsed: Duration, shared: impl FnOnce() -> Option<u32>) -> Option<u32> {
        if elapsed < self.next {
            return None;
        }
        if let Some((late, _)) = &mut self.helper {
            // Keep ownership until reaped. Retry on the next supervisor pass without
            // holding up the command's limits or starting a competing update.
            let _ = late.kill();
            self.settle();
            if self.helper.is_some() {
                return None;
            }
        }
        if let Some(interval) = author_weight_recheck(self.file.as_deref()) {
            self.interval = interval;
        }
        self.next = elapsed.saturating_add(self.interval);
        let weight = author_cpu_weight(self.file.as_deref()).ok()?;
        if shared().or(self.given) == Some(weight) {
            return None;
        }
        // Until the helper is known to have worked, the slice may have either.
        self.given = None;
        Some(weight)
    }
}

impl Drop for AuthorSlice {
    fn drop(&mut self) {
        if let Some((mut child, _)) = self.helper.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// The weight that the kernel has for the common slice `name`, which holds the cgroup
/// `group`. `None` where that is not known.
fn author_weight(name: &str, group: &Path) -> Option<u32> {
    let common = group.parent().filter(|dir| dir.ends_with(name))?;
    let text = crate::read_limited(common.join("cpu.weight"), crate::SMALL_READ).ok()?;
    text.trim().parse().ok()
}

/// A runtime drop-in: it lasts until the next one, and at most until the host restarts.
fn give(name: &str, weight: u32) -> Command {
    let mut cmd = Command::new("systemctl");
    cmd.args(["--user", "set-property", "--runtime", name])
        .arg(format!("CPUWeight={weight}"))
        .env("XDG_RUNTIME_DIR", crate::runtime_dir())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

/// The nice value for an author run on macOS; `None` where this process has it already, or
/// runs for the builder or the tester.
#[cfg(target_os = "macos")]
pub(crate) fn author_nice() -> Option<libc::c_int> {
    if !author_run() {
        return None;
    }
    let file = hgl_ai_kit::settings::default_path().ok();
    let weight = author_cpu_weight(file.as_deref()).unwrap_or_else(|why| {
        let default = crate::settings::CapSettings::default().author_cpu_weight;
        eprintln!("{PREFIX}: [cap] author_cpu_weight counts as {default}; it is refused: {why}");
        default
    });
    let nice = nice_of(weight);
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
    fn a_running_cap_looks_at_the_setting_every_30_seconds() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");
        std::fs::write(&file, "[cap]\nauthor_cpu_weight = 60\n").unwrap();
        let mut slice = AuthorSlice::new("app-x.slice", Some(file));
        let mut at = |secs, shared| slice.due(Duration::from_secs(secs), || shared);
        assert_eq!(at(29, Some(40)), None);
        assert_eq!(at(30, Some(40)), Some(60));
        assert_eq!(at(59, Some(40)), None);
        // It did not take, or another cap changed it.
        assert_eq!(at(61, Some(40)), Some(60));
        assert_eq!(at(90, Some(40)), None);
        assert_eq!(at(91, Some(60)), None);
        // An unknown weight is given again until that is known to have worked.
        assert_eq!(at(121, None), Some(60));
        assert_eq!(at(151, None), Some(60));
        slice.given = Some(60);
        assert_eq!(slice.due(Duration::from_secs(181), || None), None);
    }

    #[test]
    fn the_host_selects_a_positive_weight_recheck_interval() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");
        let set = |interval: &str| {
            let text =
                format!("[cap]\nauthor_cpu_weight = 60\nauthor_weight_recheck = \"{interval}\"\n");
            std::fs::write(&file, text).unwrap();
            crate::settings::inspect(&file)
        };
        use crate::settings::SettingsLoad;
        assert!(
            matches!(set("10s"), SettingsLoad::Loaded(s) if s.author_weight_recheck == Duration::from_secs(10))
        );
        let mut slice = AuthorSlice::new("app-x.slice", Some(file.clone()));
        let mut at = |s| slice.due(Duration::from_secs(s), || Some(40));
        assert_eq!(
            [9, 10, 19, 20].map(&mut at),
            [None, Some(60), None, Some(60)]
        );
        assert!(matches!(set("0s"), SettingsLoad::Invalid(_)));
        assert_eq!(at(30), Some(60));
        assert!(matches!(set("5s"), SettingsLoad::Loaded(_)));
        assert_eq!([39, 40, 45].map(at), [None, Some(60), Some(60)]);
    }

    #[test]
    fn two_caps_bring_a_restored_setting_back_and_a_bad_one_gives_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");
        let set = |value: &str| {
            let text = format!("[cap]\nauthor_cpu_weight = {value}\n");
            std::fs::write(&file, text).unwrap();
        };
        let new = || AuthorSlice::new("app-x.slice", Some(file.clone()));
        let (mut old, mut late) = (new(), new());
        let mut shared = 100;
        let mut look = |slice: &mut AuthorSlice, minutes: u64| {
            let given = slice.due(Duration::from_secs(60 * minutes), || Some(shared));
            shared = given.unwrap_or(shared);
            shared
        };
        set("60");
        assert_eq!(look(&mut old, 1), 60);
        // The later cap knows no good value, and leaves the slice as it is.
        set("0");
        assert_eq!(look(&mut late, 1), 60);
        assert_eq!(look(&mut old, 2), 60);
        // It gives another one and ends; the older cap has given 60 before.
        set("25");
        assert_eq!(look(&mut late, 2), 25);
        set("60");
        assert_eq!(look(&mut old, 3), 60);
    }

    #[test]
    fn a_smaller_weight_is_a_higher_nice_value() {
        let nice = [10_000, 100, 80, 50, 25, 1].map(nice_of);
        assert_eq!(nice, [0, 0, 1, 3, 6, 19]);
    }

    crate::integration_items!("src_cpu_tests.rs");
}
