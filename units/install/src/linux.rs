// Linux observations and changes. Never echo command output or the profile.
use anyhow::{Context, Result, anyhow, ensure};
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use crate::{
    Profile,
    managed::Managed,
    plan::{HUB, Manager, Paths, owned_dir},
    refusal::{Found, above, look},
    sweep::ROLE as SWEEP,
};

pub struct Host<'a> {
    profile: &'a Profile,
    pub server: PathBuf,
    /// Applications that run or are enabled, as last seen.
    busy: std::cell::RefCell<std::collections::BTreeSet<String>>,
}

fn output(tool: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(tool)
        .args(args)
        .stdin(Stdio::null())
        .output()?;
    ensure!(out.status.success(), "{tool} failed");
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}

/// Refuse a `file_mib` that the store's disk cannot hold, by the bytes that the store uses
/// and those that are free beside it.
pub(crate) fn store_fits(profile: &Profile, used: u64, free: u64) -> Result<()> {
    let most = used.saturating_add(free);
    ensure!(
        profile.file_bytes() <= most,
        "file_mib is {} and may be at most {} on the store's disk: the store uses {} MiB now \
         and {} MiB are free",
        profile.file_mib,
        most >> 20,
        used >> 20,
        free >> 20
    );
    Ok(())
}

fn resources(
    profile: &Profile,
    memory: &str,
    disk: &str,
    used_memory: u64,
    used_disk: u64,
) -> Result<()> {
    let available = memory
        .lines()
        .find_map(|l| l.strip_prefix("MemAvailable:"))
        .and_then(|s| s.split_whitespace().next())
        .context("memory availability")?
        .parse::<u64>()?;
    let free = disk
        .lines()
        .last()
        .and_then(|s| s.split_whitespace().nth(3))
        .context("disk availability")?
        .parse::<u64>()?;
    ensure!(
        available.saturating_mul(1024) >= profile.memory_bytes().saturating_sub(used_memory),
        "insufficient free memory for memory_mib"
    );
    store_fits(profile, used_disk, free.saturating_mul(1024))
}

/// A program of `uid`, root, in folders of root's up to `top`.
fn system_binary(path: &Path, top: &Path, uid: u32) -> Result<()> {
    let m = look(path)?;
    let found = Found::new(&m).file().owner(uid).closed();
    let found = found.any(0o111, "anybody run it");
    found.accept("unsafe system tool", path)?;
    above(path, top, uid, "unsafe folder of a system tool")
}

impl<'a> Host<'a> {
    pub fn open(p: &'a Profile) -> Result<Self> {
        ensure!(
            output("uname", &["-s"])? == "Linux" && output("uname", &["-n"])? == p.machine,
            "wrong machine"
        );
        let uid = p.uid.to_string();
        ensure!(
            output("id", &["-u"])? == uid && output("id", &["-un"])? == p.account,
            "wrong service user"
        );
        let entry = output("getent", &["passwd", &uid])?;
        let fields = entry.split(':').collect::<Vec<_>>();
        ensure!(
            fields.len() == 7
                && fields[0] == p.account
                && fields[2] == uid
                && Path::new(fields[5]) == p.home
                && matches!(fields[6], "/usr/sbin/nologin" | "/sbin/nologin"),
            "wrong account registration"
        );
        for dir in p.home.ancestors().skip(1) {
            owned_dir(dir, 0)?;
        }
        owned_dir(&p.home, p.uid)?;
        let runtime = format!("/run/user/{uid}");
        owned_dir(Path::new(&runtime), p.uid)?;
        ensure!(
            output("loginctl", &["show-user", &uid, "-p", "Linger", "--value"])? == "yes",
            "linger required"
        );
        let server = ["/usr/bin/nats-server", "/usr/local/bin/nats-server"]
            .into_iter()
            .map(PathBuf::from)
            .find(|path| path.is_file())
            .context("nats-server missing")?;
        for tool in [&server, Path::new("/usr/bin/curl")] {
            system_binary(tool, Path::new("/"), 0)?;
        }
        ensure!(
            output(server.to_str().unwrap(), &["-v"])?.starts_with("nats-server: v2."),
            "expected nats-server v2"
        );
        let host = Self {
            profile: p,
            server,
            busy: Default::default(),
        };
        let version = host
            .control(&["show", "-p", "Version", "--value"])
            .context("user manager unavailable")?;
        ensure!(!version.is_empty(), "user manager unavailable");
        Ok(host)
    }
}
/// The same as [`control`], for a caller that limits it.
pub fn user_manager(home: &Path, args: &[&str]) -> crate::sys::Cmd {
    let runtime = format!("/run/user/{}", unsafe { libc::geteuid() });
    crate::sys::Cmd::new("/usr/bin/systemctl")
        .args(["--user", "--no-ask-password", "--no-pager"])
        .args(args.iter().copied())
        .env("HOME", home.display().to_string())
        .env("XDG_RUNTIME_DIR", &runtime)
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={runtime}/bus"),
        )
        .bounded_output(1 << 16)
}

/// The user manager of this login.
pub fn control(home: &Path, args: &[&str]) -> Result<String> {
    let runtime = format!("/run/user/{}", unsafe { libc::geteuid() });
    let out = Command::new("systemctl")
        .args(["--user", "--no-ask-password", "--no-pager"])
        .args(args)
        .env("HOME", home)
        .env("XDG_RUNTIME_DIR", &runtime)
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={runtime}/bus"),
        )
        .stdin(Stdio::null())
        .output()?;
    let text = String::from_utf8(out.stdout)?;
    ensure!(
        out.status.success()
            || (args[0] == "show"
                && out.status.code() == Some(4)
                && text.lines().any(|s| s == "LoadState=not-found")),
        "user manager {} failed",
        args[0]
    );
    Ok(text.trim().to_owned())
}

impl crate::plan::Manager for Host<'_> {
    fn control(&self, args: &[&str]) -> Result<String> {
        control(&self.profile.home, args)
    }
    fn busy(&self) -> Vec<String> {
        self.busy.borrow().iter().cloned().collect()
    }

    fn server(&self) -> &Path {
        &self.server
    }
    fn url(&self) -> String {
        crate::hub::local_url(&self.profile.listen.to_string(), self.profile.client)
    }
    fn health(&self, paths: &Paths) -> Result<()> {
        health(self.profile, paths)
    }
    fn live_limits_match(&self, p: &Profile, paths: &Paths) -> Result<bool> {
        live_limits_match(p, paths)
    }
    fn loaded(&self) -> Result<String> {
        loaded(self.profile)
    }
    fn capacity(&self, paths: &Paths, used_memory: u64, used_disk: u64) -> Result<()> {
        resources(
            self.profile,
            &fs::read_to_string("/proc/meminfo")?,
            &output("df", &["-Pk", paths.root.to_str().unwrap()])?,
            used_memory,
            used_disk,
        )
    }

    fn inspect(&self, paths: &Paths, installed: bool) -> Result<Option<u32>> {
        paths.managed.check_store(&paths.root)?;
        let mut pid = None;
        self.busy.borrow_mut().clear();
        for role in crate::plan::services() {
            let path = paths.unit(role);
            let state = self.control(&[
                "show",
                "--all",
                path.file_name().unwrap().to_str().unwrap(),
                "-p",
                "LoadState,FragmentPath,DropInPaths,NeedDaemonReload,ActiveState,MainPID,\
                 UnitFileState,Id",
            ])?;
            // A hub from before the sweep has its rights changed without it.
            let there = installed && role != SWEEP;
            let (running, busy) = manager(&state, &path, &paths.managed, role == HUB, there)?;
            if role == SWEEP {
                // It waits while an apply has the hub, and nobody needs it.
                continue;
            }
            if role == HUB {
                pid = running;
            } else if busy
                || crate::pair::busy(&self.profile.home, role, |args| self.control(args))?
            {
                self.busy.borrow_mut().insert(role.to_owned());
            }
        }
        let home = &self.profile.home;
        let apart =
            crate::components::busy_beside(&crate::sys::RealSystem, &crate::root_of(home), home)?;
        self.busy.borrow_mut().extend(apart);
        let conf = paths.root.join("nats.conf");
        // Even a process that has not bound its sockets yet must not be duplicated.
        for entry in fs::read_dir("/proc")? {
            let entry = entry?;
            let Ok(id) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            let path = entry.path();
            if fs::read_to_string(path.join("comm")).is_ok_and(|s| s.trim() == "nats-server")
                && path.metadata().is_ok_and(|m| m.uid() == self.profile.uid)
            {
                ensure!(pid == Some(id), "unexpected server under service account");
            }
        }
        if let Some(id) = pid {
            let process = PathBuf::from(format!("/proc/{id}"));
            same_server(&fs::read_link(process.join("exe"))?, &self.server)?;
            ensure!(
                process.metadata()?.uid() == self.profile.uid
                    && fs::read_link(process.join("exe"))? == self.server
                    && fs::read(process.join("cmdline"))?
                        == format!("{}\0-c\0{}\0", self.server.display(), conf.display())
                            .as_bytes()
                    && paths
                        .managed
                        .read(&paths.root.join("nats.pid"))?
                        .is_some_and(|s| s.trim() == id.to_string()),
                "unknown hub process"
            );
        }
        listeners(self.profile, &output("ss", &["-H", "-ltnp"])?, pid)?;
        if pid.is_none() {
            // Also catch a wrong client address or a socket bound without listen().
            vacant(self.profile)?;
        }
        std::net::TcpListener::bind((self.profile.loopback, self.profile.local))
            .context("reserved console port in use")?;
        Ok(pid)
    }
}

/// Linux marks the program of a process so once its file is gone or replaced.
fn same_server(runs: &Path, installed: &Path) -> Result<()> {
    ensure!(
        runs.as_os_str() != format!("{} (deleted)", installed.display()).as_str(),
        "another nats-server was installed at {} since the hub started. A new version of the \
         server needs a full stop: stop the v3 services and then the hub, and run install apply",
        installed.display()
    );
    Ok(())
}

pub(crate) fn vacant(p: &Profile) -> Result<()> {
    for (addr, port) in [(p.listen, p.client), (p.loopback, p.monitor)] {
        std::net::TcpListener::bind((addr, port)).context("cannot bind requested endpoint")?;
    }
    Ok(())
}

fn monitor(p: &Profile, endpoint: &str) -> Result<serde_json::Value> {
    let url = format!("http://{}/{endpoint}", p.monitor_addr());
    let response = output(
        "/usr/bin/curl",
        &["-q", "-fsS", "--noproxy", "*", "--max-time", "10", &url],
    )?;
    Ok(serde_json::from_str(&response)?)
}

/// The hub sets this time once a reload has worked, and at its start.
pub fn loaded(p: &Profile) -> Result<String> {
    let time = monitor(p, "varz")?["config_load_time"].take();
    Ok(time
        .as_str()
        .context("the hub states no config_load_time")?
        .into())
}

fn varz_matches(varz: &serde_json::Value, p: &Profile, store: &Path) -> Result<bool> {
    let js = &varz["jetstream"];
    let config = &js["config"];
    let limits = &js["limits"];
    let why = "unreadable live JetStream limits or path";
    let max_memory = config["max_memory"].as_u64().context(why)?;
    let max_storage = config["max_storage"].as_u64().context(why)?;
    let store_dir = config["store_dir"].as_str().context(why)?;
    let consumers = limits["default_max_consumers"].as_i64().context(why)?;
    Ok(max_memory == p.memory_bytes()
        && max_storage == p.file_bytes()
        && store_dir == store.to_str().unwrap()
        && consumers == i64::from(p.stream_consumers))
}

pub fn live_limits_match(p: &Profile, paths: &Paths) -> Result<bool> {
    let store = paths.root.join("store/jetstream");
    varz_matches(&monitor(p, "varz")?, p, &store)
}

pub fn health(p: &Profile, paths: &Paths) -> Result<()> {
    ensure!(
        monitor(p, "healthz?js-enabled-only=true")?["status"] == "ok",
        "JetStream health failed"
    );
    ensure!(
        live_limits_match(p, paths)?,
        "unexpected live JetStream limits or path"
    );
    report!("server healthy, storage bounds verified");
    Ok(())
}

pub(crate) fn manager(
    text: &str,
    expected: &Path,
    managed: &Managed,
    hub: bool,
    installed: bool,
) -> Result<(Option<u32>, bool)> {
    let fields = text
        .lines()
        .filter_map(|l| l.split_once('='))
        .collect::<BTreeMap<_, _>>();
    let get = |key| {
        fields
            .get(key)
            .copied()
            .ok_or_else(|| anyhow!("user manager missing {key}"))
    };
    ensure!(
        get("Id")? == expected.file_name().unwrap().to_str().unwrap(),
        "unexpected unit alias"
    );
    crate::weight::only_own(managed, expected, get("DropInPaths")?)?;
    if get("LoadState")? == "not-found" {
        ensure!(
            !installed
                && fields.get("MainPID").is_none_or(|pid| *pid == "0")
                && get("ActiveState")? == "inactive",
            "missing or unknown service"
        );
        return Ok((None, false));
    }
    let pid = get("MainPID")?.parse::<u32>()?;
    ensure!(
        get("LoadState")? == "loaded"
            && Path::new(get("FragmentPath")?) == expected
            && expected.is_file(),
        "foreign service definition"
    );
    // Else the service may have more than its files say now.
    ensure!(
        get("NeedDaemonReload")? == "no",
        "{} changed since the user manager read it: run systemctl --user daemon-reload",
        get("Id")?
    );
    let state = get("ActiveState")?;
    if !hub {
        // The plan of the hub says whether they may stay as they are.
        let busy = get("UnitFileState")? != "disabled" || !matches!(state, "inactive" | "failed");
        return Ok((None, busy));
    }
    match (state, pid) {
        ("inactive" | "failed", 0) => Ok((None, false)),
        ("active", 1..) => Ok((Some(pid), false)),
        _ => anyhow::bail!("unexpected service state"),
    }
}

fn listeners(p: &Profile, text: &str, pid: Option<u32>) -> Result<()> {
    let mut seen = Vec::new();
    for line in text.lines() {
        let endpoint = line
            .split_whitespace()
            .nth(3)
            .context("unreadable socket table")?;
        let (addr, port) = endpoint.rsplit_once(':').context("unreadable listener")?;
        let port = port.parse::<u16>()?;
        if p.ports().contains(&port) {
            ensure!(port != p.local, "reserved console port in use");
            let id = pid.context("port occupied")?;
            let expected = if port == p.client {
                p.listen
            } else {
                p.loopback
            };
            ensure!(
                addr == expected.to_string()
                    && line.contains(&format!("pid={id},"))
                    && line.matches("pid=").count() == 1
                    && !seen.contains(&port),
                "foreign listener"
            );
            seen.push(port);
        }
    }
    ensure!(pid.is_none() || seen.len() == 2, "missing hub endpoint");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_system_tool_is_named_with_what_is_wrong() {
        use crate::refusal::tests::{chmod, file, place, why};
        let (_dir, root, uid) = place();
        let path = root.join("tool");
        file(&path, "", 0o644);
        let check = |uid| system_binary(&path, &root, uid);
        let at = path.display();
        assert_eq!(
            why(check(uid + 1)),
            format!(
                "unsafe system tool {at}: UID {uid} owns it, not {}, and its mode 0644 does not \
                 let anybody run it",
                uid + 1
            )
        );
        chmod(&path, 0o755);
        check(uid).unwrap();
        chmod(&root, 0o777);
        assert_eq!(
            why(check(uid)),
            format!(
                "unsafe folder of a system tool {}: its mode 0777 lets others write it",
                root.display()
            )
        );
    }

    fn profile() -> Profile {
        Profile {
            machine: "fixture".into(),
            account: "svc".into(),
            uid: 42,
            home: "/srv/example".into(),
            host: "work".into(),
            loopback: std::net::Ipv4Addr::LOCALHOST,
            listen: "10.0.0.8".parse().unwrap(),
            client: 18001,
            local: 18002,
            monitor: 18003,
            memory_mib: 128,
            file_mib: 256,
            stream_consumers: crate::stream_consumers(),
            reload_seconds: 30,
            reply_age_seconds: None,
            reload_check_ms: 100,
            other_hosts: vec![],
            remove_hosts: vec![],
            deploy_agents: vec![],
            remove_deploy_agents: vec![],
            sweep: None,
        }
    }

    #[test]
    fn absent_user_manager_and_conflicting_units_fail_closed() {
        let path = Path::new("hgl-v3-nats.service");
        let state = "Id=hgl-v3-nats.service\nDropInPaths=\nLoadState=not-found\nActiveState=inactive\nMainPID=0";
        let managed = Managed::new(Path::new("."), 0);
        let inspect = |text: &str, installed| manager(text, path, &managed, true, installed);
        assert!(inspect("", false).is_err());
        assert_eq!(inspect(state, false).unwrap(), (None, false));
        assert!(inspect(state, true).is_err());
        assert!(inspect(&state.replace("not-found", "masked"), false).is_err());
        assert!(inspect(&state.replace("DropInPaths=", "DropInPaths=unknown"), false).is_err());
        assert!(inspect(&state.replace("MainPID=0", "MainPID=42"), false).is_err());
    }

    #[test]
    fn a_service_may_have_a_cpu_weight_and_no_other_override() {
        use crate::weight::tests::{WEIGHT, put, weighted};
        let (dir, unit, file) = weighted(WEIGHT);
        let managed = Managed::new(dir.path(), dir.path().metadata().unwrap().uid());
        let show = |paths: &str| {
            format!(
                "Id=hgl-v3-nats.service\nLoadState=loaded\nFragmentPath={}\nDropInPaths={paths}\n\
                 NeedDaemonReload=no\nActiveState=inactive\nUnitFileState=enabled\nMainPID=0",
                unit.display()
            )
        };
        let own = file.to_str().unwrap();
        let state = |text: &str| manager(text, &unit, &managed, true, true);
        for paths in ["", own] {
            let current = show(paths);
            assert_eq!(state(&current).unwrap(), (None, false));
            let stale = current.replace("NeedDaemonReload=no", "NeedDaemonReload=yes");
            let why = state(&stale).unwrap_err().to_string();
            assert!(why.contains("systemctl --user daemon-reload"), "{why}");
        }
        // The other checks still hold.
        for (from, to) in [
            ("Id=hgl-v3-nats", "Id=other"),
            ("FragmentPath=", "FragmentPath=/other"),
            ("ActiveState=inactive", "ActiveState=activating"),
        ] {
            assert!(state(&show(own).replace(from, to)).is_err(), "{to}");
        }
        // One of another place, alone and beside the good one.
        let other = "/etc/systemd/user/service.d/weight.conf";
        assert!(state(&show(other)).is_err());
        assert!(state(&show(&format!("{own} {other}"))).is_err());

        let second = file.with_file_name("second.conf");
        put(&second, "[Service]\nNice=5\n");
        assert!(state(&show(&format!("{own} {}", second.display()))).is_err());
        fs::remove_file(second).unwrap();
        put(&file, &format!("{WEIGHT}Nice=5\n"));
        assert!(state(&show(own)).is_err());
    }

    #[test]
    fn a_replaced_server_is_named() {
        let installed = Path::new("/usr/bin/nats-server");
        same_server(installed, installed).unwrap();
        let runs = Path::new("/usr/bin/nats-server (deleted)");
        let why = same_server(runs, installed).unwrap_err().to_string();
        assert!(why.contains("another nats-server was installed"), "{why}");
    }

    #[test]
    fn ports_are_exclusive_to_the_manager_pid() {
        let p = profile();
        let table = "LISTEN 0 64 10.0.0.8:18001 *:* users:((\"nats-server\",pid=72,fd=3))
LISTEN 0 64 127.0.0.1:18003 *:* users:((\"nats-server\",pid=72,fd=5))";
        listeners(&p, table, Some(72)).unwrap();
        assert!(listeners(&p, &table.replace("18003", "18002"), Some(72)).is_err());
        assert!(listeners(&p, table, None).is_err());
        assert!(listeners(&p, table, Some(2)).is_err());
        assert!(listeners(&p, &table.replace("127.0.0.1", "0.0.0.0"), Some(72)).is_err());
        assert!(listeners(&p, "LISTEN 0 64 *:18002 *:*", None).is_err());
        assert!(listeners(&p, "", Some(72)).is_err());
        listeners(&p, "LISTEN 0 64 *:12345 *:*", None).unwrap();
    }

    #[test]
    fn private_endpoints_and_available_resources() {
        let mut p = profile();
        p.validate().unwrap();
        p.loopback = p.listen;
        assert!(p.validate().is_err());
        p = profile();
        p.local = p.client;
        assert!(p.validate().is_err());
        p = profile();
        p.listen = "0.0.0.0".parse().unwrap();
        assert!(p.validate().is_err());
        p = profile();
        let memory = "MemAvailable:  131072 kB";
        let disk = "fs 400000 0 262144 0% /";
        resources(&p, memory, disk, 0, 0).unwrap();
        p.file_mib += 1;
        assert!(resources(&p, memory, disk, 0, 0).is_err());
        resources(&p, memory, disk, 0, 1 << 20).unwrap();
        p.file_mib -= 1;
        p.memory_mib += 1;
        assert!(resources(&p, memory, disk, 0, 0).is_err());
        resources(&p, memory, disk, 1 << 20, 0).unwrap();
        p = profile();
        p.home = "/srv/../elsewhere".into();
        assert!(p.validate().is_err());
    }

    /// hgl-ai#8401
    #[test]
    fn a_limit_out_of_range_is_named_with_its_value_and_range() {
        let with = |memory_mib, file_mib| {
            let mut p = profile();
            (p.memory_mib, p.file_mib) = (memory_mib, file_mib);
            p.validate().map_err(|e| e.to_string())
        };
        for (memory, file) in [(64, 64), (4096, 65536), (4096, 65537), (4096, 4_194_304)] {
            with(memory, file).unwrap();
        }
        for file in [0, 63, 4_194_305] {
            let why = format!("file_mib is {file} and must be 64 to 4194304");
            assert_eq!(with(128, file), Err(why));
        }
        for memory in [63, 4097] {
            let why = format!("memory_mib is {memory} and must be 64 to 4096");
            assert_eq!(with(memory, 256), Err(why));
        }
    }

    /// hgl-ai#8401
    #[test]
    fn a_store_larger_than_its_disk_is_refused_with_both_figures() {
        let memory = "MemAvailable:  131072 kB";
        // 3000 MiB are free, and the store uses 1000 MiB.
        let disk = "Filesystem 1024-blocks Used Available Capacity Mounted on\n\
                    fs 9000000 5928000 3072000 66% /srv";
        let mut p = profile();
        let used = 1000 << 20;
        p.file_mib = 4000;
        resources(&p, memory, disk, 0, used).unwrap();
        p.file_mib += 1;
        let why = resources(&p, memory, disk, 0, used).unwrap_err();
        assert_eq!(
            why.to_string(),
            "file_mib is 4001 and may be at most 4000 on the store's disk: the store uses \
             1000 MiB now and 3000 MiB are free"
        );
    }

    /// hgl-ai#2777
    #[test]
    fn a_profile_names_the_deploy_agents_of_other_hosts_alone() {
        let with = |agents: &[&str], ended: &[&str]| {
            let list = |names: &[&str]| names.iter().map(|n| n.to_string()).collect();
            let mut p = profile();
            p.other_hosts = list(&["two", "three"]);
            p.deploy_agents = list(agents);
            p.remove_deploy_agents = list(ended);
            p.validate().is_ok()
        };
        let own = profile().host;
        assert!(with(&[], &[]) && with(&["two"], &[]) && with(&["two"], &["three", "gone"]));
        for agents in [&[&*own][..], &["four"], &["two", "two"], &["../two"]] {
            assert!(!with(agents, &[]), "{agents:?}");
        }
        for ended in [&["two"][..], &["three", "three"], &["../three"]] {
            assert!(!with(&["two"], ended), "{ended:?}");
        }
    }

    /// hgl-ai#3940
    #[test]
    fn a_reply_age_out_of_range_is_refused_with_the_profile() {
        let mut p = profile();
        // The hub's own profile, as `install profile` prints it, names none.
        assert!(!toml::to_string(&p).unwrap().contains("reply_age_seconds"));
        p.validate().unwrap();
        for (age, good) in [(599, false), (600, true), (86400, true), (86401, false)] {
            p.reply_age_seconds = Some(age);
            match p.validate() {
                Ok(()) => assert!(good, "{age}"),
                Err(e) => {
                    assert!(!good, "{age}: {e}");
                    assert_eq!(e.to_string(), "reply_age_seconds must be 600 to 86400");
                }
            }
        }
    }

    /// hgl-ai#5403, #5418
    #[test]
    fn a_stream_consumer_limit_out_of_range_is_refused_with_the_profile() {
        let text = toml::to_string(&profile()).unwrap();
        let old = text.replace("stream_consumers = 10000\n", "");
        assert_ne!(old, text);
        let mut p: Profile = toml::from_str(&old).unwrap();
        assert_eq!(p.stream_consumers, 10_000);
        p.validate().unwrap();
        for (limit, good) in [
            (999, false),
            (1000, true),
            (100_000, true),
            (100_001, false),
        ] {
            p.stream_consumers = limit;
            match p.validate() {
                Ok(()) => assert!(good, "{limit}"),
                Err(e) => {
                    assert!(!good, "{limit}: {e}");
                    assert_eq!(e.to_string(), "stream_consumers must be 1000 to 100000");
                }
            }
        }
    }

    #[test]
    fn health_checks_live_storage_path_and_consumer_limit() {
        let p = profile();
        let store = Path::new("/srv/store/jetstream");
        let ok = serde_json::json!({
            "jetstream": {
                "config": {
                    "max_memory": p.memory_bytes(),
                    "max_storage": p.file_bytes(),
                    "store_dir": "/srv/store/jetstream",
                },
                "limits": {
                    "default_max_consumers": p.stream_consumers,
                },
            }
        });
        assert!(varz_matches(&ok, &p, store).unwrap());
        let mut wrong = ok.clone();
        wrong["jetstream"]["limits"]["default_max_consumers"] = serde_json::json!(9999);
        assert!(!varz_matches(&wrong, &p, store).unwrap());
        wrong["jetstream"]["limits"]["default_max_consumers"] = serde_json::json!(-1);
        assert!(!varz_matches(&wrong, &p, store).unwrap());
        let mut missing = ok;
        missing["jetstream"]["limits"] = serde_json::Value::Null;
        assert!(varz_matches(&missing, &p, store).is_err());
    }

    #[test]
    fn a_profile_from_before_the_reload_wait_has_its_default() {
        let text = toml::to_string(&profile()).unwrap();
        let old = text.replace("reload_seconds = 30\nreload_check_ms = 100\n", "");
        assert_ne!(old, text);
        let mut p: Profile = toml::from_str(&old).unwrap();
        assert_eq!((p.reload_seconds, p.reload_check_ms), (30, 100));
        p.validate().unwrap();
        for bad in [0, 3601] {
            p.reload_seconds = bad;
            assert!(p.validate().is_err());
        }
        p.reload_seconds = 30;
        for bad in [9, 10_001] {
            p.reload_check_ms = bad;
            assert!(p.validate().is_err());
        }
    }
}
