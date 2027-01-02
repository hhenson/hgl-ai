//! Host-wide admission of `hgl-ai cap` (hgl-ai#3051, docs/roles.md ROLE-17).
//!
//! A cap limits one command; nothing limited their sum. Before its command starts, a cap
//! takes a [`Share`] of the host: the sizes of all running caps and its own must stay
//! within [`Settings::total`], and available memory must be at least [`Settings::reserve`]
//! and [`Settings::start_percent`] of its size. Else it waits, the oldest first. Running
//! shares also sample and publish what they hold (`held` and running peak `most`) whenever
//! held memory moves by [`Settings::held_step`].
//!
//! On Linux, a share is an abstract Unix socket whose name says who holds how much. Every
//! user of the host sees it in `/proc/net/unix`, it needs no directory or permission, and
//! the kernel drops it with its process. Checks are made one at a time, under a socket too.
//! On macOS, when `[cap] shares_dir` is set in the host file, shares and the gate are
//! `flock` lock files in that directory, which the kernel also drops with their process.
//! When `shares_dir` is unset on macOS, admission is off.
//!
//! New (v2) shares use a new prefix (`hgl-ai-cap2/` on Linux, `.share` on macOS) and carry
//! version, limit, expectation, held memory, peak held memory and rank. New caps also read
//! legacy names (`hgl-ai-cap/` on Linux, `.lock` on macOS) and count them as before.
//!
//! A cap inside an admitted one takes no share and never waits, which could be for the
//! outer one: the outer cap's slice holds them all to its size ([`crate::run_admitted`]).
//! It holds a name for the outer cap's share, which so lasts until the last of them ends.
//! Where the outer cap has no slice, nothing holds them together once it ends: a cap
//! inside takes a share of its own at once, or is refused.
//!
//! A cap in another cap's sandbox can take no name ([`confined`]) and no way out of the
//! outer one, which stops all that is in it before it ends. So it takes no share and holds
//! none. On Linux, where it is in no slice of a cap with a share it is refused, as it would
//! need one.
//!
//! It fails closed: a figure that cannot be read is an error, never a free host. A signal
//! to this process ends a wait ([`crate::catch_signals`]).
//!
//! The operator's text is `ADMISSION.md`.
//!
//! The parts: `names` takes and lists the names, `entry` reads and writes a cap's,
//! `held` samples what a run holds into its share, `memory` has the host's figures,
//! `room` is the rule, and `ask` waits and joins.

mod ask;
mod entry;
pub(crate) mod held;
mod memory;
mod names;
mod room;
mod settings;
#[cfg(test)]
mod tests;

#[cfg(any(target_os = "macos", test))]
pub(crate) use ask::preview_nested_in;
#[cfg(any(target_os = "macos", test))]
pub(crate) use ask::read_shares_in;
#[cfg(target_os = "linux")]
pub(crate) use ask::read_shares_linux;
pub use ask::{AdmitError, Host, Inside, Nested, Share, WaitNotice, WaitWhy};
#[cfg(any(target_os = "macos", test))]
#[doc(hidden)]
pub use ask::{MacOsDecision, in_sandbox_share, macos_decision};
pub(crate) use ask::{PreviewNested, summarize_share_names};
#[cfg(target_os = "linux")]
pub use ask::{in_sandbox, in_sandbox_v3};
#[cfg(target_os = "linux")]
pub(crate) use ask::{preview_nested, unshared};
pub(crate) use memory::{available as host_available, host_ram};
pub use names::{SandboxAdmission, confined};
#[cfg(target_os = "macos")]
#[doc(hidden)]
pub use names::{confined_in, sandbox_admission};
pub use room::{
    Count, DEFAULT_ALONE_PERCENT, DEFAULT_ALONE_WAIT, DEFAULT_GROWTH_LARGEST_PERCENT,
    DEFAULT_GROWTH_PERCENT, DEFAULT_HELD_STEP, DEFAULT_HELD_STEP_MIB, DEFAULT_SMALL,
    DEFAULT_SMALL_MIB, Settings,
};
pub(crate) use room::{SharesSummary, tenths};
#[cfg(any(target_os = "macos", test))]
#[doc(hidden)]
pub use settings::SharesDir;
pub use settings::host_settings;
pub(crate) use settings::inspect_settings;
#[cfg(target_os = "macos")]
#[doc(hidden)]
pub use settings::shares_dir;
