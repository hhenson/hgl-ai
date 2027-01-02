//! Select the client executable of a local build or test service, or of a turn.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read as _, Write as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::Invocation;

/// Roles names here the program that serves the turn (hgl-ai#8575).
const ROLES_CLIENT: &str = "HGL_AI_ROLES_CLIENT";

#[derive(Debug, Default, PartialEq, Eq)]
struct Selection {
    serving: [Option<PathBuf>; 2],
    paired_fallback: Option<PathBuf>,
    warn: bool,
}

impl Selection {
    fn execute(
        &self,
        installed: &Path,
        mut exec: impl FnMut(&Path) -> io::Error,
        warn: impl FnOnce(),
    ) -> io::Error {
        let mut failed = false;
        for client in self.serving.iter().flatten() {
            let _ = exec(client);
            failed = true;
        }
        if self.warn || failed {
            warn();
        }
        if let Some(fallback) = &self.paired_fallback
            && !self.serving.iter().flatten().any(|path| path == fallback)
        {
            let _ = exec(fallback);
        }
        exec(installed)
    }
}

pub fn execute(root: &Path, run: Invocation<'_>) -> io::Result<i32> {
    let installed = root.join(run.program);
    let selection = in_turn(run.unit, std::env::var_os(ROLES_CLIENT)).unwrap_or_else(|| {
        managed_home(root, run.unit, run.group, &installed)
            .map_or_else(Selection::default, |home| resolve(home, run.unit))
    });
    Err(selection.execute(
        &installed,
        |program| Command::new(program).args(run.argv).exec(),
        || {
            let _ = writeln!(
                io::stderr(),
                "hgl-ai: cannot run the serving {} client, using the last installed program",
                run.unit
            );
        },
    ))
}

/// The client of the turn that this command is in. It lives as long as the turn's run.
fn in_turn(unit: &str, client: Option<OsString>) -> Option<Selection> {
    let client = client
        .map(PathBuf::from)
        .filter(|path| unit == "roles" && path.is_absolute())?;
    Some(Selection {
        serving: [Some(client), None],
        ..Selection::default()
    })
}

fn managed_home<'a>(root: &'a Path, unit: &str, group: &str, installed: &Path) -> Option<&'a Path> {
    if !matches!(
        (unit, group),
        ("builder", "build" | "builder") | ("tester", "test")
    ) || !root.ends_with(".local/bin/v3")
    {
        return None;
    }
    let home = root.parent()?.parent()?.parent()?;
    // A seat wrapper owns its argument restrictions.
    let mut prefix = [0; 2];
    File::open(installed).ok()?.read_exact(&mut prefix).ok()?;
    (prefix != *b"#!" && !home.join("queue-bridge").is_dir()).then_some(home)
}

fn resolve(home: &Path, unit: &str) -> Selection {
    match std::env::consts::OS {
        "macos" => mac(home, unit),
        "linux" => {
            let pair = Path::new("/opt")
                .join("hgl-v3/units")
                .join(unit)
                .join("bin");
            linux(
                home,
                unit,
                &pair.join(unit),
                |name| command_output(systemd_show(name)),
                |path| fs::read_link(path).ok(),
            )
        }
        _ => Selection::default(),
    }
}

fn systemd_show(name: &str) -> Command {
    // A non-login invocation can inherit a different account's bus or no bus at all.
    let runtime = format!("/run/user/{}", unsafe { libc::geteuid() });
    let mut command = Command::new("/usr/bin/systemctl");
    command
        .args([
            "--user",
            "show",
            "--property=LoadState,ActiveState,MainPID",
            name,
        ])
        .env("XDG_RUNTIME_DIR", &runtime)
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={runtime}/bus"),
        );
    command
}

fn output(program: &str, args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Option<String> {
    let mut command = Command::new(program);
    command.args(args);
    command_output(command)
}

fn command_output(mut command: Command) -> Option<String> {
    let result = command.output().ok()?;
    result.status.success().then_some(())?;
    String::from_utf8(result.stdout).ok()
}

fn mac(home: &Path, unit: &str) -> Selection {
    let Some(parent) = home.parent() else {
        return Selection::default();
    };
    let pair = parent.join("units").join(unit).join("bin");
    let executable = pair.join(unit);
    let label = format!("org.hgl-ai.v3.{unit}");
    let pid = |label: &str, path: &Path| {
        launchd_pid(
            &output("/bin/launchctl", ["print", &format!("system/{label}")])?,
            path,
        )
    };
    if !executable.is_file() {
        return bootstrap(home.join(format!("queue-{unit}")).is_dir(), || {
            pid(&label, &parent.join(format!("launch-{unit}")))
        });
    }
    let [a, b] = ["a", "b"].map(|slot| pid(&format!("{label}-{slot}"), &executable));
    let selected = mac_slot(a, b, || {
        preferred_mac_slot(&pair, &label, |plist| {
            output(
                "/usr/libexec/PlistBuddy",
                [
                    OsStr::new("-c"),
                    OsStr::new("Print Label"),
                    plist.as_os_str(),
                ],
            )
        })
    });
    let serving = selected.map(|(slot, pid)| {
        mac_image(&pair, slot, pid, || {
            output("/usr/sbin/sysctl", ["-n", "kern.bootsessionuuid"])
        })
        .unwrap_or_else(|| executable.clone())
    });
    Selection {
        warn: serving.is_none(),
        serving: [serving, None],
        paired_fallback: Some(executable),
    }
}

fn preferred_mac_slot(
    pair: &Path,
    label: &str,
    read_boot_label: impl FnOnce(&Path) -> Option<String>,
) -> Option<&'static str> {
    let selected = fs::read_to_string(pair.join("client-slot")).ok();
    let slots = ["a", "b"];
    if let Some(slot) = slots
        .into_iter()
        .find(|slot| selected.as_deref().map(str::trim) == Some(*slot))
    {
        return Some(slot);
    }
    let plist = Path::new("/Library")
        .join("LaunchDaemons")
        .join(format!("{label}-a.pair.plist"));
    let boot_label = read_boot_label(&plist)?;
    slots
        .into_iter()
        .find(|slot| boot_label.trim() == format!("{label}-{slot}"))
}

fn bootstrap(configured: bool, pid: impl FnOnce() -> Option<u32>) -> Selection {
    Selection {
        warn: configured && pid().is_none(),
        ..Selection::default()
    }
}

fn launchd_pid(text: &str, expected: &Path) -> Option<u32> {
    let mut depth = 0;
    let (mut program, mut pid) = (None, None);
    for line in text.lines().map(str::trim) {
        if line.ends_with('{') {
            depth += 1;
        } else if line == "}" {
            depth -= 1;
        } else if depth == 1 {
            if let Some(value) = line.strip_prefix("program = ") {
                program = Some(Path::new(value));
            } else if let Some(value) = line.strip_prefix("pid = ") {
                pid = positive_pid(value);
            }
        }
    }
    (program == Some(expected)).then_some(pid).flatten()
}

fn mac_slot(
    a: Option<u32>,
    b: Option<u32>,
    select: impl FnOnce() -> Option<&'static str>,
) -> Option<(&'static str, u32)> {
    match (a, b) {
        (Some(a), Some(b)) => match select()? {
            "a" => Some(("a", a)),
            "b" => Some(("b", b)),
            _ => None,
        },
        (Some(a), None) => Some(("a", a)),
        (None, Some(b)) => Some(("b", b)),
        (None, None) => None,
    }
}

fn mac_image(
    pair: &Path,
    slot: &str,
    pid: u32,
    boot: impl FnOnce() -> Option<String>,
) -> Option<PathBuf> {
    let record = fs::read_to_string(pair.join(format!("client-{slot}.pid"))).ok()?;
    let (saved_boot, saved_pid) = record.trim().split_once(' ')?;
    let boot = boot()?;
    (!boot.trim().is_empty() && saved_boot == boot.trim() && positive_pid(saved_pid) == Some(pid))
        .then(|| pair.join(format!("client-{slot}")))
}

fn positive_pid(text: &str) -> Option<u32> {
    text.parse::<u32>().ok().filter(|pid| *pid != 0)
}

fn linux(
    home: &Path,
    unit: &str,
    executable: &Path,
    show: impl Fn(&str) -> Option<String>,
    read_link: impl Fn(&Path) -> Option<PathBuf>,
) -> Selection {
    let config = home.join(".config/systemd/user");
    let a = format!("hgl-v3-{unit}-a.service");
    let b = format!("hgl-v3-{unit}-b.service");
    let single = format!("hgl-v3-{unit}.service");
    let state = |name| {
        show(name)
            .map(|text| systemd_state(&text))
            .unwrap_or_default()
    };
    let paired = executable.is_file() && [&a, &b].iter().any(|name| config.join(name).is_file());
    if paired {
        let order = if config.join("default.target.wants").join(&b).is_symlink() {
            [&b, &a]
        } else {
            [&a, &b]
        };
        let serving = order.map(|name| {
            let (loaded, active, pid) = state(name);
            let pid = pid.filter(|_| loaded && active)?;
            let path = Path::new("/proc").join(pid.to_string()).join("exe");
            let image = read_link(&path)?;
            let mut deleted = executable.as_os_str().to_owned();
            deleted.push(" (deleted)");
            (image == executable || image.as_os_str() == deleted.as_os_str()).then_some(path)
        });
        if serving.iter().any(Option::is_some) || !state(&single).1 {
            return Selection {
                warn: serving.iter().all(Option::is_none),
                serving,
                paired_fallback: Some(executable.to_owned()),
            };
        }
    }
    let (loaded, active, _) = state(&single);
    Selection {
        warn: !active && (loaded || config.join(&single).is_file()),
        ..Selection::default()
    }
}

fn systemd_state(text: &str) -> (bool, bool, Option<u32>) {
    let (mut loaded, mut active, mut pid) = (false, false, None);
    for line in text.lines() {
        match line.split_once('=') {
            Some(("LoadState", value)) => loaded = value == "loaded",
            Some(("ActiveState", value)) => active = value == "active",
            Some(("MainPID", value)) => pid = positive_pid(value),
            _ => {}
        }
    }
    (loaded, active, pid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn managed_worker_resolution_preserves_each_seat_guard() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let root = home.join(".local/bin/v3");
        let installed = home.join("builder");
        fs::write(&installed, b"native executable").unwrap();
        assert_eq!(
            managed_home(&root, "builder", "build", &installed),
            Some(home)
        );
        fs::create_dir(home.join("queue-bridge")).unwrap();
        assert_eq!(managed_home(&root, "builder", "build", &installed), None);
        fs::remove_dir(home.join("queue-bridge")).unwrap();
        fs::write(&installed, b"#!/bin/sh").unwrap();
        assert_eq!(managed_home(&root, "builder", "build", &installed), None);
    }

    #[test]
    fn a_turn_names_the_client_of_roles_alone() {
        let named = |unit, path: &str| in_turn(unit, Some(path.into()));
        let selection = named("roles", "/turn/client").unwrap();
        assert_eq!(selection.serving, [Some("/turn/client".into()), None]);
        assert!(selection.paired_fallback.is_none() && !selection.warn);
        assert_eq!(named("builder", "/turn/client"), None);
        assert_eq!(named("roles", "client"), None);
        assert_eq!(named("roles", ""), None);
        assert_eq!(in_turn("roles", None), None);
    }

    #[test]
    fn a_vanished_client_tries_the_remaining_images_and_returns_the_final_exec_error() {
        let selection = Selection {
            serving: [Some("active".into()), Some("alternate".into())],
            paired_fallback: Some("pair".into()),
            warn: false,
        };
        let mut attempted = Vec::new();
        let warned = Cell::new(false);
        let error = selection.execute(
            Path::new("installed"),
            |path| {
                attempted.push((path.to_owned(), warned.get()));
                io::Error::new(io::ErrorKind::NotFound, path.display().to_string())
            },
            || warned.set(true),
        );
        assert_eq!(
            attempted,
            [
                (PathBuf::from("active"), false),
                (PathBuf::from("alternate"), false),
                (PathBuf::from("pair"), true),
                (PathBuf::from("installed"), true),
            ]
        );
        assert_eq!(error.to_string(), "installed");
    }

    #[test]
    fn mac_consults_the_selection_only_when_both_slots_run() {
        assert_eq!(mac_slot(Some(1), None, || panic!()), Some(("a", 1)));
        assert_eq!(mac_slot(None, Some(2), || panic!()), Some(("b", 2)));
        assert_eq!(mac_slot(None, None, || panic!()), None);
        assert_eq!(mac_slot(Some(1), Some(2), || Some("b")), Some(("b", 2)));
        assert_eq!(mac_slot(Some(1), Some(2), || None), None);
    }

    #[test]
    fn mac_uses_the_boot_plist_label_when_no_selection_was_published() {
        let temp = tempfile::tempdir().unwrap();
        let pair = temp.path();
        let label = "org.hgl-ai.v3.builder";
        assert_eq!(
            preferred_mac_slot(pair, label, |plist| {
                assert_eq!(
                    plist.file_name().unwrap(),
                    "org.hgl-ai.v3.builder-a.pair.plist"
                );
                Some(format!("{label}-b\n"))
            }),
            Some("b")
        );
        fs::write(pair.join("client-slot"), "a\n").unwrap();
        assert_eq!(preferred_mac_slot(pair, label, |_| panic!()), Some("a"));
    }

    #[test]
    fn mac_retained_images_are_bound_to_the_boot_and_pid() {
        let temp = tempfile::tempdir().unwrap();
        let pair = temp.path();
        let boot = || Some("boot\n".into());
        for (record, valid) in [("boot 102", true), ("boot 103", false), ("old 102", false)] {
            fs::write(pair.join("client-b.pid"), record).unwrap();
            assert_eq!(
                mac_image(pair, "b", 102, boot),
                valid.then(|| pair.join("client-b"))
            );
        }
        fs::remove_file(pair.join("client-b.pid")).unwrap();
        assert_eq!(mac_image(pair, "b", 102, boot), None);
    }

    #[test]
    fn mac_recognizes_the_bootstrap_job_by_its_own_program_and_pid() {
        let expected = Path::new("/install/launch-builder");
        let job =
            "job = {\n program = /install/launch-builder\n pid = 42\n other = {\n pid = 9\n }\n}";
        assert_eq!(launchd_pid(job, expected), Some(42));
        assert!(!bootstrap(true, || launchd_pid(job, expected)).warn);
        assert!(bootstrap(true, || launchd_pid(job, Path::new("/elsewhere"))).warn);
        assert!(!bootstrap(false, || panic!()).warn);
    }

    #[test]
    fn linux_uses_live_slot_images_and_ignores_the_pair_after_move_back() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let executable = home.join("builder");
        fs::write(&executable, "").unwrap();
        let config = home.join(".config/systemd/user");
        let wants = config.join("default.target.wants");
        fs::create_dir_all(&wants).unwrap();
        let a = "hgl-v3-builder-a.service";
        let b = "hgl-v3-builder-b.service";
        for name in [a, b] {
            fs::write(config.join(name), "").unwrap();
        }
        std::os::unix::fs::symlink(config.join(b), wants.join(b)).unwrap();
        let show = |name: &str| {
            let (state, pid) = match name {
                name if name == a => ("active", 41),
                name if name == b => ("active", 42),
                _ => ("inactive", 0),
            };
            Some(format!(
                "LoadState=loaded\nActiveState={state}\nMainPID={pid}\n"
            ))
        };
        let selection = linux(home, "builder", &executable, show, |_| {
            Some(executable.clone())
        });
        let image = |pid: &str| Some(Path::new("/proc").join(pid).join("exe"));
        assert_eq!(selection.serving, [image("42"), image("41")]);
        assert_eq!(
            selection.paired_fallback.as_deref(),
            Some(executable.as_path())
        );
        assert!(!selection.warn);

        let uid = unsafe { libc::geteuid() };
        let runtime = format!("/run/user/{uid}");
        let bus = format!("unix:path={runtime}/bus");
        let foreign_runtime = format!("/run/user/{}", u32::from(uid == 0));
        let foreign_bus = format!("unix:path={foreign_runtime}/bus");
        let foreign = [
            (OsStr::new("XDG_RUNTIME_DIR"), OsStr::new(&foreign_runtime)),
            (
                OsStr::new("DBUS_SESSION_BUS_ADDRESS"),
                OsStr::new(&foreign_bus),
            ),
        ];
        let mut deleted = executable.as_os_str().to_owned();
        deleted.push(" (deleted)");
        for inherited in [&foreign[..0], &foreign[..]] {
            let during_roll = |name: &str| {
                let command = systemd_show(name);
                let mut env: std::collections::BTreeMap<_, _> = inherited.iter().copied().collect();
                // Apply the real child command's overrides to the simulated parent environment.
                for (key, value) in command.get_envs() {
                    if let Some(value) = value {
                        env.insert(key, value);
                    } else {
                        env.remove(key);
                    }
                }
                assert_eq!(
                    env.get(OsStr::new("XDG_RUNTIME_DIR")),
                    Some(&OsStr::new(&runtime))
                );
                assert_eq!(
                    env.get(OsStr::new("DBUS_SESSION_BUS_ADDRESS")),
                    Some(&OsStr::new(&bus))
                );
                if name == b {
                    Some("LoadState=loaded\nActiveState=activating\nMainPID=42\n".into())
                } else {
                    show(name)
                }
            };
            let selection = linux(home, "builder", &executable, during_roll, |path| {
                assert_eq!(Some(path), image("41").as_deref());
                Some(PathBuf::from(deleted.clone()))
            });
            assert_eq!(selection.serving, [None, image("41")]);
            assert!(!selection.warn);
        }

        for name in [a, b] {
            fs::remove_file(config.join(name)).unwrap();
        }
        let selection = linux(home, "builder", &executable, show, |_| panic!());
        assert_eq!(
            selection,
            Selection {
                warn: true,
                ..Selection::default()
            }
        );
    }
}
