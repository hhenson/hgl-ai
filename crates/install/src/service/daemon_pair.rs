//! The macOS builder's two LaunchDaemons (hgl-ai#1122), as [`super::ab_units`] has the
//! Linux units: the builder's label and the same with `-next`. The owner-run
//! script (`client install`, `builder handover`; `macos-install.sh`) starts the standby
//! daemon, waits until it writes its ready file, then sends the selected one SIGHUP: it
//! takes no new job, finishes its running builds and exits 0, which launchd does not
//! restart. A root-owned journal names the selected daemon, in the grammar of the Linux
//! selection file; a daemon that finds the other one selected at its start exits 0 (a
//! retired daemon that launchd restarted).

use super::ab_units::{Selection, Slot};
use super::*;

/// The builder's journal, `builder.slot` in the daemons' log directory: root owns it and
/// every account reads it.
pub fn journal_path() -> PathBuf {
    Path::new(DAEMON_LOG_DIR).join("builder.slot")
}

/// The builder daemon's label in `slot`.
pub fn label(base: &str, slot: Slot) -> String {
    match slot {
        Slot::A => base.to_string(),
        Slot::B => format!("{base}-next"),
    }
}

/// The builder daemon's plist in `slot`.
pub fn plist(base: &str, slot: Slot) -> PathBuf {
    daemon_path(&label(base, slot))
}

/// Where the daemon of `slot` writes its PID once ready, in its account's `home`.
/// (Its data directory, as a configuration has it by default.)
pub fn ready_file(home: &Path, slot: Slot) -> PathBuf {
    let data = hgl_ai_config::Paths::default().data_dir;
    home.join(data.strip_prefix("~/").unwrap_or(&data))
        .join(format!("builder-{}.ready", slot.letter()))
}

/// The script's names for the builder's daemons and journal (`macos-install.sh`).
pub(crate) fn script_vars(base: &str) -> String {
    format!(
        "builder_label_a={}\nbuilder_label_b={}\nbuilder_journal={}\n",
        label(base, Slot::A),
        label(base, Slot::B),
        crate::sys::shell_quote(&journal_path().display().to_string())
    )
}

/// The script's builder account: its name and its daemons' ready files.
pub(crate) fn script_account(user: &str, home: &Path) -> String {
    let q = |slot| crate::sys::shell_quote(&ready_file(home, slot).display().to_string());
    format!("builder_account {user} {} {}\n", q(Slot::A), q(Slot::B))
}

/// Whether the journal `text` selects the other daemon than `slot`: this one was retired
/// and launchd restarted it. A missing or unreadable journal retires nothing.
pub fn retired(slot: Slot, text: Option<&str>) -> bool {
    match text.and_then(Selection::parse) {
        Some(Selection::Active(s) | Selection::Switching(s)) => s != slot,
        _ => false,
    }
}

/// The selected daemon: the journal's (an interrupted start keeps the incumbent), or the
/// first daemon before there is one.
pub(crate) fn selected(sys: &dyn System) -> Slot {
    let path = journal_path();
    sys.exists(&path)
        .then(|| sys.read_to_string(&path).ok())
        .flatten()
        .and_then(|t| Selection::parse(&t))
        .unwrap_or(Selection::Legacy)
        .slot()
}

/// The builder's daemon in `slot` for `spec`, run as `user` with `HOME=home`: it waits
/// for an outgoing builder, writes its ready file and hands over on SIGHUP.
pub(crate) fn render(spec: &Spec, base: &str, slot: Slot, user: &str, home: &Path) -> String {
    let mut spec = spec.clone();
    spec.args.extend([
        "--launchd-slot".into(),
        slot.letter().into(),
        "--ready-file".into(),
        ready_file(home, slot).display().to_string(),
    ]);
    render_launchd_daemon_as(&spec, &label(base, slot), user, home)
}

/// The standby's plist from the selected daemon's `text` (`builder handover`: the same
/// program, arguments and environment): its label, slot and ready file swapped. Refused
/// unless each appears once, as [`render`] writes them.
pub(crate) fn retarget(text: &str, base: &str, from: Slot, home: &Path) -> Result<String> {
    let to = from.other();
    let mut text = text.to_owned();
    for (old, new) in [
        (
            format!("<string>{}</string>", xml(&label(base, from))),
            format!("<string>{}</string>", xml(&label(base, to))),
        ),
        (
            format!(
                "<string>--launchd-slot</string>\n    <string>{}</string>",
                from.letter()
            ),
            format!(
                "<string>--launchd-slot</string>\n    <string>{}</string>",
                to.letter()
            ),
        ),
        (
            format!(
                "<string>{}</string>",
                xml(&ready_file(home, from).display().to_string())
            ),
            format!(
                "<string>{}</string>",
                xml(&ready_file(home, to).display().to_string())
            ),
        ),
    ] {
        if text.matches(&old).count() != 1 {
            return Err(other(format!(
                "{} was not written by this hgl-ai's client install; rerun it",
                plist(base, from).display()
            )));
        }
        text = text.replacen(&old, &new, 1);
    }
    Ok(text)
}

/// The PID of the daemon `label` when it runs, read without privilege.
pub(crate) fn pid(sys: &dyn System, label: &str) -> Option<u32> {
    let out = sys
        .query(&Cmd::new("launchctl").args(["print", &format!("system/{label}")]))
        .ok()
        .filter(|o| o.ok())?;
    out.stdout
        .lines()
        .find_map(|l| l.trim().strip_prefix("pid = ")?.parse().ok())
}

/// The selected daemon and its PID and, during a handover, the outgoing one draining:
/// `<label>, PID <pid>; outgoing <label>, PID <pid>`.
pub(crate) fn detail(sys: &dyn System) -> Option<String> {
    let base = launchd_label(sys, Service::Builder, true);
    let base = base.as_str();
    let slot = selected(sys);
    let name = |slot: Slot, pid: Option<u32>| match pid {
        Some(pid) => format!("{}, PID {pid}", label(base, slot)),
        None => label(base, slot),
    };
    let mut out = name(slot, pid(sys, &label(base, slot)));
    if let Some(old) = pid(sys, &label(base, slot.other())) {
        out.push_str(&format!("; outgoing {}", name(slot.other(), Some(old))));
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Output;
    use crate::sys::fake::Fake;

    fn base() -> String {
        Service::Builder.label()
    }

    fn spec() -> Spec {
        Spec {
            service: Service::Builder,
            program: PathBuf::from("/opt/homebrew/bin/hgl-ai"),
            args: vec!["builder".into(), "run".into()],
            env: vec![("PATH".into(), "/usr/bin".into())],
            log: None,
        }
    }

    #[test]
    fn a_restarted_daemon_is_retired_only_when_the_other_is_selected() {
        for (text, a, b) in [
            (None, false, false),
            (Some("a\n"), false, true),
            (Some("b"), true, false),
            (Some("start b\n"), false, false),
            (Some("switch b\n"), true, false),
            (Some("garbage"), false, false),
        ] {
            assert_eq!(retired(Slot::A, text), a, "{text:?}");
            assert_eq!(retired(Slot::B, text), b, "{text:?}");
        }
    }

    #[test]
    fn each_slot_names_its_label_slot_and_ready_file() {
        let home = Path::new("/Library/_hgl-build");
        let a = render(&spec(), &base(), Slot::A, "_hgl-build", home);
        let b = render(&spec(), &base(), Slot::B, "_hgl-build", home);
        assert!(
            a.contains("<key>Label</key>\n  <string>io.github.hhenson.hgl-ai.builder</string>")
        );
        assert!(b.contains(
            "<key>Label</key>\n  <string>io.github.hhenson.hgl-ai.builder-next</string>"
        ));
        assert!(b.contains(
            "<string>run</string>\n    <string>--launchd-slot</string>\n    <string>b</string>\n    \
             <string>--ready-file</string>\n    \
             <string>/Library/_hgl-build/.local/share/hgl-ai/builder-b.ready</string>"
        ));
        assert!(a.contains("<key>UserName</key>\n  <string>_hgl-build</string>"));
        // Both log where root owns the directory, to one file.
        assert!(b.contains("<string>/Library/Logs/hgl-ai/builder.log</string>"));
        // `builder handover` derives the standby's from the selected one's.
        assert_eq!(retarget(&a, &base(), Slot::A, home).unwrap(), b);
        assert_eq!(retarget(&b, &base(), Slot::B, home).unwrap(), a);
        // Not one of ours: refused.
        let plain = render_launchd_daemon(&spec(), "_hgl-build", home);
        assert!(retarget(&plain, &base(), Slot::A, home).is_err());
        assert!(retarget(&a, &base(), Slot::B, home).is_err());
    }

    /// `doctor`: the journal's daemon, and the outgoing one while it drains.
    #[test]
    fn the_detail_names_the_selected_and_the_outgoing_daemon() {
        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), Os::MacOs);
        let running = std::rc::Rc::new(std::cell::RefCell::new(vec![
            "io.github.hhenson.hgl-ai.builder",
        ]));
        let r = running.clone();
        f.on(move |c| {
            let target = c.args.last().cloned().unwrap_or_default();
            match r
                .borrow()
                .iter()
                .position(|l| target == format!("system/{l}"))
            {
                Some(i) => Output::success(format!("\tstate = running\n\tpid = {}\n", 40 + i)),
                None => Output::failure(113, "Could not find service"),
            }
        });
        assert_eq!(selected(&f), Slot::A, "no journal");
        assert_eq!(
            detail(&f).unwrap(),
            "io.github.hhenson.hgl-ai.builder, PID 40"
        );
        f.system_files
            .borrow_mut()
            .insert(journal_path(), "b\n".into());
        running
            .borrow_mut()
            .push("io.github.hhenson.hgl-ai.builder-next");
        assert_eq!(selected(&f), Slot::B);
        assert_eq!(
            detail(&f).unwrap(),
            "io.github.hhenson.hgl-ai.builder-next, PID 41; outgoing io.github.hhenson.hgl-ai.builder, PID 40"
        );
        f.system_files
            .borrow_mut()
            .insert(journal_path(), "start b\n".into());
        assert_eq!(
            selected(&f),
            Slot::A,
            "the incumbent until its replacement is ready"
        );
    }
}
