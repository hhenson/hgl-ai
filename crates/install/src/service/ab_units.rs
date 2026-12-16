//! User-manager state for the Linux services with two units, the bridge's and the
//! builder's (hgl-ai#1122): the incoming unit signals readiness, the outgoing one drains
//! on SIGHUP and exits.

use std::time::Duration;

use super::*;

const RETIREMENT: &str = "90-hgl-ai-retirement.conf";

/// The services installed as two alternating units on Linux.
pub(super) fn paired(s: Service) -> bool {
    matches!(s, Service::Bridge | Service::Builder)
}

/// Where `hgl-ai <short> ...` reports a handover in progress.
pub(super) fn status_hint(s: Service) -> &'static str {
    match s {
        Service::Builder => "`hgl-ai builder list`",
        _ => "`hgl-ai bridge status`",
    }
}

/// One of a pair: the first unit or daemon, or the `-next` one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    A,
    B,
}

impl Slot {
    /// `a` or `b`, as the selection file and `builder run --launchd-slot` write it.
    pub fn letter(self) -> &'static str {
        match self {
            Self::A => "a",
            Self::B => "b",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "a" => Some(Self::A),
            "b" => Some(Self::B),
            _ => None,
        }
    }

    /// `hgl-ai-<short>.service` or `hgl-ai-<short>-next.service`.
    pub(crate) fn name(self, s: Service) -> String {
        match self {
            Self::A => s.unit(),
            Self::B => format!("hgl-ai-{}-next.service", s.short()),
        }
    }

    pub fn other(self) -> Self {
        match self {
            Self::A => Self::B,
            Self::B => Self::A,
        }
    }

    fn path(self, sys: &dyn System, s: Service) -> PathBuf {
        unit_path(sys, s).with_file_name(self.name(s))
    }

    fn dropins(self, sys: &dyn System, s: Service) -> PathBuf {
        self.path(sys, s)
            .with_file_name(format!("{}.d", self.name(s)))
    }

    fn retirement_override(self, sys: &dyn System, s: Service) -> PathBuf {
        self.dropins(sys, s).join(RETIREMENT)
    }

    /// The operator's drop-ins: every `*.conf` but the retirement override, by name.
    fn operator_dropins(self, sys: &dyn System, s: Service) -> Result<Vec<String>> {
        let dir = self.dropins(sys, s);
        Ok(sys
            .list_dir(&dir)
            .map_err(io_at(&dir))?
            .into_iter()
            .filter(|f| f.ends_with(".conf") && f != RETIREMENT)
            .collect())
    }

    fn status(self, sys: &dyn System, s: Service) -> Result<String> {
        let name = self.name(s);
        let out = sys.query(&user_systemctl(sys, &["is-active", &name]));
        let state = out.as_ref().map(|o| o.stdout.trim()).unwrap_or_default();
        match state {
            "active" | "inactive" | "failed" | "activating" | "deactivating" | "maintenance"
            | "reloading" | "refreshing" => Ok(state.to_owned()),
            _ if !sys.exists(&self.path(sys, s)) => Ok("inactive".into()),
            _ => Err(other(format!("could not determine the state of {name}"))),
        }
    }

    fn ready(self, sys: &dyn System, s: Service) -> Result<bool> {
        Ok(matches!(
            self.status(sys, s)?.as_str(),
            "active" | "reloading" | "refreshing"
        ))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Selection {
    Legacy,
    Active(Slot),
    /// The incumbent is selected until its replacement signals readiness.
    Starting(Slot),
    /// The replacement was ready. Finish retiring the other slot on retry.
    Switching(Slot),
}

fn selection_path(sys: &dyn System, s: Service) -> PathBuf {
    unit_path(sys, s).with_file_name(format!("hgl-ai-{}.slot", s.short()))
}

impl Selection {
    pub(super) fn read(sys: &dyn System, s: Service) -> Result<Self> {
        let path = selection_path(sys, s);
        match sys.read_to_string(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::Legacy),
            Err(e) => Err(io_at(&path)(e)),
            Ok(text) => Self::parse(&text)
                .ok_or_else(|| other(format!("invalid {} unit selection", s.short()))),
        }
    }

    /// `a`, `b`, `start a|b` or `switch a|b` (the macOS builder's journal has the same).
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        if let Some(slot) = text.strip_prefix("start ") {
            return Slot::parse(slot).map(Self::Starting);
        }
        if let Some(slot) = text.strip_prefix("switch ") {
            return Slot::parse(slot).map(Self::Switching);
        }
        Slot::parse(text).map(Self::Active)
    }

    fn write(self, sys: &dyn System, s: Service) -> Result<()> {
        let value = match self {
            Self::Active(Slot::A) => "a\n",
            Self::Active(Slot::B) => "b\n",
            Self::Starting(Slot::A) => "start a\n",
            Self::Starting(Slot::B) => "start b\n",
            Self::Switching(Slot::A) => "switch a\n",
            Self::Switching(Slot::B) => "switch b\n",
            Self::Legacy => unreachable!(),
        };
        let path = selection_path(sys, s);
        sys.write(&path, value.as_bytes(), 0o600)
            .map_err(io_at(&path))
    }

    pub(crate) fn slot(self) -> Slot {
        match self {
            Self::Legacy => Slot::A,
            Self::Starting(replacement) => replacement.other(),
            Self::Active(slot) | Self::Switching(slot) => slot,
        }
    }
}

pub(super) fn selected(sys: &dyn System, s: Service) -> Result<Slot> {
    Ok(Selection::read(sys, s)?.slot())
}

/// The slot that serves while the selection names the other, idle one (hgl-ai#1195): a
/// restore script started the unselected unit by hand. A selected slot that is stopping
/// counts as idle: a start would queue behind its stop and run beside the serving slot.
/// `None` while the selected slot is starting or running, or when the other slot is not
/// running: two running slots are a handover, never a mismatch.
pub(super) fn running_mismatch(sys: &dyn System, s: Service) -> Result<Option<Slot>> {
    mismatch_of(sys, s, Selection::read(sys, s)?)
}

fn mismatch_of(sys: &dyn System, s: Service, selection: Selection) -> Result<Option<Slot>> {
    let selected = selection.slot();
    let idle = matches!(
        selected.status(sys, s)?.as_str(),
        "inactive" | "failed" | "deactivating"
    );
    let running = selected.other();
    Ok((idle && running.status(sys, s)? == "active").then_some(running))
}

pub(super) fn slot_mismatch(sys: &dyn System, s: Service, running: Slot) -> SlotMismatch {
    let pid = main_pid(sys, s, running);
    SlotMismatch {
        running: match pid {
            Some(pid) => format!("{}, PID {pid}", running.name(s)),
            None => running.name(s),
        },
        running_pid: pid,
        selected: running.other().name(s),
    }
}

/// Select the slot that serves when the selection names the idle one, so no second unit
/// starts beside it: enable the running slot and keep the other from starting at boot.
/// Returns `selection` itself when there is no mismatch, and the adopted one otherwise;
/// callers carry it on, as a dry run persists nothing to re-read. A journaled handover is
/// [`recover`]'s, not this.
fn adopt_running(sys: &dyn System, s: Service, selection: Selection) -> Result<Selection> {
    if matches!(selection, Selection::Starting(_) | Selection::Switching(_)) {
        return Ok(selection);
    }
    let Some(running) = mismatch_of(sys, s, selection)? else {
        return Ok(selection);
    };
    sys.say(&format!(
        "{short}: {} is running but {} was selected; selecting {}",
        running.name(s),
        running.other().name(s),
        running.name(s),
        short = s.short(),
    ));
    let adopted = Selection::Active(running);
    adopted.write(sys, s)?;
    // A slot retired by an earlier handover keeps its `Restart=no` override: lift it, so
    // the serving unit restarts after a crash again.
    let retirement = running.retirement_override(sys, s);
    if sys.exists(&retirement) {
        sys.remove_file(&retirement).map_err(io_at(&retirement))?;
        command(sys, &["daemon-reload"])?;
    }
    command(sys, &["enable", &running.name(s)])?;
    disable_standby(sys, s, running.other())?;
    Ok(adopted)
}

/// Start the selected unit of `s` and nothing else (`hgl-ai client start`): under the
/// install lock, finish or undo a journaled handover, adopt a running unselected slot
/// (hgl-ai#1195), then start the selected unit if it is not already running.
pub(super) fn start(sys: &dyn System, s: Service) -> Result<()> {
    let _lock = lock(sys, s)?;
    let (selection, _) = settle(sys, s)?;
    command(sys, &["start", &selection.slot().name(s)])
}

/// Serialize changes to this user's units of `s`, including the client config that will
/// be read by the replacement. The file is just a local manager lock.
pub(super) fn lock(sys: &dyn System, s: Service) -> Result<Option<BridgeInstallGuard>> {
    if sys.dry_run() || sys.env().os != Os::Linux {
        return Ok(None);
    }
    let path = unit_path(sys, s).with_file_name(format!("hgl-ai-{}.install.lock", s.short()));
    sys.mkdir(path.parent().expect("unit directory"))
        .map_err(io_at(&path))?;
    // A shared lock permits independent builder and bridge operations, but
    // fences the deployer's final admission and D2 switch on the same inode.
    let exe = &sys.env().exe;
    let generation = sys.service_executable().map_err(io_at(exe))?;
    if let Some(file) = &generation {
        file.try_lock_shared().map_err(|e| io_at(exe)(e.into()))?;
    }
    let mut guard = lock_file(&path)?;
    guard.generation = generation;
    Ok(Some(guard))
}

fn command(sys: &dyn System, args: &[&str]) -> Result<()> {
    run_ok(sys, &user_systemctl(sys, args)).map(drop)
}

/// Whether `standby` is stopping with no retirement override: not an outgoing unit
/// draining, but the slot an adoption passed over (hgl-ai#1195). A start would queue
/// behind its stop, so an install waits for it, saying so.
fn only_stopping(sys: &dyn System, s: Service, standby: Slot, state: &str) -> bool {
    state == "deactivating" && !sys.exists(&standby.retirement_override(sys, s))
}

/// Whether the standby unit of `s` is still running: an outgoing process draining.
fn in_progress(sys: &dyn System, s: Service, selection: Selection) -> Result<bool> {
    Ok(match selection {
        Selection::Starting(_) | Selection::Switching(_) => true,
        selected => {
            let standby = selected.slot().other();
            let state = standby.status(sys, s)?;
            matches!(
                state.as_str(),
                "active" | "reloading" | "deactivating" | "refreshing"
            ) && !only_stopping(sys, s, standby, &state)
        }
    })
}

/// Under the install lock: finish or undo a handover an interrupted install journaled
/// (as [`prepare`] does, without refusing), then whether an outgoing unit still drains
/// (hgl-ai#1194's wait and hgl-ai#1195's adoption both settle here).
pub(super) fn recover(sys: &dyn System, s: Service) -> Result<bool> {
    settle(sys, s).map(|(_, draining)| draining)
}

/// How often a wait looks again at the outgoing unit.
const WAIT_POLL: Duration = Duration::from_secs(2);

/// Under the install lock, after [`recover`]: while the outgoing unit of `s` drains,
/// report its PID and the host's open turns (`work_root`; the builder has none) and
/// wait; at `deadline`, fail, having changed nothing (hgl-ai#1194).
pub(super) async fn wait_drained(
    sys: &dyn System,
    s: Service,
    deadline: tokio::time::Instant,
    work_root: Option<&Path>,
) -> Result<()> {
    let mut seen: Option<(Option<u32>, usize)> = None;
    loop {
        if !in_progress(sys, s, Selection::read(sys, s)?)? {
            sys.say(&format!("the outgoing {} exited", s.short()));
            return Ok(());
        }
        let outgoing = Selection::read(sys, s)?.slot().other();
        let pid = main_pid(sys, s, outgoing);
        let who = match pid {
            Some(pid) => format!("{} (PID {pid})", outgoing.name(s)),
            None => outgoing.name(s),
        };
        let turns = work_root.map(open_turns).unwrap_or(0);
        if seen != Some((pid, turns)) {
            seen = Some((pid, turns));
            let open = if work_root.is_some() {
                format!("; {turns} open turn{}", if turns == 1 { "" } else { "s" })
            } else {
                String::new()
            };
            sys.say(&format!("waiting for {who} to exit{open} (--wait)"));
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err(other(format!(
                "timed out waiting for {who} to exit; nothing was installed \
                 (rerun with a longer `--wait=DURATION`)",
            )));
        }
        // The last look ends at the deadline, never past it.
        tokio::time::sleep(WAIT_POLL.min(deadline.saturating_duration_since(now))).await;
    }
}

/// The host's open turns, including strays whose checkouts are gone.
/// Resolve the configured work root like the bridge. The scan is read-only,
/// skips linked children and counts missing or unreadable paths as free.
#[cfg(not(unix))]
fn open_turns(_work_root: &Path) -> usize {
    0
}

#[cfg(unix)]
fn open_turns(work_root: &Path) -> usize {
    let Ok(root) = work_root.canonicalize() else {
        return 0;
    };
    stable_open_turns(&root) + legacy_open_turns(&root)
}

/// During the first handover the outgoing bridge still uses in-tree locks.
#[cfg(unix)]
fn legacy_open_turns(work_root: &Path) -> usize {
    let dir = |e: &std::fs::DirEntry| e.file_type().is_ok_and(|t| t.is_dir());
    let mut count = 0;
    if let Ok(seats) = std::fs::read_dir(work_root) {
        for seat in seats.flatten().filter(dir) {
            let Ok(tasks) = std::fs::read_dir(seat.path()) else {
                continue;
            };
            for task in tasks.flatten().filter(dir) {
                if held(&task.path().join("turn.lock")) {
                    count += 1;
                }
            }
        }
    }
    count
}

#[cfg(unix)]
fn stable_open_turns(work_root: &Path) -> usize {
    let dir = hgl_ai_config::work_locks::path(work_root);
    let real_dir = |p: &Path| p.symlink_metadata().is_ok_and(|m| m.is_dir());
    if !dir.parent().is_some_and(real_dir) || !real_dir(&dir) {
        return 0;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            hgl_ai_config::work_locks::is_turn_lock(&name)
                && entry.file_type().is_ok_and(|t| t.is_file())
                && held(&entry.path())
        })
        .count()
}

/// Whether another process holds an exclusive lock on `path`. Read-only: nothing is
/// created or followed through a link; an error (a missing file, a replacement) counts
/// as free.
#[cfg(unix)]
fn held(path: &Path) -> bool {
    use std::os::unix::fs::OpenOptionsExt as _;
    let Ok(f) = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    else {
        return false;
    };
    f.metadata().is_ok_and(|m| m.is_file())
        && matches!(f.try_lock(), Err(std::fs::TryLockError::WouldBlock))
}

/// [`recover`], and the selection in force afterwards: a dry run persists nothing, so
/// the caller must not read it back.
fn settle(sys: &dyn System, s: Service) -> Result<(Selection, bool)> {
    let mut selection = Selection::read(sys, s)?;
    if let Selection::Starting(slot) | Selection::Switching(slot) = selection {
        let retirement = slot.other().retirement_override(sys, s);
        if !sys.exists(&retirement) && !slot.ready(sys, s)? {
            selection = abandon_start(sys, s, slot)?;
        } else {
            if !sys.dry_run() {
                Selection::Switching(slot).write(sys, s)?;
                complete_switch(sys, s, slot)?;
            }
            selection = Selection::Active(slot);
        }
    }
    selection = adopt_running(sys, s, selection)?;
    let draining = in_progress(sys, s, selection)?;
    Ok((selection, draining))
}

pub(super) fn prepare(sys: &dyn System, s: Service) -> Result<Selection> {
    match Selection::read(sys, s)? {
        Selection::Starting(slot) | Selection::Switching(slot) => {
            let retirement = slot.other().retirement_override(sys, s);
            if !sys.exists(&retirement) && !slot.ready(sys, s)? {
                // The outgoing unit could not have received HUP yet. This also
                // recovers an older journal that wrote "switch" before start.
                return abandon_start(sys, s, slot);
            }
            if !sys.dry_run() {
                Selection::Switching(slot).write(sys, s)?;
                complete_switch(sys, s, slot)?;
            }
            // A process that hands itself over (a replaced binary, hgl-ai#1136) can exit on
            // its own SIGHUP before it records the switch: then the handover is over, not
            // interrupted (hgl-ai#1530).
            let outgoing = slot.other();
            let state = outgoing.status(sys, s)?;
            if matches!(state.as_str(), "inactive" | "failed") {
                sys.say(&format!(
                    "{short}: the last handover, to {}, had finished ({} is {state}); recorded it",
                    slot.name(s),
                    outgoing.name(s),
                    short = s.short(),
                ));
                return Ok(Selection::Active(slot));
            }
            Err(other(format!(
                "previous {short} installation was interrupted during handover: {} runs and the outgoing {} is {state}; check {} and retry the install once the outgoing {short} exits, or rerun the install with `--wait[=DURATION]` to wait for it",
                slot.name(s),
                outgoing.name(s),
                status_hint(s),
                short = s.short(),
            )))
        }
        selected => {
            let adopted = adopt_running(sys, s, selected)?;
            if adopted != selected {
                return Ok(adopted);
            }
            let standby = selected.slot().other();
            let state = standby.status(sys, s)?;
            // The adoption stays; the install retries once the passed-over slot stopped.
            if only_stopping(sys, s, standby, &state) {
                return Err(other(format!(
                    "{} is still stopping; retry the install once it has stopped ({})",
                    standby.name(s),
                    status_hint(s),
                )));
            }
            if matches!(
                state.as_str(),
                "active" | "reloading" | "deactivating" | "refreshing"
            ) {
                return Err(other(format!(
                    "{short} handover is in progress; retry the install once the outgoing {short} exits ({}), or rerun the install with `--wait[=DURATION]` to wait for it",
                    status_hint(s),
                    short = s.short(),
                )));
            }
            Ok(selected)
        }
    }
}

fn abandon_start(sys: &dyn System, s: Service, replacement: Slot) -> Result<Selection> {
    // Cancel any queued restart of the failed replacement before allowing new
    // configuration. The incumbent has kept serving throughout this phase.
    disable_standby(sys, s, replacement)?;
    let incumbent = Selection::Active(replacement.other());
    incumbent.write(sys, s)?;
    Ok(incumbent)
}

fn disable_standby(sys: &dyn System, s: Service, slot: Slot) -> Result<()> {
    if sys.exists(&slot.path(sys, s)) {
        command(sys, &["disable", "--now", &slot.name(s)])?;
    }
    Ok(())
}

fn write_unit(sys: &dyn System, s: Service, unit: &str, slot: Slot, reload: bool) -> Result<()> {
    let retirement = slot.retirement_override(sys, s);
    sys.remove_file(&retirement).map_err(io_at(&retirement))?;
    let path = slot.path(sys, s);
    let unit = if reload {
        unit.to_owned()
    } else {
        unit.replace(HANDOVER_RELOAD, "")
    };
    sys.write(&path, unit.as_bytes(), 0o644)
        .map_err(io_at(&path))
}

/// Copy the operator's drop-ins of `from` (a `toolchain.conf` that extends `PATH`, an
/// `Environment=` naming an SDK) onto `to`, replacing those of the same name, so a
/// handover keeps them (hgl-ai#713). Others on `to` are kept and named; `doctor` warns
/// while the bridge slots' environments differ.
fn carry_dropins(sys: &dyn System, s: Service, from: Slot, to: Slot) -> Result<()> {
    let carried = from.operator_dropins(sys, s)?;
    for name in &carried {
        let src = from.dropins(sys, s).join(name);
        let dst = to.dropins(sys, s).join(name);
        let data = sys.read(&src).map_err(io_at(&src))?;
        let mode = sys.mode(&src).unwrap_or(0o644);
        sys.write(&dst, &data, mode).map_err(io_at(&dst))?;
    }
    if !carried.is_empty() {
        sys.say(&format!(
            "carried drop-ins {} from {} to {}",
            carried.join(", "),
            from.name(s),
            to.name(s)
        ));
    }
    let kept: Vec<_> = to
        .operator_dropins(sys, s)?
        .into_iter()
        .filter(|f| !carried.contains(f))
        .collect();
    if !kept.is_empty() {
        sys.say(&format!(
            "kept drop-ins {} of {}, which {} lacks; remove them there if they are stale",
            kept.join(", "),
            to.name(s),
            from.name(s)
        ));
    }
    Ok(())
}

/// The environment each slot's drop-ins set; `None` unless both units exist. Each install
/// rewrites the standby unit itself, so the drop-ins are what a handover can lose.
pub(crate) fn slot_environments(
    sys: &dyn System,
    s: Service,
) -> Option<[(String, std::collections::BTreeMap<String, String>); 2]> {
    let env = |slot: Slot| {
        Some((
            slot.name(s),
            systemd_environment(sys, &slot.path(sys, s), true)?,
        ))
    };
    Some([env(Slot::A)?, env(Slot::B)?])
}

pub(super) fn install(sys: &dyn System, spec: &Spec) -> Result<()> {
    install_unit(sys, spec.service, &render_systemd(spec))
}

/// Start the other unit with the selected one's own unit file and drop-ins, and hand
/// over to it: a configuration change with no new unit (`hgl-ai builder handover`).
pub(super) fn handover(sys: &dyn System, s: Service) -> Result<()> {
    match Selection::read(sys, s)? {
        Selection::Legacy if running_mismatch(sys, s)?.is_none() => {
            return Err(other(format!(
                "this {short} was installed without a second unit; reinstall it (`hgl-ai client install`) to enable handover",
                short = s.short()
            )));
        }
        _ => {}
    }
    // A journaled handover is finished (or undone) first, or refused while its outgoing
    // unit still runs; a running unselected slot is adopted. Then the selected slot is
    // the one handed over (hgl-ai#1530).
    let Selection::Active(slot) = prepare(sys, s)? else {
        return Err(other(format!("no {} slot is selected", s.short())));
    };
    if slot.status(sys, s)? != "active" {
        return Err(other(format!(
            "{} is not running; start it (`hgl-ai client start`) instead",
            slot.name(s),
        )));
    }
    let path = slot.path(sys, s);
    let unit = sys.read_to_string(&path).map_err(io_at(&path))?;
    install_unit(sys, s, &unit)
}

/// The running `s` as process `pid` saw its binary replaced (hgl-ai#1136): start the
/// standby slot with the selected slot's own unit and drop-ins, so the new binary takes
/// over as an install's handover would, then retire this slot with SIGHUP. Refused,
/// changing nothing, unless `pid` is the selected slot's active main process and the
/// standby is idle; the caller then restarts in place. Called under the install lock.
pub(super) fn hand_over(sys: &dyn System, s: Service, pid: u32) -> Result<()> {
    let Selection::Active(slot) = prepare(sys, s)? else {
        return Err(other(format!("no {} slot is selected", s.short())));
    };
    if slot.status(sys, s)? != "active" || main_pid(sys, s, slot) != Some(pid) {
        return Err(other(format!(
            "this {} is not the running {}",
            s.short(),
            slot.name(s)
        )));
    }
    let path = slot.path(sys, s);
    let unit = sys.read_to_string(&path).map_err(io_at(&path))?;
    sys.say(&format!(
        "binary replaced: handing {} over to {}",
        slot.name(s),
        slot.other().name(s)
    ));
    install_unit(sys, s, &unit)
}

fn main_pid(sys: &dyn System, s: Service, slot: Slot) -> Option<u32> {
    sys.query(&user_systemctl(
        sys,
        &["show", "--property=MainPID", "--value", &slot.name(s)],
    ))
    .ok()
    .filter(|o| o.ok())
    .and_then(|o| o.stdout.trim().parse::<u32>().ok())
    .filter(|pid| *pid > 0)
}

fn install_unit(sys: &dyn System, s: Service, unit: &str) -> Result<()> {
    let selection = prepare(sys, s)?;
    let slot = selection.slot();
    let standby = slot.other();
    disable_standby(sys, s, standby)?;
    if matches!(selection, Selection::Active(_)) && slot.status(sys, s)? == "active" {
        carry_dropins(sys, s, slot, standby)?;
        write_unit(sys, s, unit, standby, true)?;
        command(sys, &["daemon-reload"])?;
        Selection::Starting(standby).write(sys, s)?;
        if let Err(e) = command(sys, &["start", &standby.name(s)]) {
            // A manager reply can be lost after the replacement is already live.
            // Keep the journal in that case so recovery leaves its turns alone.
            if !standby.ready(sys, s)? {
                abandon_start(sys, s, standby)?;
            }
            return Err(e);
        }
        Selection::Switching(standby).write(sys, s)?;
        complete_switch(sys, s, standby)?;
        sys.say(&format!(
            "{}: handed over to {}; the outgoing one finishes its work",
            s.short(),
            standby.name(s)
        ));
        return Ok(());
    }

    let known = matches!(selection, Selection::Active(_));
    write_unit(sys, s, unit, slot, known)?;
    command(sys, &["daemon-reload"])?;
    command(sys, &["enable", &slot.name(s)])?;
    command(sys, &["restart", &slot.name(s)])?;
    if !known {
        // An interrupted legacy restart must never make the old process HUP-eligible.
        Selection::Active(slot).write(sys, s)?;
        write_unit(sys, s, unit, slot, true)?;
        command(sys, &["daemon-reload"])?;
    }
    Ok(())
}

fn complete_switch(sys: &dyn System, s: Service, replacement: Slot) -> Result<()> {
    let old = replacement.other();
    let (new_name, old_name) = (replacement.name(s), old.name(s));
    // Each command is safe to replay from the recorded choice. Only a journaled
    // replacement can take this path. New installs during a drain are refused.
    command(sys, &["enable", &new_name])?;
    let retirement = old.retirement_override(sys, s);
    sys.write(&retirement, b"[Service]\nRestart=no\n", 0o644)
        .map_err(io_at(&retirement))?;
    command(sys, &["daemon-reload"])?;
    if !sys.dry_run() {
        let restart = sys.query(&user_systemctl(
            sys,
            &["show", "--property=Restart", "--value", &old_name],
        ));
        if !restart.is_ok_and(|o| o.ok() && o.stdout.trim() == "no") {
            return Err(other(format!(
                "could not confirm automatic restarts are disabled for {old_name}"
            )));
        }
    }
    command(sys, &["disable", &old_name])?;
    if old.status(sys, s)? == "active" {
        let sent = command(
            sys,
            &["kill", "--kill-whom=main", "--signal=HUP", &old_name],
        );
        if sent.is_err() && !matches!(old.status(sys, s)?.as_str(), "inactive" | "failed") {
            sent?;
        }
    } else {
        command(sys, &["stop", &old_name])?;
    }
    Selection::Active(replacement).write(sys, s)
}

pub(super) fn stop(sys: &dyn System, s: Service) -> Result<()> {
    let _lock = lock(sys, s)?;
    if sys.exists(&Slot::B.path(sys, s)) {
        command(sys, &["stop", &Slot::A.name(s), &Slot::B.name(s)])
    } else {
        command(sys, &["stop", &Slot::A.name(s)])
    }
}

pub(super) fn uninstall(sys: &dyn System, s: Service) -> Result<()> {
    let _lock = lock(sys, s)?;
    for slot in [Slot::A, Slot::B] {
        let path = slot.path(sys, s);
        if sys.exists(&path) {
            let _ = command(sys, &["disable", "--now", &slot.name(s)]);
            sys.remove_file(&path).map_err(io_at(&path))?;
        }
        let retirement = slot.retirement_override(sys, s);
        sys.remove_file(&retirement).map_err(io_at(&retirement))?;
    }
    let path = selection_path(sys, s);
    sys.remove_file(&path).map_err(io_at(&path))?;
    command(sys, &["daemon-reload"])
}

/// The main PID of the selected unit of `s`, where the manager reports one.
pub(super) fn running_pid(sys: &dyn System, s: Service) -> Result<Option<u32>> {
    Ok(main_pid(sys, s, selected(sys, s)?))
}

/// The selected unit and its process: `<unit>, PID <pid>`.
pub(super) fn running_unit(sys: &dyn System, s: Service) -> Result<String> {
    let slot = selected(sys, s)?;
    let name = slot.name(s);
    let pid = main_pid(sys, s, slot);
    Ok(match pid {
        Some(pid) => format!("{name}, PID {pid}"),
        None => name,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Output;
    use crate::sys::fake::Fake;

    const S: Service = Service::Bridge;
    const FIRST: &str = "hgl-ai-bridge.service";
    const NEXT: &str = "hgl-ai-bridge-next.service";
    const SELECTION: &str = "hgl-ai-bridge.slot";

    fn spec() -> Spec {
        Spec {
            service: Service::Bridge,
            program: PathBuf::from("/usr/bin/hgl-ai"),
            args: vec!["bridge".into(), "run".into()],
            env: vec![("PATH".into(), "/usr/bin".into())],
            log: None,
        }
    }

    fn status(sys: &Fake, first: &'static str, next: &'static str) {
        sys.on(move |cmd| {
            let state = match cmd.line().as_str() {
                "systemctl --user is-active hgl-ai-bridge.service" => first,
                "systemctl --user is-active hgl-ai-bridge-next.service" => next,
                line if line.starts_with("systemctl --user show --property=Restart --value ") => {
                    "no"
                }
                _ => "",
            };
            Output::success(state)
        });
    }

    #[test]
    fn interrupted_migration_never_signals_the_legacy_process() {
        let dir = tempfile::tempdir().unwrap();
        let sys = Fake::new(dir.path(), Os::Linux);
        let unit = Slot::A.path(&sys, S);
        let path = unit.with_file_name(SELECTION);
        // A previously written on-disk reload command does not prove the running
        // legacy bridge can handle HUP.
        sys.write(&unit, HANDOVER_RELOAD.as_bytes(), 0o644).unwrap();
        let checked_unit = unit.clone();
        sys.on(move |cmd| {
            let line = cmd.line();
            if line == format!("systemctl --user is-active {NEXT}") {
                return Output::success("inactive");
            }
            if line == format!("systemctl --user restart {FIRST}") {
                assert!(
                    !std::fs::read_to_string(&checked_unit)
                        .unwrap()
                        .contains(HANDOVER_RELOAD)
                );
                return Output::failure(1, "interrupted");
            }
            Output::success("")
        });
        assert!(install(&sys, &spec()).is_err());
        assert!(!sys.exists(&path));
        status(&sys, "active", "inactive");
        sys.cmds.borrow_mut().clear();
        install(&sys, &spec()).unwrap();
        assert_eq!(sys.read_to_string(&path).unwrap(), "a\n");
        assert!(sys.read_to_string(&unit).unwrap().contains(HANDOVER_RELOAD));
        assert_eq!(
            sys.runs()
                .iter()
                .filter(|c| c.contains(" restart "))
                .count(),
            1
        );
        assert!(!sys.runs().iter().any(|c| c.contains("--signal=HUP")));
    }

    #[test]
    fn the_recorded_slot_controls_install_start_restart_and_hint() {
        let dir = tempfile::tempdir().unwrap();
        let sys = Fake::new(dir.path(), Os::Linux);
        Selection::Active(Slot::A).write(&sys, S).unwrap();
        sys.write(&Slot::A.path(&sys, S), b"old", 0o644).unwrap();
        for slot in [Slot::A, Slot::B] {
            let old = slot.name(S);
            let new = slot.other().name(S);
            match slot {
                Slot::A => status(&sys, "active", "inactive"),
                Slot::B => status(&sys, "inactive", "active"),
            }
            sys.cmds.borrow_mut().clear();
            install(&sys, &spec()).unwrap();
            let runs = sys.runs();
            assert!(runs.contains(&format!("systemctl --user start {new}")));
            assert!(runs.contains(&format!("systemctl --user enable {new}")));
            assert!(runs.contains(&format!("systemctl --user disable {old}")));
            assert!(runs.contains(&format!(
                "systemctl --user kill --kill-whom=main --signal=HUP {old}"
            )));
            assert_eq!(selected(&sys, S).unwrap().name(S), new);

            status(&sys, "active", "active");
            sys.cmds.borrow_mut().clear();
            assert!(
                install(&sys, &spec())
                    .unwrap_err()
                    .to_string()
                    .contains("in progress")
            );
            assert!(sys.runs().is_empty());
            start(&sys, Service::Bridge).unwrap();
            restart(&sys, Service::Bridge).unwrap();
            assert_eq!(
                start_hint(&sys, Service::Bridge),
                format!("systemctl --user start {new}")
            );
            assert_eq!(
                sys.runs(),
                [
                    format!("systemctl --user start {new}"),
                    format!("systemctl --user restart {new}")
                ]
            );
        }
    }

    fn runs_start(sys: &Fake, unit: &str) -> bool {
        sys.runs()
            .contains(&format!("systemctl --user start {unit}"))
    }

    /// hgl-ai#1195: the state matrix, selected slot x which units run, for both services'
    /// pairs. Only "selected idle, other running" is a mismatch; two running is a handover.
    #[test]
    fn running_mismatch_is_only_an_idle_selected_slot_beside_a_running_other() {
        for (s, first, next) in [
            (S, FIRST, NEXT),
            (
                Service::Builder,
                "hgl-ai-builder.service",
                "hgl-ai-builder-next.service",
            ),
        ] {
            for selected_slot in [Slot::A, Slot::B] {
                for (a, b) in [
                    ("inactive", "inactive"),
                    ("active", "inactive"),
                    ("inactive", "active"),
                    ("active", "active"),
                    ("failed", "active"),
                    ("active", "failed"),
                    ("activating", "active"),
                    ("deactivating", "active"),
                    ("active", "deactivating"),
                    ("deactivating", "inactive"),
                ] {
                    let dir = tempfile::tempdir().unwrap();
                    let sys = Fake::new(dir.path(), Os::Linux);
                    Selection::Active(selected_slot).write(&sys, s).unwrap();
                    let (a, b) = (a.to_owned(), b.to_owned());
                    sys.on(move |cmd| {
                        let line = cmd.line();
                        let state = if line == format!("systemctl --user is-active {first}") {
                            &a
                        } else if line == format!("systemctl --user is-active {next}") {
                            &b
                        } else {
                            ""
                        };
                        Output::success(state)
                    });
                    let state_of = |slot: Slot| slot.status(&sys, s).unwrap();
                    let selected_state = state_of(selected_slot);
                    let other_state = state_of(selected_slot.other());
                    let expected = (matches!(
                        selected_state.as_str(),
                        "inactive" | "failed" | "deactivating"
                    ) && other_state == "active")
                        .then_some(selected_slot.other());
                    assert_eq!(
                        running_mismatch(&sys, s).unwrap(),
                        expected,
                        "{s:?} selected {selected_slot:?}: {selected_state}/{other_state}"
                    );
                }
            }
        }
    }

    /// hgl-ai#1195: `client start` starts the selected unit, or adopts the running other
    /// one and starts nothing, in every state of the matrix; never both units.
    #[test]
    fn start_adopts_a_running_unselected_slot_and_never_starts_a_second() {
        for selected_slot in [Slot::A, Slot::B] {
            let (sel, oth) = (selected_slot.name(S), selected_slot.other().name(S));
            // selected running / other idle; both idle: the selected unit starts.
            for sel_up in [true, false] {
                let dir = tempfile::tempdir().unwrap();
                let sys = Fake::new(dir.path(), Os::Linux);
                Selection::Active(selected_slot).write(&sys, S).unwrap();
                let (s2, o2) = (sel.clone(), oth.clone());
                sys.on(move |cmd| {
                    let line = cmd.line();
                    if line == format!("systemctl --user is-active {s2}") {
                        Output::success(if sel_up { "active" } else { "inactive" })
                    } else if line == format!("systemctl --user is-active {o2}") {
                        Output::success("inactive")
                    } else {
                        Output::success("")
                    }
                });
                start(&sys, S).unwrap();
                assert_eq!(selected(&sys, S).unwrap(), selected_slot);
                assert!(runs_start(&sys, &sel));
                assert!(!runs_start(&sys, &oth), "{:?}", sys.runs());
            }
            // the other unit runs, the selected one is idle: adopt it, start nothing.
            let dir = tempfile::tempdir().unwrap();
            let sys = Fake::new(dir.path(), Os::Linux);
            Selection::Active(selected_slot).write(&sys, S).unwrap();
            sys.write(&selected_slot.other().path(&sys, S), b"unit", 0o644)
                .unwrap();
            let (s2, o2) = (sel.clone(), oth.clone());
            sys.on(move |cmd| {
                let line = cmd.line();
                if line == format!("systemctl --user is-active {s2}") {
                    Output::success("inactive")
                } else if line == format!("systemctl --user is-active {o2}") {
                    Output::success("active")
                } else {
                    Output::success("")
                }
            });
            start(&sys, S).unwrap();
            assert_eq!(selected(&sys, S).unwrap(), selected_slot.other());
            assert_eq!(
                Selection::read(&sys, S).unwrap(),
                Selection::Active(selected_slot.other())
            );
            assert!(runs_start(&sys, &oth));
            assert!(!runs_start(&sys, &sel), "{:?}", sys.runs());
            assert!(
                sys.runs()
                    .contains(&format!("systemctl --user enable {oth}"))
            );
        }
    }

    /// hgl-ai#1195: an install from the mismatched state (the running slot is the
    /// unselected one) adopts it, hands over to the other slot and leaves one running.
    #[test]
    fn install_from_a_mismatched_slot_adopts_it_and_ends_with_one_bridge() {
        for service_spec in [spec(), builder_spec()] {
            let s = service_spec.service;
            for running in [Slot::A, Slot::B] {
                let selected_slot = running.other();
                let dir = tempfile::tempdir().unwrap();
                let sys = Fake::new(dir.path(), Os::Linux);
                Selection::Active(selected_slot).write(&sys, s).unwrap();
                sys.write(&running.path(&sys, s), b"old", 0o644).unwrap();
                let live = running.name(s);
                let idle = selected_slot.name(s);
                let (live2, idle2) = (live.clone(), idle.clone());
                sys.on(move |cmd| {
                    let line = cmd.line();
                    Output::success(if line == format!("systemctl --user is-active {live2}") {
                        "active"
                    } else if line == format!("systemctl --user is-active {idle2}") {
                        "inactive"
                    } else if line.starts_with("systemctl --user show --property=Restart --value ")
                    {
                        "no"
                    } else {
                        ""
                    })
                });
                // The install lock's preflight no longer says "handover in progress".
                assert_eq!(
                    prepare(&sys, s).unwrap(),
                    Selection::Active(running),
                    "{s:?}"
                );
                sys.cmds.borrow_mut().clear();
                install(&sys, &service_spec).unwrap();
                // Exactly one start: the other slot, handed over to from the running one.
                let starts: Vec<_> = sys
                    .runs()
                    .into_iter()
                    .filter(|c| c.starts_with("systemctl --user start "))
                    .collect();
                assert_eq!(starts, [format!("systemctl --user start {idle}")]);
                assert!(sys.runs().contains(&format!(
                    "systemctl --user kill --kill-whom=main --signal=HUP {live}"
                )));
                assert_eq!(selected(&sys, s).unwrap(), selected_slot);
            }
        }
    }

    /// hgl-ai#1195: adopting a slot an earlier handover retired lifts its `Restart=no`
    /// override and reloads, so the serving unit restarts after a crash; a selected slot
    /// that is stopping is adopted away from, never started beside the serving one.
    #[test]
    fn adoption_lifts_the_retirement_override_and_passes_a_stopping_selected_slot() {
        let dir = tempfile::tempdir().unwrap();
        let sys = Fake::new(dir.path(), Os::Linux);
        Selection::Active(Slot::B).write(&sys, S).unwrap();
        let retired = Slot::A.retirement_override(&sys, S);
        sys.write(&retired, b"[Service]\nRestart=no\n", 0o644)
            .unwrap();
        sys.write(&Slot::B.path(&sys, S), b"unit", 0o644).unwrap();
        status(&sys, "active", "deactivating");
        // `install` refuses neither with "handover in progress" nor starts a second unit.
        assert_eq!(prepare(&sys, S).unwrap(), Selection::Active(Slot::A));
        assert!(!sys.exists(&retired));
        assert!(
            sys.runs()
                .contains(&"systemctl --user daemon-reload".to_owned())
        );
        sys.cmds.borrow_mut().clear();
        Selection::Active(Slot::B).write(&sys, S).unwrap();
        start(&sys, S).unwrap();
        assert!(runs_start(&sys, FIRST));
        assert!(!runs_start(&sys, NEXT), "{:?}", sys.runs());
    }

    /// hgl-ai#1195: `recover` (the builder install's check) adopts too, so it reports no
    /// handover in progress; two running slots remain one.
    #[test]
    fn recover_adopts_a_running_unselected_slot_but_reports_a_real_drain() {
        let dir = tempfile::tempdir().unwrap();
        let sys = Fake::new(dir.path(), Os::Linux);
        Selection::Active(Slot::B).write(&sys, S).unwrap();
        status(&sys, "active", "inactive");
        assert!(!recover(&sys, S).unwrap());
        assert_eq!(
            Selection::read(&sys, S).unwrap(),
            Selection::Active(Slot::A)
        );
        // The incoming slot runs and the outgoing one drains: a real handover.
        Selection::Active(Slot::B).write(&sys, S).unwrap();
        status(&sys, "active", "active");
        assert!(recover(&sys, S).unwrap());
        assert_eq!(
            Selection::read(&sys, S).unwrap(),
            Selection::Active(Slot::B)
        );
    }

    /// hgl-ai#1136: a bridge whose binary was replaced starts the standby slot with the
    /// running slot's own unit (not the standby's stale one) and drop-ins, then retires
    /// itself as an install does. A process that is not the selected slot's main process
    /// changes nothing.
    #[test]
    fn a_replaced_binary_hands_over_with_the_running_units_definition() {
        let dir = tempfile::tempdir().unwrap();
        let sys = Fake::new(dir.path(), Os::Linux);
        Selection::Active(Slot::A).write(&sys, S).unwrap();
        write_unit(&sys, S, &render_systemd(&spec()), Slot::A, true).unwrap();
        let current = sys.read_to_string(&Slot::A.path(&sys, S)).unwrap();
        sys.write(&Slot::B.path(&sys, S), b"stale", 0o644).unwrap();
        let retired = Slot::B.retirement_override(&sys, S);
        sys.write(&retired, b"[Service]\nRestart=no\n", 0o644)
            .unwrap();
        let toolchain = "[Service]\nEnvironment=\"PATH=/opt/x\"\n";
        sys.write(
            &Slot::A.dropins(&sys, S).join("toolchain.conf"),
            toolchain.as_bytes(),
            0o644,
        )
        .unwrap();
        sys.on(|cmd| {
            Output::success(match cmd.line().as_str() {
                "systemctl --user is-active hgl-ai-bridge.service" => "active",
                "systemctl --user is-active hgl-ai-bridge-next.service" => "inactive",
                "systemctl --user show --property=MainPID --value hgl-ai-bridge.service" => "42",
                line if line.starts_with("systemctl --user show --property=Restart --value ") => {
                    "no"
                }
                _ => "",
            })
        });
        assert!(hand_over(&sys, S, 7).is_err());
        assert!(
            !sys.runs()
                .iter()
                .any(|c| c.contains(" start ") || c.contains("--signal=HUP")),
            "{:?}",
            sys.runs()
        );
        assert_eq!(sys.read_to_string(&Slot::B.path(&sys, S)).unwrap(), "stale");
        assert_eq!(selected(&sys, S).unwrap().name(S), FIRST);

        sys.cmds.borrow_mut().clear();
        hand_over(&sys, S, 42).unwrap();
        let runs = sys.runs();
        assert!(runs.contains(&format!("systemctl --user start {NEXT}")));
        assert!(runs.contains(&format!(
            "systemctl --user kill --kill-whom=main --signal=HUP {FIRST}"
        )));
        assert_eq!(sys.read_to_string(&Slot::B.path(&sys, S)).unwrap(), current);
        assert_eq!(
            sys.read_to_string(&Slot::B.dropins(&sys, S).join("toolchain.conf"))
                .unwrap(),
            toolchain
        );
        assert!(!sys.exists(&retired));
        assert!(sys.exists(&Slot::A.retirement_override(&sys, S)));
        assert_eq!(selected(&sys, S).unwrap().name(S), NEXT);
    }

    /// hgl-ai#1136 with hgl-ai#1122: a builder whose binary was replaced hands over to its
    /// other unit the same way.
    #[test]
    fn a_replaced_builder_binary_hands_over_to_the_other_unit() {
        let dir = tempfile::tempdir().unwrap();
        let sys = Fake::new(dir.path(), Os::Linux);
        let b = Service::Builder;
        Selection::Active(Slot::B).write(&sys, b).unwrap();
        let unit = render_systemd(&builder_spec());
        sys.write(&Slot::B.path(&sys, b), unit.as_bytes(), 0o644)
            .unwrap();
        sys.on(|cmd| {
            Output::success(match cmd.line().as_str() {
                "systemctl --user is-active hgl-ai-builder.service" => "inactive",
                "systemctl --user is-active hgl-ai-builder-next.service" => "active",
                "systemctl --user show --property=MainPID --value hgl-ai-builder-next.service" => {
                    "9"
                }
                line if line.starts_with("systemctl --user show --property=Restart --value ") => {
                    "no"
                }
                _ => "",
            })
        });
        hand_over(&sys, b, 9).unwrap();
        assert_eq!(sys.read_to_string(&Slot::A.path(&sys, b)).unwrap(), unit);
        assert!(
            sys.runs().contains(
                &"systemctl --user kill --kill-whom=main --signal=HUP hgl-ai-builder-next.service"
                    .to_string()
            )
        );
        assert_eq!(selected(&sys, b).unwrap(), Slot::A);
    }

    /// hgl-ai#713: an operator drop-in (a `toolchain.conf` extending `PATH`) on the
    /// running unit reaches the incoming one, both ways; the retirement override and
    /// non-`.conf` files do not, and the incoming unit's own drop-ins are kept and named.
    #[test]
    fn a_handover_carries_operator_dropins_to_the_incoming_slot() {
        let dir = tempfile::tempdir().unwrap();
        let sys = Fake::new(dir.path(), Os::Linux);
        Selection::Active(Slot::A).write(&sys, S).unwrap();
        write_unit(&sys, S, &render_systemd(&spec()), Slot::A, true).unwrap();
        let toolchain = "[Service]\nEnvironment=\"PATH=%h/.local/bin:/usr/bin\"\n";
        let (a, b) = (Slot::A.dropins(&sys, S), Slot::B.dropins(&sys, S));
        sys.write(&a.join("toolchain.conf"), toolchain.as_bytes(), 0o600)
            .unwrap();
        sys.write(&a.join("notes.txt"), b"not a drop-in", 0o644)
            .unwrap();
        sys.write(&b.join("old.conf"), b"[Service]\n", 0o644)
            .unwrap();
        status(&sys, "active", "inactive");
        install(&sys, &spec()).unwrap();
        assert_eq!(
            sys.read_to_string(&b.join("toolchain.conf")).unwrap(),
            toolchain
        );
        assert_eq!(sys.mode(&b.join("toolchain.conf")).unwrap(), 0o600);
        assert!(!b.join("notes.txt").exists());
        assert!(
            b.join("old.conf").exists(),
            "never deletes an operator file"
        );
        assert!(!b.join(RETIREMENT).exists());
        assert!(a.join(RETIREMENT).exists(), "the outgoing unit is retired");
        let said = sys.said.borrow().join("\n");
        assert!(said.contains("carried drop-ins toolchain.conf from hgl-ai-bridge.service to hgl-ai-bridge-next.service"), "{said}");
        assert!(
            said.contains("kept drop-ins old.conf of hgl-ai-bridge-next.service"),
            "{said}"
        );
        // The recorded PATH is the drop-in's, on the newly selected unit.
        let home = sys.env.home.display().to_string();
        assert_eq!(
            recorded_path(&sys, Service::Bridge).unwrap(),
            format!("{home}/.local/bin:/usr/bin")
        );

        // Edited on B while it runs, then carried back to A, without the retirement.
        let edited = "[Service]\nEnvironment=\"PATH=/opt/sdk/bin:/usr/bin\"\n";
        sys.write(&b.join("toolchain.conf"), edited.as_bytes(), 0o644)
            .unwrap();
        status(&sys, "inactive", "active");
        install(&sys, &spec()).unwrap();
        assert_eq!(
            sys.read_to_string(&a.join("toolchain.conf")).unwrap(),
            edited
        );
        assert!(!a.join(RETIREMENT).exists());
        assert_eq!(
            recorded_path(&sys, Service::Bridge).as_deref(),
            Some("/opt/sdk/bin:/usr/bin")
        );
        let [(_, ea), (_, eb)] = slot_environments(&sys, S).unwrap();
        assert_eq!(ea, eb, "both slots' drop-ins agree after the round trip");
        assert_eq!(
            Slot::A.operator_dropins(&sys, S).unwrap(),
            ["old.conf", "toolchain.conf"]
        );
    }

    fn builder_spec() -> Spec {
        Spec {
            service: Service::Builder,
            program: PathBuf::from("/usr/local/bin/hgl-ai"),
            args: vec!["builder".into(), "run".into()],
            env: vec![("PATH".into(), "/usr/bin".into())],
            log: None,
        }
    }

    fn builder_status(sys: &Fake, first: &'static str, next: &'static str) {
        sys.on(move |cmd| {
            let state = match cmd.line().as_str() {
                "systemctl --user is-active hgl-ai-builder.service" => first,
                "systemctl --user is-active hgl-ai-builder-next.service" => next,
                line if line.starts_with("systemctl --user show --property=Restart --value ") => {
                    "no"
                }
                _ => "",
            };
            Output::success(state)
        });
    }

    /// hgl-ai#1122: the builder's units alternate as the bridge's do. Its unit signals
    /// readiness and drains on SIGHUP; an `Environment=` drop-in naming an SDK goes with
    /// the handover; the outgoing unit is retired and sent SIGHUP, never stopped.
    #[test]
    fn the_builder_hands_over_between_its_two_units() {
        let dir = tempfile::tempdir().unwrap();
        let sys = Fake::new(dir.path(), Os::Linux);
        let b = Service::Builder;
        let unit = render_systemd(&builder_spec());
        assert!(unit.contains("Type=notify\n"), "{unit}");
        assert!(unit.contains("ExecStart=/usr/local/bin/hgl-ai builder run --systemd-notify\n"));
        assert!(unit.contains("NotifyAccess=main\n") && unit.contains(HANDOVER_RELOAD));

        // A builder installed before its second unit: restarted, then handover-capable.
        sys.write(&Slot::A.path(&sys, b), b"[Service]\nType=simple\n", 0o644)
            .unwrap();
        builder_status(&sys, "active", "inactive");
        install(&sys, &builder_spec()).unwrap();
        assert!(!sys.runs().iter().any(|c| c.contains("--signal=HUP")));
        assert_eq!(
            sys.read_to_string(&Slot::A.path(&sys, b).with_file_name("hgl-ai-builder.slot"))
                .unwrap(),
            "a\n"
        );
        let sdk = "[Service]\nEnvironment=\"HGL_SDK=/opt/hgraph/2\"\n";
        sys.write(
            &Slot::A.dropins(&sys, b).join("sdk.conf"),
            sdk.as_bytes(),
            0o644,
        )
        .unwrap();

        sys.cmds.borrow_mut().clear();
        install(&sys, &builder_spec()).unwrap();
        let runs = sys.runs();
        assert!(
            runs.contains(&"systemctl --user start hgl-ai-builder-next.service".to_string()),
            "{runs:?}"
        );
        assert!(
            runs.contains(
                &"systemctl --user kill --kill-whom=main --signal=HUP hgl-ai-builder.service"
                    .to_string()
            ),
            "{runs:?}"
        );
        assert!(
            !runs
                .iter()
                .any(|c| c.contains("stop hgl-ai-builder.service")),
            "{runs:?}"
        );
        assert_eq!(selected(&sys, b).unwrap(), Slot::B);
        assert_eq!(
            sys.read_to_string(&Slot::B.dropins(&sys, b).join("sdk.conf"))
                .unwrap(),
            sdk
        );
        assert!(Slot::A.retirement_override(&sys, b).exists());
        // The bridge's units are another pair.
        assert_eq!(Selection::read(&sys, S).unwrap(), Selection::Legacy);

        // While the outgoing builder drains, a second handover waits for it.
        builder_status(&sys, "active", "active");
        assert!(in_progress(&sys, b, Selection::read(&sys, b).unwrap()).unwrap());
        let e = install(&sys, &builder_spec()).unwrap_err().to_string();
        assert!(
            e.contains("builder handover is in progress") && e.contains("builder list"),
            "{e}"
        );
    }

    /// hgl-ai#1122 review r6: an install interrupted after journaling its replacement is
    /// finished or undone on the next install, never skipped as a drain forever.
    #[test]
    fn a_retried_install_replays_an_interrupted_builder_switch() {
        let dir = tempfile::tempdir().unwrap();
        let sys = Fake::new(dir.path(), Os::Linux);
        let b = Service::Builder;
        sys.write(&Slot::A.path(&sys, b), b"unit", 0o644).unwrap();
        sys.write(&Slot::B.path(&sys, b), b"unit", 0o644).unwrap();

        // Stopped before the replacement started: undone, the incumbent stays selected.
        Selection::Starting(Slot::B).write(&sys, b).unwrap();
        builder_status(&sys, "active", "inactive");
        assert!(
            !recover(&sys, b).unwrap(),
            "nothing drains: install goes on"
        );
        assert_eq!(
            Selection::read(&sys, b).unwrap(),
            Selection::Active(Slot::A)
        );

        // Stopped after it was ready, before SIGHUP: switched, the outgoing one drains.
        Selection::Starting(Slot::B).write(&sys, b).unwrap();
        builder_status(&sys, "active", "active");
        sys.cmds.borrow_mut().clear();
        assert!(recover(&sys, b).unwrap(), "the outgoing builder drains");
        assert_eq!(
            Selection::read(&sys, b).unwrap(),
            Selection::Active(Slot::B)
        );
        assert!(
            sys.runs().contains(
                &"systemctl --user kill --kill-whom=main --signal=HUP hgl-ai-builder.service"
                    .to_string()
            )
        );
        // Once it has exited, the next install proceeds.
        builder_status(&sys, "inactive", "active");
        assert!(!recover(&sys, b).unwrap());
    }

    /// `builder handover`: the other unit gets the running unit's own file and drop-ins;
    /// a builder without the second unit, or not running, is refused.
    #[test]
    fn a_handover_with_no_upgrade_reuses_the_running_unit() {
        let dir = tempfile::tempdir().unwrap();
        let sys = Fake::new(dir.path(), Os::Linux);
        let b = Service::Builder;
        builder_status(&sys, "active", "inactive");
        assert!(
            handover(&sys, b)
                .unwrap_err()
                .to_string()
                .contains("reinstall it"),
            "a legacy builder"
        );
        Selection::Active(Slot::A).write(&sys, b).unwrap();
        let unit = render_systemd(&builder_spec()) + "# operator edit\n";
        sys.write(&Slot::A.path(&sys, b), unit.as_bytes(), 0o644)
            .unwrap();
        builder_status(&sys, "inactive", "inactive");
        assert!(
            handover(&sys, b)
                .unwrap_err()
                .to_string()
                .contains("not running")
        );
        builder_status(&sys, "active", "inactive");
        sys.cmds.borrow_mut().clear();
        handover(&sys, b).unwrap();
        assert_eq!(sys.read_to_string(&Slot::B.path(&sys, b)).unwrap(), unit);
        assert_eq!(selected(&sys, b).unwrap(), Slot::B);
        assert!(
            sys.runs().contains(
                &"systemctl --user kill --kill-whom=main --signal=HUP hgl-ai-builder.service"
                    .to_string()
            )
        );
    }

    /// hgl-ai#1530 (linux192, 2026-12-10): a builder that handed itself over exited on its
    /// own SIGHUP before it recorded the switch. The next `builder handover` finds that
    /// handover finished, says so and hands over again; while the outgoing unit still
    /// runs it refuses, naming what it found.
    #[test]
    fn a_handover_after_a_self_restart_records_it_and_goes_on() {
        let dir = tempfile::tempdir().unwrap();
        let sys = Fake::new(dir.path(), Os::Linux);
        let b = Service::Builder;
        let unit = render_systemd(&builder_spec());
        for slot in [Slot::A, Slot::B] {
            sys.write(&slot.path(&sys, b), unit.as_bytes(), 0o644)
                .unwrap();
        }
        // `-next` handed over to the first unit and is gone; the record still says so.
        Selection::Switching(Slot::A).write(&sys, b).unwrap();
        builder_status(&sys, "active", "inactive");
        handover(&sys, b).unwrap();
        assert_eq!(selected(&sys, b).unwrap(), Slot::B);
        let said = sys.said.borrow().join("\n");
        assert!(
            said.contains(
                "builder: the last handover, to hgl-ai-builder.service, had finished (hgl-ai-builder-next.service is inactive)"
            ),
            "{said}"
        );

        // Recorded mid-switch with the outgoing one still finishing its jobs.
        Selection::Switching(Slot::B).write(&sys, b).unwrap();
        builder_status(&sys, "active", "active");
        let e = handover(&sys, b).unwrap_err().to_string();
        assert!(
            e.contains("interrupted during handover: hgl-ai-builder-next.service runs and the outgoing hgl-ai-builder.service is active"),
            "{e}"
        );
    }

    #[test]
    fn a_stopped_or_activating_selection_reuses_its_slot() {
        let dir = tempfile::tempdir().unwrap();
        let sys = Fake::new(dir.path(), Os::Linux);
        Selection::Active(Slot::B).write(&sys, S).unwrap();
        sys.write(&Slot::A.path(&sys, S), b"old", 0o644).unwrap();
        for state in ["inactive", "activating", "failed"] {
            status(&sys, "activating", state);
            sys.cmds.borrow_mut().clear();
            install(&sys, &spec()).unwrap();
            assert_eq!(
                sys.runs(),
                [
                    "systemctl --user disable --now hgl-ai-bridge.service",
                    "systemctl --user daemon-reload",
                    "systemctl --user enable hgl-ai-bridge-next.service",
                    "systemctl --user restart hgl-ai-bridge-next.service",
                ]
            );
        }
    }

    #[test]
    fn interrupted_switch_finishes_without_claiming_that_a_new_spec_was_installed() {
        for journal in [Selection::Starting(Slot::B), Selection::Switching(Slot::B)] {
            let dir = tempfile::tempdir().unwrap();
            let sys = Fake::new(dir.path(), Os::Linux);
            journal.write(&sys, S).unwrap();
            sys.write(&Slot::B.path(&sys, S), b"recorded replacement", 0o644)
                .unwrap();
            status(&sys, "active", "active");
            assert!(
                install(&sys, &spec())
                    .unwrap_err()
                    .to_string()
                    .contains("interrupted")
            );
            assert_eq!(
                sys.read_to_string(&Slot::B.path(&sys, S)).unwrap(),
                "recorded replacement"
            );
            assert_eq!(selected(&sys, S).unwrap().name(S), NEXT);
            assert!(!sys.runs().iter().any(|command| command.contains(" start ")));
            assert_eq!(
                sys.runs()
                    .iter()
                    .filter(|c| c.contains("--signal=HUP"))
                    .count(),
                1
            );
            assert!(install(&sys, &spec()).is_err());
            assert_eq!(
                sys.runs()
                    .iter()
                    .filter(|c| c.contains("--signal=HUP"))
                    .count(),
                1
            );
        }
    }

    #[test]
    fn retiring_unit_cannot_restart_after_a_crash_and_is_rearmed_on_reuse() {
        let dir = tempfile::tempdir().unwrap();
        let sys = Fake::new(dir.path(), Os::Linux);
        Selection::Active(Slot::A).write(&sys, S).unwrap();
        write_unit(&sys, S, &render_systemd(&spec()), Slot::A, true).unwrap();
        let retirement = Slot::A.retirement_override(&sys, S);
        let override_path = retirement.clone();
        let armed = std::cell::Cell::new(true);
        sys.on(move |cmd| match cmd.line().as_str() {
            "systemctl --user is-active hgl-ai-bridge.service" => Output::success("active"),
            "systemctl --user is-active hgl-ai-bridge-next.service" => Output::success("inactive"),
            "systemctl --user daemon-reload" => {
                armed.set(
                    std::fs::read_to_string(&override_path).as_deref().ok()
                        != Some("[Service]\nRestart=no\n"),
                );
                Output::success("")
            }
            "systemctl --user kill --kill-whom=main --signal=HUP hgl-ai-bridge.service" => {
                assert!(
                    !armed.get(),
                    "systemd would restart the outgoing unit on a crash"
                );
                Output::success("")
            }
            "systemctl --user show --property=Restart --value hgl-ai-bridge.service" => {
                Output::success(if armed.get() { "on-failure" } else { "no" })
            }
            _ => Output::success(""),
        });
        install(&sys, &spec()).unwrap();
        assert!(retirement.exists());

        status(&sys, "failed", "active");
        install(&sys, &spec()).unwrap();
        assert!(!retirement.exists());
        assert!(
            sys.read_to_string(&Slot::A.path(&sys, S))
                .unwrap()
                .contains("Restart=on-failure")
        );
        assert_eq!(selected(&sys, S).unwrap().name(S), FIRST);
    }

    #[test]
    fn competing_local_installers_cannot_change_the_selection_together() {
        let dir = tempfile::tempdir().unwrap();
        let sys = Fake::new(dir.path(), Os::Linux);
        let held = lock(&sys, S).unwrap().unwrap();
        let fork_copy = held.exclusive.try_clone().unwrap();
        assert!(lock(&sys, S).is_err());
        drop(held);
        assert!(lock(&sys, S).is_ok());
        drop(fork_copy);
    }

    /// hgl-ai#1194: the wait's progress counts the held turn locks under the work root,
    /// read-only: other files count nothing, a missing or free lock is free, and a held
    /// lock is counted.
    #[cfg(unix)]
    #[test]
    fn open_turns_counts_held_turn_locks_only() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path();
        assert_eq!(open_turns(work), 0);
        let locks = hgl_ai_config::work_locks::ensure(work).unwrap();
        let turn = |hex: &str| locks.join(format!("turn-{}.lock", hex.repeat(64)));
        let locked = turn("a");
        std::fs::File::create(&locked).unwrap();
        std::fs::File::create(turn("b")).unwrap();
        let other = std::fs::File::create(locks.join("registry-a.lock")).unwrap();
        other.try_lock().unwrap();
        let clone = std::fs::File::create(locks.join("turn-example.lock")).unwrap();
        clone.try_lock().unwrap();
        std::os::unix::fs::symlink(&locked, turn("c")).unwrap();
        assert!(!held(&locked), "a free lock");
        assert_eq!(open_turns(work), 0, "a missing and a free lock");
        let held_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&locked)
            .unwrap();
        held_file.try_lock().unwrap();
        assert!(held(&locked), "our own lock");
        assert_eq!(open_turns(work), 1, "the held lock only");
        let task = work.join("w1/demo-7");
        std::fs::create_dir_all(&task).unwrap();
        std::os::unix::fs::symlink(&task, work.join("w1/alias")).unwrap();
        std::os::unix::fs::symlink(work.join("w1"), work.join("w2")).unwrap();
        let old = std::fs::File::create(task.join("turn.lock")).unwrap();
        old.try_lock().unwrap();
        assert_eq!(open_turns(work), 2, "old and new turns during handover");
        let linked = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(work.join("clones"), linked.path().join("clones")).unwrap();
        assert_eq!(open_turns(linked.path()), 0, "skip a linked clones parent");
        let alias = linked.path().join("work");
        std::os::unix::fs::symlink(work, &alias).unwrap();
        assert_eq!(open_turns(&alias), 2, "resolve only the configured root");
        held_file.unlock().unwrap();
        assert_eq!(open_turns(&alias), 1, "only the old bridge is running");
        old.unlock().unwrap();
        assert_eq!(open_turns(work), 0);
    }

    #[test]
    fn an_unreadable_standby_state_keeps_both_units_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let sys = Fake::new(dir.path(), Os::Linux);
        Selection::Active(Slot::A).write(&sys, S).unwrap();
        sys.write(&Slot::B.path(&sys, S), b"standby", 0o644)
            .unwrap();
        status(&sys, "active", "");
        assert!(
            install(&sys, &spec())
                .unwrap_err()
                .to_string()
                .contains("could not determine")
        );
        assert!(sys.runs().is_empty());
    }
}
