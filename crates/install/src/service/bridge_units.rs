//! User-manager state for the Linux bridge's two service units.

use super::*;

const NEXT: &str = "hgl-ai-bridge-next.service";
const FIRST: &str = "hgl-ai-bridge.service";
const SELECTION: &str = "hgl-ai-bridge.slot";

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
}

#[derive(Clone, Copy)]
enum Selection {
    Legacy,
    Active(Slot),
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
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(io_at(&path))?;
    file.try_lock().map_err(|e| io_at(&path)(e.into()))?;
    Ok(Some(BridgeInstallGuard(file)))
}

fn command(sys: &dyn System, args: &[&str]) -> Result<()> {
    run_ok(sys, &user_systemctl(sys, args)).map(drop)
}

pub(super) fn prepare(sys: &dyn System) -> Result<()> {
    match Selection::read(sys)? {
        Selection::Switching(slot) => {
            if !sys.dry_run() {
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
            Ok(())
        }
    }
}

fn disable_standby(sys: &dyn System, slot: Slot) -> Result<()> {
    if sys.exists(&slot.path(sys)) {
        command(sys, &["disable", "--now", slot.name()])?;
    }
    Ok(())
}

fn write_unit(sys: &dyn System, spec: &Spec, slot: Slot, reload: bool) -> Result<()> {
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

pub(super) fn install(sys: &dyn System, spec: &Spec) -> Result<()> {
    prepare(sys)?;
    let selection = Selection::read(sys)?;
    let slot = selection.slot();
    let standby = slot.other();
    disable_standby(sys, standby)?;
    if matches!(selection, Selection::Active(_)) && slot.status(sys)? == "active" {
        write_unit(sys, spec, standby, true)?;
        command(sys, &["daemon-reload"])?;
        Selection::Switching(standby).write(sys)?;
        return complete_switch(sys, standby);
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

fn complete_switch(sys: &dyn System, replacement: Slot) -> Result<()> {
    let old = replacement.other();
    // Each command is safe to replay from the recorded choice. Only a journaled
    // replacement can take this path. New installs during a drain are refused.
    command(sys, &["start", replacement.name()])?;
    command(sys, &["enable", replacement.name()])?;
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
    }
    let path = Slot::A.path(sys).with_file_name(SELECTION);
    sys.remove_file(&path).map_err(io_at(&path))?;
    command(sys, &["daemon-reload"])
}

pub(super) fn running_unit(sys: &dyn System) -> Result<String> {
    let name = selected(sys)?.name();
    let pid = sys
        .query(&user_systemctl(
            sys,
            &["show", "--property=MainPID", "--value", name],
        ))
        .ok()
        .and_then(|o| o.stdout.trim().parse::<u32>().ok())
        .filter(|pid| *pid > 0);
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
        let dir = tempfile::tempdir().unwrap();
        let sys = Fake::new(dir.path(), Os::Linux);
        Selection::Switching(Slot::B).write(&sys).unwrap();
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
