//! Memory and time caps for a command tree (docs/design.md §1, docs/roles.md ROLE-17).
//!
//! Two methods, chosen by [`Method::detect`]:
//!
//! - [`Method::Scope`] (Linux with a reachable user systemd): the command runs
//!   in a transient scope, `systemd-run --user --scope -p MemoryMax=SIZE
//!   -p MemorySwapMax=0 -p OOMPolicy=stop`, so the whole tree shares one
//!   limit. At the limit the kernel kills the largest process and systemd
//!   stops the rest; the kill count and peak come from the scope's cgroup. A
//!   SIGKILL death at the peak counts as the limit too, for a kill the
//!   counters do not show yet.
//! - [`Method::Rlimit`] (macOS, a sandbox, a bare ssh command): every process
//!   gets an address-space limit of SIZE (`setrlimit(RLIMIT_AS)`, unless
//!   [`CapSpec::address_limit`] is off, as sanitizer builds need), and a
//!   watchdog kills the tree when its sampled resident total passes SIZE.
//!
//! Nesting (Linux scopes): a bridge turn runs in a transient slice of its own
//! ([`CapCommand::slice`], `app-hgl_ai_turn_<id>.slice`, `MemoryMax=SIZE`), and the
//! command's environment names it in [`SLICE_ENV`]. A cap started inside the turn
//! (`hgl-ai cap` run by the agent) puts its scope in that slice, so its own limit and
//! the turn's both hold and the turn's reaper sees its processes. A scope's report file
//! goes to the command's `TMPDIR` (the task's `tmp/`), never to the bridge's.
//!
//! [`CapCommand::process_group`] starts the command as the leader of a process group of
//! its own; signals to the tree also go to the group, which reaches processes that left
//! the parent chain where nothing else finds them (macOS).
//!
//! A time limit works like `timeout -k GRACE N`: TERM to the whole tree, then
//! KILL after the grace. A run that reached a limit ends with status 137 or
//! 143, never with a status that passes for a finished run, and
//! [`CapOutcome::report`] says what happened.
//!
//! Before a run, the soft `RLIMIT_NOFILE` is raised to the hard limit (clamped to
//! the kernel's ceiling on macOS) so the tree inherits it: parallel steps exhaust a
//! 1024 login or service default long before the host's allowance ([`nofile`]).
//!
//! [`run`] is the blocking entry point of `hgl-ai cap`. Other crates wrap a
//! [`std::process::Command`] in a [`CapCommand`], [`spawn`](CapCommand::spawn)
//! it, and call the blocking [`CapChild::wait`] (from async code, inside
//! `spawn_blocking`); [`Stopper::stop`] ends a run early from any thread.
//! For Linux scopes, call [`set_scope_reporter`] with the cap executable before
//! starting commands, or provide the installed `cap` via `HGL_AI_CAP` or `PATH`.

include!("lib.rs");
