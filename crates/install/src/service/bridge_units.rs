//! User-manager state for the Linux bridge's two service units.

use super::*;

const NEXT: &str = "hgl-ai-bridge-next.service";
const FIRST: &str = "hgl-ai-bridge.service";
const SELECTION: &str = "hgl-ai-bridge.slot";
const RETIREMENT: &str = "90-hgl-ai-retirement.conf";

#[derive(Clone, Copy)]
pub(super) enum Slot {
    A,
    B,
}

impl Slot {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::A => FIRST,
            Self::B => NEXT,
        }
    }

    fn other(self) -> Self {
        match self {
            Self::A => Self::B,
            Self::B => Self::A,
        }
    }

    fn path(self, sys: &dyn System) -> PathBuf {
        unit_path(sys.env(), Service::Bridge).with_file_name(self.name())
    }

    fn dropins(self, sys: &dyn System) -> PathBuf {
        self.path(sys).with_file_name(format!("{}.d", self.name()))
    }

    fn retirement_override(self, sys: &dyn System) -> PathBuf {
        self.dropins(sys).join(RETIREMENT)
    }

    /// The operator's drop-ins: every `*.conf` but the retirement override, by name.
    fn operator_dropins(self, sys: &dyn System) -> Result<Vec<String>> {
        let dir = self.dropins(sys);
        Ok(sys
            .list_dir(&dir)
            .map_err(io_at(&dir))?
            .into_iter()
            .filter(|f| f.ends_with(".conf") && f != RETIREMENT)
            .collect())
    }

    fn status(self, sys: &dyn System) -> Result<String> {
        let out = sys.query(&user_systemctl(sys, &["is-active", self.name()]));
        let state = out.as_ref().map(|o| o.stdout.trim()).unwrap_or_default();
        match state {
            "active" | "inactive" | "failed" | "activating" | "deactivating" | "maintenance"
            | "reloading" | "refreshing" => Ok(state.to_owned()),
            _ if !sys.exists(&self.path(sys)) => Ok("inactive".into()),
            _ => Err(other(format!(
                "could not determine the state of {}",
                self.name()
            ))),
        }
    }

    fn ready(self, sys: &dyn System) -> Result<bool> {
        Ok(matches!(
            self.status(sys)?.as_str(),
            "active" | "reloading" | "refreshing"
        ))
    }
}

#[derive(Clone, Copy)]
pub(super) enum Selection {
    Legacy,
    Active(Slot),
    /// The incumbent is selected until its replacement signals readiness.
    Starting(Slot),
    /// The replacement was ready. Finish retiring the other slot on retry.
    Switching(Slot),
}

impl Selection {
    fn read(sys: &dyn System) -> Result<Self> {
        let path = Slot::A.path(sys).with_file_name(SELECTION);
        match sys.read_to_string(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::Legacy),
            Err(e) => Err(io_at(&path)(e)),
            Ok(s) => match s.trim() {
                "a" => Ok(Self::Active(Slot::A)),
                "b" => Ok(Self::Active(Slot::B)),
                "start a" => Ok(Self::Starting(Slot::A)),
                "start b" => Ok(Self::Starting(Slot::B)),
                "switch a" => Ok(Self::Switching(Slot::A)),
                "switch b" => Ok(Self::Switching(Slot::B)),
                _ => Err(other("invalid bridge unit selection")),
            },
        }
    }

    fn write(self, sys: &dyn System) -> Result<()> {
        let value = match self {
            Self::Active(Slot::A) => "a\n",
            Self::Active(Slot::B) => "b\n",
            Self::Starting(Slot::A) => "start a\n",
            Self::Starting(Slot::B) => "start b\n",
            Self::Switching(Slot::A) => "switch a\n",
            Self::Switching(Slot::B) => "switch b\n",
            Self::Legacy => unreachable!(),
        };
        let path = Slot::A.path(sys).with_file_name(SELECTION);
        sys.write(&path, value.as_bytes(), 0o600)
            .map_err(io_at(&path))
    }

    fn slot(self) -> Slot {
        match self {
            Self::Legacy => Slot::A,
            Self::Starting(replacement) => replacement.other(),
            Self::Active(slot) | Self::Switching(slot) => slot,
        }
    }
}

pub(super) fn selected(sys: &dyn System) -> Result<Slot> {
    Ok(Selection::read(sys)?.slot())
}

/// Serialize changes to this user's systemd units, including the client config
/// that will be read by the replacement. The file is just a local manager lock.
pub(super) fn lock(sys: &dyn System) -> Result<Option<BridgeInstallGuard>> {
    if sys.dry_run() || sys.env().os != Os::Linux {
        return Ok(None);
    }
    let path = Slot::A
        .path(sys)
        .with_file_name("hgl-ai-bridge.install.lock");
    sys.mkdir(path.parent().expect("unit directory"))
        .map_err(io_at(&path))?;
    lock_file(&path).map(Some)
}

fn command(sys: &dyn System, args: &[&str]) -> Result<()> {
    run_ok(sys, &user_systemctl(sys, args)).map(drop)
}

pub(super) fn prepare(sys: &dyn System) -> Result<Selection> {
    match Selection::read(sys)? {
        Selection::Starting(slot) | Selection::Switching(slot) => {
            let retirement = slot.other().retirement_override(sys);
            if !sys.exists(&retirement) && !slot.ready(sys)? {
                // The outgoing unit could not have received HUP yet. This also
                // recovers an older journal that wrote "switch" before start.
                return abandon_start(sys, slot);
            }
            if !sys.dry_run() {
                Selection::Switching(slot).write(sys)?;
                complete_switch(sys, slot)?;
            }
            Err(other(
                "previous bridge installation was interrupted during handover; check `hgl-ai bridge status` and retry the install once the outgoing bridge exits",
            ))
        }
        selected => {
            let standby = selected.slot().other();
            if matches!(
                standby.status(sys)?.as_str(),
                "active" | "reloading" | "deactivating" | "refreshing"
            ) {
                return Err(other(
                    "bridge handover is in progress; retry the install once the outgoing bridge exits",
                ));
            }
            Ok(selected)
        }
    }
}

fn abandon_start(sys: &dyn System, replacement: Slot) -> Result<Selection> {
    // Cancel any queued restart of the failed replacement before allowing new
    // configuration. The incumbent has kept serving throughout this phase.
    disable_standby(sys, replacement)?;
    let incumbent = Selection::Active(replacement.other());
    incumbent.write(sys)?;
    Ok(incumbent)
}

fn disable_standby(sys: &dyn System, slot: Slot) -> Result<()> {
    if sys.exists(&slot.path(sys)) {
        command(sys, &["disable", "--now", slot.name()])?;
    }
    Ok(())
}

fn write_unit(sys: &dyn System, spec: &Spec, slot: Slot, reload: bool) -> Result<()> {
    let retirement = slot.retirement_override(sys);
    sys.remove_file(&retirement).map_err(io_at(&retirement))?;
    let path = slot.path(sys);
    let unit = render_systemd(spec);
    let unit = if reload {
        unit
    } else {
        unit.replace(BRIDGE_RELOAD, "")
    };
    sys.write(&path, unit.as_bytes(), 0o644)
        .map_err(io_at(&path))
}

/// Copy the operator's drop-ins of `from` (a `toolchain.conf` that extends `PATH`) onto
/// `to`, replacing those of the same name, so a handover keeps them (hgl-ai#713). Others
/// on `to` are kept and named; `doctor` warns while the slots' environments differ.
fn carry_dropins(sys: &dyn System, from: Slot, to: Slot) -> Result<()> {
    let carried = from.operator_dropins(sys)?;
    for name in &carried {
        let src = from.dropins(sys).join(name);
        let dst = to.dropins(sys).join(name);
        let data = sys.read(&src).map_err(io_at(&src))?;
        let mode = sys.mode(&src).unwrap_or(0o644);
        sys.write(&dst, &data, mode).map_err(io_at(&dst))?;
    }
    if !carried.is_empty() {
        sys.say(&format!(
            "carried drop-ins {} from {} to {}",
            carried.join(", "),
            from.name(),
            to.name()
        ));
    }
    let kept: Vec<_> = to
        .operator_dropins(sys)?
        .into_iter()
        .filter(|f| !carried.contains(f))
        .collect();
    if !kept.is_empty() {
        sys.say(&format!(
            "kept drop-ins {} of {}, which {} lacks; remove them there if they are stale",
            kept.join(", "),
            to.name(),
            from.name()
        ));
    }
    Ok(())
}

/// The environment each slot's drop-ins set; `None` unless both units exist. Each install
/// rewrites the standby unit itself, so the drop-ins are what a handover can lose.
pub(crate) fn slot_environments(
    sys: &dyn System,
) -> Option<[(&'static str, std::collections::BTreeMap<String, String>); 2]> {
    let env = |slot: Slot| {
        Some((
            slot.name(),
            systemd_environment(sys, &slot.path(sys), true)?,
        ))
    };
    Some([env(Slot::A)?, env(Slot::B)?])
}

pub(super) fn install(sys: &dyn System, spec: &Spec) -> Result<()> {
    let selection = prepare(sys)?;
    let slot = selection.slot();
    let standby = slot.other();
    disable_standby(sys, standby)?;
    if matches!(selection, Selection::Active(_)) && slot.status(sys)? == "active" {
        carry_dropins(sys, slot, standby)?;
        write_unit(sys, spec, standby, true)?;
        return switch_to(sys, standby);
    }

    let known = matches!(selection, Selection::Active(_));
    write_unit(sys, spec, slot, known)?;
    command(sys, &["daemon-reload"])?;
    command(sys, &["enable", slot.name()])?;
    command(sys, &["restart", slot.name()])?;
    if !known {
        // An interrupted legacy restart must never make the old process HUP-eligible.
        Selection::Active(slot).write(sys)?;
        write_unit(sys, spec, slot, true)?;
        command(sys, &["daemon-reload"])?;
    }
    Ok(())
}

/// Start `standby`, whose unit is written, and retire the selected slot (HUP).
fn switch_to(sys: &dyn System, standby: Slot) -> Result<()> {
    command(sys, &["daemon-reload"])?;
    Selection::Starting(standby).write(sys)?;
    if let Err(e) = command(sys, &["start", standby.name()]) {
        // A manager reply can be lost after the replacement is already live.
        // Keep the journal in that case so recovery leaves its turns alone.
        if !standby.ready(sys)? {
            abandon_start(sys, standby)?;
        }
        return Err(e);
    }
    Selection::Switching(standby).write(sys)?;
    complete_switch(sys, standby)
}

/// The running bridge `pid` saw its binary replaced (hgl-ai#1136): start the standby
/// slot with the selected slot's own unit and drop-ins, so the new binary takes the
/// seats as an install's handover would, then retire this slot with SIGHUP. Refused,
/// changing nothing, unless `pid` is the selected slot's active main process and the
/// standby is idle; the caller then restarts in place.
pub(super) fn hand_over(sys: &dyn System, pid: u32) -> Result<()> {
    let _lock = lock(sys)?;
    let Selection::Active(slot) = prepare(sys)? else {
        return Err(other("no bridge slot is selected"));
    };
    if slot.status(sys)? != "active" || main_pid(sys, slot) != Some(pid) {
        return Err(other(format!(
            "this bridge is not the running {}",
            slot.name()
        )));
    }
    let standby = slot.other();
    disable_standby(sys, standby)?;
    carry_dropins(sys, slot, standby)?;
    let retirement = standby.retirement_override(sys);
    sys.remove_file(&retirement).map_err(io_at(&retirement))?;
    let (from, to) = (slot.path(sys), standby.path(sys));
    let unit = sys.read(&from).map_err(io_at(&from))?;
    sys.write(&to, &unit, 0o644).map_err(io_at(&to))?;
    sys.say(&format!(
        "binary replaced: handing {} over to {}",
        slot.name(),
        standby.name()
    ));
    switch_to(sys, standby)
}

fn main_pid(sys: &dyn System, slot: Slot) -> Option<u32> {
    sys.query(&user_systemctl(
        sys,
        &["show", "--property=MainPID", "--value", slot.name()],
    ))
    .ok()
    .filter(|o| o.ok())
    .and_then(|o| o.stdout.trim().parse::<u32>().ok())
    .filter(|pid| *pid > 0)
}

fn complete_switch(sys: &dyn System, replacement: Slot) -> Result<()> {
    let old = replacement.other();
    // Each command is safe to replay from the recorded choice. Only a journaled
    // replacement can take this path. New installs during a drain are refused.
    command(sys, &["enable", replacement.name()])?;
    let retirement = old.retirement_override(sys);
    sys.write(&retirement, b"[Service]\nRestart=no\n", 0o644)
        .map_err(io_at(&retirement))?;
    command(sys, &["daemon-reload"])?;
    if !sys.dry_run() {
        let restart = sys.query(&user_systemctl(
            sys,
            &["show", "--property=Restart", "--value", old.name()],
        ));
        if !restart.is_ok_and(|o| o.ok() && o.stdout.trim() == "no") {
            return Err(other(format!(
                "could not confirm automatic restarts are disabled for {}",
                old.name()
            )));
        }
    }
    command(sys, &["disable", old.name()])?;
    if old.status(sys)? == "active" {
        let sent = command(
            sys,
            &["kill", "--kill-whom=main", "--signal=HUP", old.name()],
        );
        if sent.is_err() && !matches!(old.status(sys)?.as_str(), "inactive" | "failed") {
            sent?;
        }
    } else {
        command(sys, &["stop", old.name()])?;
    }
    Selection::Active(replacement).write(sys)
}

pub(super) fn stop(sys: &dyn System) -> Result<()> {
    let _lock = lock(sys)?;
    if sys.exists(&Slot::B.path(sys)) {
        command(sys, &["stop", FIRST, NEXT])
    } else {
        command(sys, &["stop", FIRST])
    }
}

pub(super) fn uninstall(sys: &dyn System) -> Result<()> {
    let _lock = lock(sys)?;
    for slot in [Slot::A, Slot::B] {
        let path = slot.path(sys);
        if sys.exists(&path) {
            let _ = command(sys, &["disable", "--now", slot.name()]);
            sys.remove_file(&path).map_err(io_at(&path))?;
        }
        let retirement = slot.retirement_override(sys);
        sys.remove_file(&retirement).map_err(io_at(&retirement))?;
    }
    let path = Slot::A.path(sys).with_file_name(SELECTION);
    sys.remove_file(&path).map_err(io_at(&path))?;
    command(sys, &["daemon-reload"])
}

pub(super) fn running_unit(sys: &dyn System) -> Result<String> {
    let slot = selected(sys)?;
    let name = slot.name();
    let pid = main_pid(sys, slot);
    Ok(match pid {
        Some(pid) => format!("{name}, PID {pid}"),
        None => name.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Output;
    use crate::sys::fake::Fake;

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
        let unit = Slot::A.path(&sys);
        let path = unit.with_file_name(SELECTION);
        // A previously written on-disk reload command does not prove the running
        // legacy bridge can handle HUP.
        sys.write(&unit, BRIDGE_RELOAD.as_bytes(), 0o644).unwrap();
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
                        .contains(BRIDGE_RELOAD)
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
        assert!(sys.read_to_string(&unit).unwrap().contains(BRIDGE_RELOAD));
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
        Selection::Active(Slot::A).write(&sys).unwrap();
        sys.write(&Slot::A.path(&sys), b"old", 0o644).unwrap();
        for slot in [Slot::A, Slot::B] {
            let old = slot.name();
            let new = slot.other().name();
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
            assert_eq!(selected(&sys).unwrap().name(), new);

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

    /// hgl-ai#1136: a bridge whose binary was replaced starts the standby slot with the
    /// running slot's own unit (not the standby's stale one) and drop-ins, then retires
    /// itself as an install does. A process that is not the selected slot's main process
    /// changes nothing.
    #[test]
    fn a_replaced_binary_hands_over_with_the_running_units_definition() {
        let dir = tempfile::tempdir().unwrap();
        let sys = Fake::new(dir.path(), Os::Linux);
        Selection::Active(Slot::A).write(&sys).unwrap();
        write_unit(&sys, &spec(), Slot::A, true).unwrap();
        let current = sys.read_to_string(&Slot::A.path(&sys)).unwrap();
        sys.write(&Slot::B.path(&sys), b"stale", 0o644).unwrap();
        let retired = Slot::B.retirement_override(&sys);
        sys.write(&retired, b"[Service]\nRestart=no\n", 0o644)
            .unwrap();
        let toolchain = "[Service]\nEnvironment=\"PATH=/opt/x\"\n";
        sys.write(
            &Slot::A.dropins(&sys).join("toolchain.conf"),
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
        assert!(hand_over(&sys, 7).is_err());
        assert!(
            !sys.runs()
                .iter()
                .any(|c| c.contains(" start ") || c.contains("--signal=HUP")),
            "{:?}",
            sys.runs()
        );
        assert_eq!(sys.read_to_string(&Slot::B.path(&sys)).unwrap(), "stale");
        assert_eq!(selected(&sys).unwrap().name(), FIRST);

        sys.cmds.borrow_mut().clear();
        hand_over(&sys, 42).unwrap();
        let runs = sys.runs();
        assert!(runs.contains(&format!("systemctl --user start {NEXT}")));
        assert!(runs.contains(&format!(
            "systemctl --user kill --kill-whom=main --signal=HUP {FIRST}"
        )));
        assert_eq!(sys.read_to_string(&Slot::B.path(&sys)).unwrap(), current);
        assert_eq!(
            sys.read_to_string(&Slot::B.dropins(&sys).join("toolchain.conf"))
                .unwrap(),
            toolchain
        );
        assert!(!sys.exists(&retired));
        assert!(sys.exists(&Slot::A.retirement_override(&sys)));
        assert_eq!(selected(&sys).unwrap().name(), NEXT);
    }

    /// hgl-ai#713: an operator drop-in (a `toolchain.conf` extending `PATH`) on the
    /// running unit reaches the incoming one, both ways; the retirement override and
    /// non-`.conf` files do not, and the incoming unit's own drop-ins are kept and named.
    #[test]
    fn a_handover_carries_operator_dropins_to_the_incoming_slot() {
        let dir = tempfile::tempdir().unwrap();
        let sys = Fake::new(dir.path(), Os::Linux);
        Selection::Active(Slot::A).write(&sys).unwrap();
        write_unit(&sys, &spec(), Slot::A, true).unwrap();
        let toolchain = "[Service]\nEnvironment=\"PATH=%h/.local/bin:/usr/bin\"\n";
        let (a, b) = (Slot::A.dropins(&sys), Slot::B.dropins(&sys));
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
        let [(_, ea), (_, eb)] = slot_environments(&sys).unwrap();
        assert_eq!(ea, eb, "both slots' drop-ins agree after the round trip");
        assert_eq!(
            Slot::A.operator_dropins(&sys).unwrap(),
            ["old.conf", "toolchain.conf"]
        );
    }

    #[test]
    fn a_stopped_or_activating_selection_reuses_its_slot() {
        let dir = tempfile::tempdir().unwrap();
        let sys = Fake::new(dir.path(), Os::Linux);
        Selection::Active(Slot::B).write(&sys).unwrap();
        sys.write(&Slot::A.path(&sys), b"old", 0o644).unwrap();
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
            journal.write(&sys).unwrap();
            sys.write(&Slot::B.path(&sys), b"recorded replacement", 0o644)
                .unwrap();
            status(&sys, "active", "active");
            assert!(
                install(&sys, &spec())
                    .unwrap_err()
                    .to_string()
                    .contains("interrupted")
            );
            assert_eq!(
                sys.read_to_string(&Slot::B.path(&sys)).unwrap(),
                "recorded replacement"
            );
            assert_eq!(selected(&sys).unwrap().name(), NEXT);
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
        Selection::Active(Slot::A).write(&sys).unwrap();
        write_unit(&sys, &spec(), Slot::A, true).unwrap();
        let retirement = Slot::A.retirement_override(&sys);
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
            sys.read_to_string(&Slot::A.path(&sys))
                .unwrap()
                .contains("Restart=on-failure")
        );
        assert_eq!(selected(&sys).unwrap().name(), FIRST);
    }

    #[test]
    fn competing_local_installers_cannot_change_the_selection_together() {
        let dir = tempfile::tempdir().unwrap();
        let sys = Fake::new(dir.path(), Os::Linux);
        let held = lock(&sys).unwrap().unwrap();
        let fork_copy = held.0.try_clone().unwrap();
        assert!(lock(&sys).is_err());
        drop(held);
        assert!(lock(&sys).is_ok());
        drop(fork_copy);
    }

    #[test]
    fn an_unreadable_standby_state_keeps_both_units_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let sys = Fake::new(dir.path(), Os::Linux);
        Selection::Active(Slot::A).write(&sys).unwrap();
        sys.write(&Slot::B.path(&sys), b"standby", 0o644).unwrap();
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
