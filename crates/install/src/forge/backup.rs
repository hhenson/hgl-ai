//! Hourly off-host database dump, hub store copy, restore, and `doctor` age check (FORGE-15).

use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Utc};
use hgl_ai_bus::{Bus, TickClock, TickSource, TickSubscriber, UtcClock};
use hgl_ai_config::{ForgeBackup, ForgeDatabase, ForgeInstall, ForgeServer};
use hgl_ai_proto::{FORGE_BACKUP_SCHEDULE, repo_key};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::doctor::Check;
use crate::forge::product_cmd;
use crate::forge::render::ini_path;
use crate::forge::scopes::database_file;
use crate::service::{systemd_env, systemd_word};
use crate::sys::{Cmd, RealSystem, System};
use crate::{Env, Result, io_at, other, run_ok};

mod store;
use store::Inventory;

pub const LATEST_FILE: &str = "latest.json";

/// Path under `data_dir` holding a pre-reconcile restore fence for `repo`.
pub fn restore_marker_path(data_dir: &Path, repo: &str) -> PathBuf {
    data_dir.join(format!("reconcile-pending.{}", repo_key(repo)))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct RestoreMarker {
    #[serde(default)]
    archived_by_restore: bool,
}

/// Returns `true` if `restore_from_dump` archived `repo` during restore (as opposed to an
/// operator archive that already existed in the dump or was applied independently).
pub fn restore_marker_archived_by_restore(
    sys: &dyn System,
    data_dir: &Path,
    repo: &str,
) -> Result<bool> {
    let marker = restore_marker_path(data_dir, repo);
    if !sys.exists(&marker) {
        return Ok(false);
    }
    let text = sys.read_to_string(&marker).map_err(io_at(&marker))?;
    if let Ok(parsed) = serde_json::from_str::<RestoreMarker>(&text) {
        return Ok(parsed.archived_by_restore);
    }
    Ok(false)
}

/// Consume the one-shot restore unarchive authorization in `reconcile-pending.<repo>` while
/// keeping the disk reconcile marker intact until reconciliation finishes.
pub fn clear_restore_archive_marker(sys: &dyn System, data_dir: &Path, repo: &str) -> Result<()> {
    let marker = restore_marker_path(data_dir, repo);
    if sys.exists(&marker) {
        sys.write(&marker, br#"{"archived_by_restore":false}"#, 0o600)
            .map_err(io_at(&marker))?;
    }
    Ok(())
}

/// Metadata of the newest confirmed off-host backup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LatestDump {
    pub stamp: String,
    pub unix_secs: i64,
    pub forge_dump: String,
    pub forge_dump_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_store: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_store_sha256: Option<String>,
    pub off_host_dir: String,
}

fn as_service_user_if_root(sys: &dyn System, s: &ForgeServer, cmd: Cmd) -> Cmd {
    let is_root = sys
        .query(&Cmd::new("id").arg("-u"))
        .ok()
        .is_some_and(|o| o.ok() && o.stdout.trim() == "0");
    if is_root {
        Cmd::new("runuser")
            .args(["-u", &s.run_user, "--"])
            .arg(cmd.program)
            .args(cmd.args)
    } else {
        cmd
    }
}

fn sha256_file(sys: &dyn System, p: &Path) -> Result<String> {
    let bytes = sys.read(p).map_err(io_at(p))?;
    Ok(hex::encode(Sha256::digest(&bytes)))
}

fn copy_to_off_host(sys: &dyn System, src: &Path, off_host_dir: &str, name: &str) -> Result<()> {
    sys.chmod(src, 0o600).map_err(io_at(src))?;
    if off_host_dir.starts_with('/') {
        let dir = Path::new(off_host_dir);
        sys.mkdir(dir).map_err(io_at(dir))?;
        sys.chmod(dir, 0o700).map_err(io_at(dir))?;
        let tmp = dir.join(format!(".tmp.{name}"));
        let dst = dir.join(name);
        sys.copy_file(src, &tmp).map_err(io_at(&tmp))?;
        sys.chmod(&tmp, 0o600).map_err(io_at(&tmp))?;
        sys.rename(&tmp, &dst).map_err(io_at(&dst))?;
        sys.chmod(&dst, 0o600).map_err(io_at(&dst))?;
    } else {
        let dest = format!("{}/{}", off_host_dir.trim_end_matches('/'), name);
        run_ok(
            sys,
            &Cmd::new("scp").args(["-p", &src.display().to_string(), &dest]),
        )?;
    }
    Ok(())
}

struct ResumePid<'a> {
    sys: &'a dyn System,
    pid: Option<String>,
}

impl<'a> ResumePid<'a> {
    fn resume(mut self) -> Result<()> {
        if let Some(pid) = &self.pid {
            run_ok(self.sys, &Cmd::new("kill").args(["-CONT", pid]))?;
        }
        self.pid = None;
        Ok(())
    }
}

impl Drop for ResumePid<'_> {
    fn drop(&mut self) {
        if let Some(pid) = self.pid.take() {
            let _ = self.sys.run(&Cmd::new("kill").args(["-CONT", &pid]));
        }
    }
}

/// Guard that removes the quiesce watchdog active marker and reaps the watchdog process on drop.
pub struct WatchdogGuard {
    active_file: PathBuf,
    child: Option<std::process::Child>,
}

impl Drop for WatchdogGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.active_file);
        self.wait();
    }
}

impl WatchdogGuard {
    fn wait(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.wait();
        }
    }
}

fn spawn_quiesce_watchdog(
    quiesce_dir: &Path,
    nats_pid: u32,
) -> Result<Option<(WatchdogGuard, PathBuf)>> {
    spawn_quiesce_watchdog_for(quiesce_dir, std::process::id(), nats_pid)
}

/// Spawn an independent detached watchdog that sends `SIGCONT` to `nats_pid` and writes
/// `hub-quiesce.tripped` if `backup_pid` exits before releasing `hub-quiesce.active`.
pub fn spawn_quiesce_watchdog_for(
    quiesce_dir: &Path,
    backup_pid: u32,
    nats_pid: u32,
) -> Result<Option<(WatchdogGuard, PathBuf)>> {
    if !quiesce_dir.exists() {
        return Ok(None);
    }
    let state_file = quiesce_dir.join("hub-quiesce.state");
    let active_file = quiesce_dir.join("hub-quiesce.active");
    let tripped_file = quiesce_dir.join("hub-quiesce.tripped");
    let _ = std::fs::remove_file(&tripped_file);
    std::fs::write(&state_file, format!("{nats_pid}\n")).map_err(io_at(&state_file))?;
    std::fs::write(&active_file, format!("{backup_pid}\n")).map_err(io_at(&active_file))?;

    // A replacement backup or systemd stop hook may win recovery after the owner
    // dies. Serialize with them before touching markers or signaling NATS.
    let dead_lock = if cfg!(target_os = "linux") {
        let lock = sh_quote(&quiesce_dir.join("backup.lock").display().to_string());
        format!("exec 9>>{lock}; flock -x 9 || exit 1; ")
    } else {
        String::new()
    };
    let script = format!(
        "owns_marker() {{ [ \"$(cat {act} 2>/dev/null)\" = {bpid} ]; }}; \
         resume() {{ if owns_marker; then : > {tri}; kill -CONT {npid} 2>/dev/null || true; rm -f {act}; fi; }}; \
         i=0; while [ -e {act} ] && [ \"$i\" -lt 300 ]; do \
         if ! kill -0 {bpid} 2>/dev/null; then {dead_lock}resume; exit 0; fi; \
         i=$((i+1)); sleep 0.1; done; \
         resume",
        act = sh_quote(&active_file.display().to_string()),
        tri = sh_quote(&tripped_file.display().to_string()),
        bpid = backup_pid,
        npid = nats_pid,
    );
    let mut cmd = std::process::Command::new("/bin/sh");
    cmd.args(["-c", &script])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        unsafe {
            cmd.pre_exec(|| {
                let _ = libc::setsid();
                Ok(())
            });
        }
    }
    let child = cmd
        .spawn()
        .map_err(|e| other(format!("spawning quiesce recovery watchdog: {e}")))?;
    Ok(Some((
        WatchdogGuard {
            active_file,
            child: Some(child),
        },
        tripped_file,
    )))
}

fn recover_stale_quiesce_state_with(
    sys: &dyn System,
    quiesce_dir: &Path,
    proc_root: &Path,
) -> Result<()> {
    let state_file = quiesce_dir.join("hub-quiesce.state");
    if sys.exists(&state_file) {
        let txt = sys
            .read_to_string(&state_file)
            .map_err(io_at(&state_file))?;
        if let Some(pid_tok) = txt.split_whitespace().next()
            && let Ok(pid) = pid_tok.parse::<u32>()
        {
            let pid_str = pid.to_string();
            let alive = sys
                .run(&Cmd::new("kill").args(["-0", &pid_str]))
                .map_err(|e| other(format!("checking suspended PID {pid} via kill -0: {e}")))?;
            if alive.ok() {
                if proc_root.exists() {
                    let proc_pid = proc_root.join(&pid_str);
                    match read_proc_comm_and_cmdline(&proc_pid) {
                        Ok((comm, cmdline)) if is_nats_cmd(&comm, &cmdline) => {
                            run_ok(sys, &Cmd::new("kill").args(["-CONT", &pid_str]))?;
                        }
                        Ok(_) => {
                            // Recycled unrelated process; safe to remove stale marker.
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            // Exited cleanly between kill -0 and /proc read.
                        }
                        Err(e) => {
                            return Err(other(format!(
                                "cannot verify suspended PID {pid} from {} before cleanup: {e}",
                                state_file.display()
                            )));
                        }
                    }
                } else {
                    run_ok(sys, &Cmd::new("kill").args(["-CONT", &pid_str]))?;
                }
            }
        }
        sys.remove_file(&state_file).map_err(io_at(&state_file))?;
    }
    let _ = sys.remove_file(&quiesce_dir.join("hub-quiesce.active"));
    let _ = sys.remove_file(&quiesce_dir.join("hub-quiesce.tripped"));
    Ok(())
}

fn read_proc_comm_and_cmdline(proc_pid: &Path) -> std::io::Result<(String, Vec<String>)> {
    let comm = std::fs::read_to_string(proc_pid.join("comm"))?
        .trim()
        .to_string();
    let raw_cmd = std::fs::read(proc_pid.join("cmdline"))?;
    let cmdline = raw_cmd
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    Ok((comm, cmdline))
}

fn is_nats_cmd(comm: &str, cmdline: &[String]) -> bool {
    comm == "nats-server"
        || cmdline
            .first()
            .and_then(|a| Path::new(a).file_name())
            .and_then(|n| n.to_str())
            == Some("nats-server")
}

#[cfg(target_os = "linux")]
fn extract_nats_store_dir(cmdline: &[String]) -> Option<PathBuf> {
    let mut conf_path: Option<PathBuf> = None;
    let mut iter = cmdline.iter().skip(1);
    while let Some(arg) = iter.next() {
        if matches!(arg.as_str(), "-sd" | "--store_dir") {
            if let Some(val) = iter.next() {
                return Some(PathBuf::from(val));
            }
        } else if let Some(val) = arg.strip_prefix("--store_dir=") {
            return Some(PathBuf::from(val));
        } else if matches!(arg.as_str(), "-c" | "--config") {
            conf_path = iter.next().map(PathBuf::from);
        } else if let Some(val) = arg.strip_prefix("--config=") {
            conf_path = Some(PathBuf::from(val));
        }
    }
    let conf = conf_path?;
    let text = std::fs::read_to_string(&conf).ok()?;
    for line in text.lines() {
        let trimmed = line.split('#').next().unwrap_or("").trim();
        if let Some(rest) = trimmed.strip_prefix("store_dir:") {
            let unquoted = rest.trim().trim_matches('"').trim_matches('\'');
            if !unquoted.is_empty() {
                return Some(PathBuf::from(unquoted));
            }
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn proc_owner(proc_pid: &Path) -> Option<(u32, u32)> {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::metadata(proc_pid).ok().map(|m| (m.uid(), m.gid()))
}

#[cfg(target_os = "linux")]
fn store_blocks_foreign_uid(
    canon_store: &Path,
    proc_uid: u32,
    proc_gid: u32,
    self_uid: u32,
) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    if proc_uid == 0 || proc_uid == self_uid {
        return false;
    }
    for anc in canon_store.ancestors() {
        if let Ok(m) = std::fs::metadata(anc)
            && m.uid() == self_uid
        {
            let mode = m.mode() & 0o777;
            let other_blocked = (mode & 0o007) == 0;
            let group_blocked = m.gid() != proc_gid || (mode & 0o070) == 0;
            if other_blocked && group_blocked {
                return true;
            }
        }
    }
    false
}

/// Positively verify `pid` from `<store>/nats.pid` is a `nats-server` owning `store`.
#[cfg(target_os = "linux")]
fn verify_pid_is_store_nats_server(proc_root: &Path, pid: u32, store: &Path) -> Result<()> {
    let canon_store = std::fs::canonicalize(store).map_err(|e| {
        other(format!(
            "cannot canonicalize hub store {}: {e}",
            store.display()
        ))
    })?;
    let proc_pid = proc_root.join(pid.to_string());
    let (comm, cmdline) = read_proc_comm_and_cmdline(&proc_pid).map_err(|e| {
        other(format!(
            "cannot verify PID {pid} from nats.pid against {}: {e}",
            proc_pid.display()
        ))
    })?;
    if !is_nats_cmd(&comm, &cmdline) {
        return Err(other(format!(
            "PID {pid} in nats.pid is {comm:?}, not nats-server; refusing stale or recycled PID"
        )));
    }
    let has_open_fd = std::fs::read_dir(proc_pid.join("fd"))
        .ok()
        .is_some_and(|fds| {
            fds.flatten().any(|fd| {
                std::fs::read_link(fd.path()).is_ok_and(|target| target.starts_with(&canon_store))
            })
        });
    let cmd_owns_store = extract_nats_store_dir(&cmdline)
        .and_then(|sd| std::fs::canonicalize(sd).ok())
        .is_some_and(|canon_sd| canon_sd == canon_store);
    if !has_open_fd && !cmd_owns_store {
        return Err(other(format!(
            "nats-server PID {pid} cannot be positively matched to hub store {}",
            store.display()
        )));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, PartialEq, Eq)]
enum ProcStatus {
    Reaped,
    DeadSingleThread,
    Live,
    Ambiguous,
}

#[cfg(target_os = "linux")]
fn parse_proc_status(proc_pid: &Path) -> ProcStatus {
    match std::fs::read_to_string(proc_pid.join("status")) {
        Ok(status) => {
            let mut state: Option<char> = None;
            let mut threads: Option<u64> = None;
            for line in status.lines() {
                if let Some(rest) = line.strip_prefix("State:") {
                    if state.is_some() {
                        return ProcStatus::Ambiguous;
                    }
                    state = rest.trim_start().chars().next();
                } else if let Some(rest) = line.strip_prefix("Threads:") {
                    if threads.is_some() {
                        return ProcStatus::Ambiguous;
                    }
                    threads = rest.trim().parse::<u64>().ok();
                }
            }
            match (state, threads) {
                (Some('Z' | 'X'), Some(1)) => ProcStatus::DeadSingleThread,
                (Some('Z' | 'X'), _) => ProcStatus::Ambiguous,
                (Some(_), Some(_)) => ProcStatus::Live,
                _ => ProcStatus::Ambiguous,
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if matches!(
                std::fs::metadata(proc_pid),
                Err(me) if me.kind() == std::io::ErrorKind::NotFound
            ) {
                ProcStatus::Reaped
            } else {
                ProcStatus::Ambiguous
            }
        }
        Err(_) => ProcStatus::Ambiguous,
    }
}

#[cfg(target_os = "linux")]
fn proc_exited(proc_pid: &Path) -> bool {
    matches!(
        parse_proc_status(proc_pid),
        ProcStatus::Reaped | ProcStatus::DeadSingleThread
    )
}

#[cfg(target_os = "linux")]
fn proc_disjoint_foreign(
    proc_pid: &Path,
    canon_store: &Path,
    configured: Option<&Path>,
    canon_configured: Option<&Path>,
    self_uid: Option<u32>,
) -> bool {
    if canon_configured.is_some_and(|other_sd| other_sd != canon_store) {
        return true;
    }
    !configured.is_some_and(|sd| sd.starts_with(canon_store))
        && self_uid.is_some_and(|su| {
            proc_owner(proc_pid)
                .is_some_and(|(pu, pg)| store_blocks_foreign_uid(canon_store, pu, pg, su))
        })
}

/// Attempts, and the pause between them, for a `/proc` scan that could not read a process (hgl-ai#1207).
#[cfg(target_os = "linux")]
const COLD_SCAN_ATTEMPTS: u32 = 100;
#[cfg(target_os = "linux")]
const COLD_SCAN_PAUSE: std::time::Duration = std::time::Duration::from_millis(50);

/// `verify_cold_store_via_proc` for a live host. A process on the host that is not ours (another
/// hub or test hub of the same user, mid-`exec`) can have its `fd` directory unreadable for a
/// moment; the scan fails closed on it, so it runs again after `pause` while only such a read
/// failed. A store held open or configured, or a process still unreadable after the last attempt,
/// stays an error.
#[cfg(target_os = "linux")]
fn verify_cold_store_settled(
    proc_root: &Path,
    store: &Path,
    allowed_pid: Option<u32>,
    attempts: u32,
    pause: &dyn Fn(),
) -> Result<()> {
    let mut attempt = 1;
    loop {
        let mut unreadable = false;
        match scan_cold_store(proc_root, store, allowed_pid, &mut unreadable) {
            Err(_) if unreadable && attempt < attempts => {
                attempt += 1;
                pause();
            }
            res => return res,
        }
    }
}

/// One scan of `proc_root` (`/proc`): no other process holds descriptors or is configured to write `store`.
#[cfg(all(test, target_os = "linux"))]
fn verify_cold_store_via_proc(
    proc_root: &Path,
    store: &Path,
    allowed_pid: Option<u32>,
) -> Result<()> {
    scan_cold_store(proc_root, store, allowed_pid, &mut false)
}

/// `unreadable` is set when the error is a process the scan could not read, which a later scan may read.
#[cfg(target_os = "linux")]
fn scan_cold_store(
    proc_root: &Path,
    store: &Path,
    allowed_pid: Option<u32>,
    unreadable: &mut bool,
) -> Result<()> {
    let canon_store = std::fs::canonicalize(store).map_err(|e| {
        other(format!(
            "cannot canonicalize hub store {}: {e}",
            store.display()
        ))
    })?;
    let entries = std::fs::read_dir(proc_root).map_err(|e| {
        other(format!(
            "cannot inspect {} to verify cold hub store {}: {e}",
            proc_root.display(),
            store.display()
        ))
    })?;
    let self_pid = std::process::id();
    let self_uid = proc_owner(&proc_root.join(self_pid.to_string())).map(|(u, _)| u);
    let mut active = Vec::new();
    for entry_res in entries {
        let entry = entry_res.map_err(|e| {
            other(format!(
                "cannot iterate {} to verify cold hub store {}: {e}",
                proc_root.display(),
                store.display()
            ))
        })?;
        let name = entry.file_name();
        let Some(s) = name.to_str() else { continue };
        let Ok(pid) = s.parse::<u32>() else { continue };
        if pid == self_pid || allowed_pid == Some(pid) {
            continue;
        }
        let (comm, cmdline) = match read_proc_comm_and_cmdline(&entry.path()) {
            Ok(v) => v,
            Err(ie) if ie.kind() == std::io::ErrorKind::NotFound || proc_exited(&entry.path()) => {
                continue;
            }
            Err(ie) => {
                *unreadable = true;
                return Err(other(format!(
                    "cannot inspect PID {pid} identity/descriptors for cold hub store {}: {ie}",
                    store.display()
                )));
            }
        };
        let nats = is_nats_cmd(&comm, &cmdline);
        let configured_sd = if nats {
            extract_nats_store_dir(&cmdline)
        } else {
            None
        };
        let canon_configured = configured_sd
            .as_deref()
            .and_then(|p| std::fs::canonicalize(p).ok());
        if canon_configured.as_ref() == Some(&canon_store) {
            // Writer configured for this store even between descriptor opens.
            active.push(pid);
            continue;
        }
        let allow_inaccessible_fd = || {
            !nats
                || proc_exited(&entry.path())
                || proc_disjoint_foreign(
                    &entry.path(),
                    &canon_store,
                    configured_sd.as_deref(),
                    canon_configured.as_deref(),
                    self_uid,
                )
        };
        let fd_dir = entry.path().join("fd");
        match std::fs::read_dir(&fd_dir) {
            Ok(fds) => {
                let mut matched_fd = false;
                for fd_res in fds {
                    let fd = match fd_res {
                        Ok(f) => f,
                        Err(fe)
                            if fe.kind() == std::io::ErrorKind::NotFound
                                || proc_exited(&entry.path()) =>
                        {
                            continue;
                        }
                        Err(fe) => {
                            *unreadable = true;
                            return Err(other(format!(
                                "cannot read descriptor entry for PID {pid} on hub store {}: {fe}",
                                store.display()
                            )));
                        }
                    };
                    match std::fs::read_link(fd.path()) {
                        Ok(target) if target.starts_with(&canon_store) => {
                            active.push(pid);
                            matched_fd = true;
                            break;
                        }
                        Ok(_) => {}
                        Err(le) if le.kind() == std::io::ErrorKind::NotFound => {}
                        Err(le) if !allow_inaccessible_fd() => {
                            *unreadable = true;
                            return Err(other(format!(
                                "cannot inspect descriptor link of nats-server PID {pid} ({le}) for hub store {}",
                                store.display()
                            )));
                        }
                        Err(_) => {}
                    }
                }
                // A privileged reader can enumerate an empty fd dir on a zombie leader while a
                // surviving sibling thread still holds the store open (`Z/2` or ambiguous status).
                if !matched_fd
                    && nats
                    && !proc_disjoint_foreign(
                        &entry.path(),
                        &canon_store,
                        configured_sd.as_deref(),
                        canon_configured.as_deref(),
                        self_uid,
                    )
                    && parse_proc_status(&entry.path()) == ProcStatus::Ambiguous
                {
                    active.push(pid);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) if !allow_inaccessible_fd() => {
                *unreadable = true;
                return Err(other(format!(
                    "cannot verify inaccessible descriptors of nats-server PID {pid} ({e}) for hub store {}",
                    store.display()
                )));
            }
            Err(_) => {}
        }
    }
    if !active.is_empty() {
        return Err(other(format!(
            "refusing unquiesced tar of active hub store {} (open or configured by pids {active:?})",
            store.display(),
        )));
    }
    Ok(())
}

fn snapshot_hub_store(
    sys: &dyn System,
    quiesce_dir: &Path,
    staging: &Path,
    archive: &Path,
    store: &Path,
    _proc_root: &Path,
) -> Result<u64> {
    let pid_file = crate::nats::pid_path(store);
    let snap_dir = staging.join("hub-snapshot");
    let (source, archive_root) = if sys.exists(&pid_file) {
        let pid_text = sys.read_to_string(&pid_file).map_err(io_at(&pid_file))?;
        let pid: u32 = pid_text
            .trim()
            .parse()
            .map_err(|_| other(format!("unreadable {} PID", pid_file.display())))?;
        let pid_str = pid.to_string();
        run_ok(sys, &Cmd::new("kill").args(["-0", &pid_str]))?;
        #[cfg(target_os = "linux")]
        {
            verify_pid_is_store_nats_server(_proc_root, pid, store)?;
            verify_cold_store_settled(_proc_root, store, Some(pid), COLD_SCAN_ATTEMPTS, &|| {
                std::thread::sleep(COLD_SCAN_PAUSE)
            })?;
        }
        sys.mkdir(&snap_dir).map_err(io_at(&snap_dir))?;
        sys.chmod(&snap_dir, 0o700).map_err(io_at(&snap_dir))?;

        // Arm independent recovery watchdog outside staging before SIGSTOP so unit or process
        // termination never loses recovery state or leaves NATS suspended.
        let watchdog = spawn_quiesce_watchdog(quiesce_dir, pid)?;
        sys.say("hub store backup: briefly pausing NATS to capture JetStream files");
        run_ok(sys, &Cmd::new("kill").args(["-STOP", &pid_str]))?;
        let guard = ResumePid {
            sys,
            pid: Some(pid_str),
        };
        let copy_res = (|| {
            let source = Inventory::read(store)?;
            source.verify_hub(store)?;
            run_ok(
                sys,
                &Cmd::new("cp").args([
                    "-a",
                    &format!("{}/.", store.display()),
                    &snap_dir.display().to_string(),
                ]),
            )?;
            Ok::<_, crate::Error>(source)
        })();
        let resume_res = guard.resume();
        let tripped = watchdog.is_some_and(|(mut guard, tripped)| {
            if resume_res.is_err() {
                guard.wait();
            }
            drop(guard);
            tripped.exists()
        });
        if resume_res.is_ok() {
            let _ = sys.remove_file(&quiesce_dir.join("hub-quiesce.state"));
            sys.say("hub store backup: NATS resumed");
        }
        let _ = sys.remove_file(&quiesce_dir.join("hub-quiesce.tripped"));
        resume_res?;
        if tripped {
            return Err(other(
                "hub store quiescence watchdog resumed NATS before the capture finished",
            ));
        }
        let source = copy_res?;
        let snap_pid = crate::nats::pid_path(&snap_dir);
        sys.remove_file(&snap_pid).map_err(io_at(&snap_pid))?;
        source.verify_capture("copy", &Inventory::read(&snap_dir)?)?;
        (source, snap_dir.as_path())
    } else {
        #[cfg(target_os = "linux")]
        verify_cold_store_settled(_proc_root, store, None, COLD_SCAN_ATTEMPTS, &|| {
            std::thread::sleep(COLD_SCAN_PAUSE)
        })?;
        #[cfg(not(target_os = "linux"))]
        {
            let out = sys
                .query(&Cmd::new("lsof").args(["+D", &store.display().to_string()]))
                .map_err(|e| other(format!("cannot run lsof to verify cold hub store: {e}")))?;
            if !out.stdout.trim().is_empty() {
                return Err(other(format!(
                    "refusing unquiesced tar of active hub store {} without {}",
                    store.display(),
                    pid_file.display()
                )));
            }
        }
        let source = Inventory::read(store)?;
        source.verify_hub(store)?;
        (source, store)
    };
    run_ok(
        sys,
        &Cmd::new("tar").args([
            "-czf",
            &archive.display().to_string(),
            "-C",
            &archive_root.display().to_string(),
            ".",
        ]),
    )?;
    if archive_root == snap_dir {
        sys.remove_dir_all(&snap_dir).map_err(io_at(&snap_dir))?;
    }
    let unpacked = staging.join("hub-archive-check");
    sys.mkdir(&unpacked).map_err(io_at(&unpacked))?;
    run_ok(
        sys,
        &Cmd::new("tar").args([
            "-xzf",
            &archive.display().to_string(),
            "-C",
            &unpacked.display().to_string(),
        ]),
    )?;
    source.verify_capture("archive", &Inventory::read(&unpacked)?)?;
    Ok(source.bytes())
}

/// Resolve the hub JetStream store path required for both `forge backup` and `doctor`:
/// an explicit override (such as `[server].store_dir` when a hub runs on this host) wins over
/// `[forge_install.backup].hub_store_dir`, matching what `hgl-ai forge backup` archives.
pub fn required_hub_store(b: &ForgeBackup, configured_hub_store: Option<&Path>) -> Option<PathBuf> {
    configured_hub_store
        .map(Path::to_path_buf)
        .or_else(|| b.hub_store_dir.as_ref().map(PathBuf::from))
}

/// Run the hourly forge database dump (and hub store snapshot if configured on this host) and copy
/// it to `[forge_install.backup] off_host_dir`.
pub fn backup(
    sys: &dyn System,
    f: &ForgeInstall,
    hub_store_override: Option<&Path>,
) -> Result<Vec<String>> {
    backup_at(sys, f, hub_store_override, Utc::now())
}

fn backup_settings(f: &ForgeInstall) -> Result<(&ForgeServer, &ForgeBackup)> {
    let s = f
        .server
        .as_ref()
        .ok_or_else(|| other("no [forge_install.server] in the configuration"))?;
    let b = f
        .backup
        .as_ref()
        .ok_or_else(|| other("no [forge_install.backup] in the configuration"))?;
    Ok((s, b))
}

/// Consume scheduler ticks using the same backup path as the manual command.
pub async fn watch(
    bus: &Bus,
    env: Env,
    f: ForgeInstall,
    hub_store: Option<PathBuf>,
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    let _ = backup_settings(&f)?;
    let mut subscriber =
        TickSubscriber::durable(bus, FORGE_BACKUP_SCHEDULE, [FORGE_BACKUP_SCHEDULE])
            .await
            .map_err(|e| other(e.to_string()))?;
    println!("watching {FORGE_BACKUP_SCHEDULE} ticks");
    run_ticks(&mut subscriber, &UtcClock, shutdown, async || {
        let env = env.clone();
        let f = f.clone();
        let hub_store = hub_store.clone();
        let pass = tokio::task::spawn_blocking(move || {
            backup(&RealSystem::new(env), &f, hub_store.as_deref())
        })
        .await
        .map_err(|e| other(format!("backup worker: {e}")))?;
        match pass {
            Ok(lines) => {
                for line in lines {
                    println!("{line}");
                }
            }
            Err(e) => eprintln!("{FORGE_BACKUP_SCHEDULE} tick: {e}"),
        }
        Ok(())
    })
    .await
}

async fn run_ticks<S: TickSource, C: TickClock>(
    subscriber: &mut TickSubscriber<S, C>,
    clock: &C,
    shutdown: impl Future<Output = ()>,
    mut backup_pass: impl AsyncFnMut() -> Result<()>,
) -> Result<()> {
    tokio::pin!(shutdown);
    loop {
        let delivery = tokio::select! {
            biased;
            _ = &mut shutdown => return Ok(()),
            tick = subscriber.next(Duration::from_secs(30)) => tick,
        }
        .map_err(|e| other(e.to_string()))?;
        let Some(tick) = delivery else { continue };
        // The pull may have waited after the subscriber sampled its clock.
        if clock.now_secs() <= tick.not_after_secs() {
            backup_pass().await?;
        }
        // A completed attempt (including a busy lock or an ordinary backup error) consumes
        // the tick. An interrupted pass remains pending, subject to the freshness window.
        tick.ack().await.map_err(|e| other(e.to_string()))?;
    }
}

/// Use a fresh pair of names under backup.lock, even for two passes in the same second.
fn archive_names(sys: &dyn System, dump_dir: &Path, stamp: &str) -> (String, String) {
    for name in std::iter::once(stamp.to_string()).chain((2..).map(|n| format!("{stamp}-{n}"))) {
        let forge = format!("forge-dump-{name}.tar.gz");
        let hub = format!("hub-store-{name}.tar.gz");
        if !sys.exists(&dump_dir.join(&forge)) && !sys.exists(&dump_dir.join(&hub)) {
            return (forge, hub);
        }
    }
    unreachable!()
}

/// [`backup`] at an explicit UTC timestamp (for deterministic scripted-time tests).
pub fn backup_at(
    sys: &dyn System,
    f: &ForgeInstall,
    hub_store_override: Option<&Path>,
    now: DateTime<Utc>,
) -> Result<Vec<String>> {
    backup_at_with_proc(sys, f, hub_store_override, now, Path::new("/proc"))
}

/// [`backup_at`] with an explicit procfs root for the quiesce and cold-store PID scans. The unit
/// tests pass a fake procfs so they never depend on processes running on the host; production and
/// the path-gated integration tier use the real `/proc`.
fn backup_at_with_proc(
    sys: &dyn System,
    f: &ForgeInstall,
    hub_store_override: Option<&Path>,
    now: DateTime<Utc>,
    proc_root: &Path,
) -> Result<Vec<String>> {
    let (s, b) = backup_settings(f)?;
    let dump_dir = b.dump_dir_for(s);
    let staging = dump_dir.join(".staging");
    sys.mkdir(&dump_dir).map_err(io_at(&dump_dir))?;
    sys.chmod(&dump_dir, 0o700).map_err(io_at(&dump_dir))?;
    let lock_path = dump_dir.join("backup.lock");
    let _lock = sys.lock_exclusive(&lock_path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::WouldBlock {
            other("another `forge backup` is running")
        } else {
            io_at(&lock_path)(e)
        }
    })?;
    let stamp = now.format("%Y%m%dT%H%M%SZ").to_string();
    let (forge_name, hub_name) = archive_names(sys, &dump_dir, &stamp);
    let hub_store = required_hub_store(b, hub_store_override);

    if sys.dry_run() {
        let mut out = vec![format!(
            "would dump {} database to {}/{forge_name} and copy to {}",
            f.product,
            dump_dir.display(),
            b.off_host_dir
        )];
        if let Some(store) = hub_store.as_deref().filter(|p| sys.exists(p)) {
            out.push(format!(
                "would copy hub store {} to {}/{hub_name} and {}",
                store.display(),
                dump_dir.display(),
                b.off_host_dir
            ));
        }
        return Ok(out);
    }

    if let Some(store) = &hub_store
        && !sys.exists(store)
    {
        return Err(other(format!(
            "configured hub_store_dir {} does not exist",
            store.display()
        )));
    }

    recover_stale_quiesce_state_with(sys, &dump_dir, proc_root)?;
    sys.remove_dir_all(&staging).map_err(io_at(&staging))?;
    sys.mkdir(&staging).map_err(io_at(&staging))?;
    sys.chmod(&staging, 0o700).map_err(io_at(&staging))?;

    let staged_forge = staging.join(&forge_name);
    match s.database {
        ForgeDatabase::Sqlite3 => {
            let db_path = database_file(sys, s).map_err(other)?;
            let staged_db = staging.join("forge.db");
            let backup_sql = format!(
                ".backup '{}'",
                staged_db.display().to_string().replace('\'', "''")
            );
            run_ok(
                sys,
                &Cmd::new("sqlite3")
                    .args(["-cmd", ".timeout 30000"])
                    .arg(db_path.display().to_string())
                    .arg(backup_sql),
            )?;
            sys.chmod(&staged_db, 0o600).map_err(io_at(&staged_db))?;
            let mut tar_items = vec!["forge.db".to_string()];
            let ini = PathBuf::from(ini_path(s));
            if sys.exists(&ini) {
                let staged_ini = staging.join("app.ini");
                sys.copy_file(&ini, &staged_ini)
                    .map_err(io_at(&staged_ini))?;
                sys.chmod(&staged_ini, 0o600).map_err(io_at(&staged_ini))?;
                tar_items.push("app.ini".to_string());
            }
            run_ok(
                sys,
                &Cmd::new("tar")
                    .args([
                        "-czf",
                        &staged_forge.display().to_string(),
                        "-C",
                        &staging.display().to_string(),
                    ])
                    .args(&tar_items),
            )?;
        }
        ForgeDatabase::Postgres => {
            run_ok(
                sys,
                &as_service_user_if_root(
                    sys,
                    s,
                    product_cmd(
                        f,
                        s,
                        &[
                            "dump",
                            "--skip-repository",
                            "--skip-log",
                            "--skip-lfs-data",
                            "--skip-attachment-data",
                            "--skip-package-data",
                            "--skip-index",
                            "--skip-repo-archives",
                            "--database",
                            "postgres",
                            "--type",
                            "tar.gz",
                            "--file",
                            &staged_forge.display().to_string(),
                        ],
                    ),
                ),
            )?;
        }
    }

    // Verify both captures before publishing either archive or advancing latest.json.
    let staged_hub = hub_store
        .as_deref()
        .map(|store| {
            let archive = staging.join(&hub_name);
            let bytes = snapshot_hub_store(sys, &dump_dir, &staging, &archive, store, proc_root)?;
            Ok::<_, crate::Error>((archive, bytes))
        })
        .transpose()?;

    sys.chmod(&staged_forge, 0o600)
        .map_err(io_at(&staged_forge))?;
    let forge_sha = sha256_file(sys, &staged_forge)?;
    let local_forge = dump_dir.join(&forge_name);
    sys.rename(&staged_forge, &local_forge)
        .map_err(io_at(&local_forge))?;
    sys.chmod(&local_forge, 0o600)
        .map_err(io_at(&local_forge))?;
    copy_to_off_host(sys, &local_forge, &b.off_host_dir, &forge_name)?;

    let mut out = vec![format!(
        "forge dump: {forge_name} ({}) -> {}",
        &forge_sha[..12],
        b.off_host_dir
    )];

    let (hub_dump_name, hub_sha) = if let Some((staged_hub, bytes)) = staged_hub {
        sys.chmod(&staged_hub, 0o600).map_err(io_at(&staged_hub))?;
        let sha = sha256_file(sys, &staged_hub)?;
        let local_hub = dump_dir.join(&hub_name);
        sys.rename(&staged_hub, &local_hub)
            .map_err(io_at(&local_hub))?;
        sys.chmod(&local_hub, 0o600).map_err(io_at(&local_hub))?;
        copy_to_off_host(sys, &local_hub, &b.off_host_dir, &hub_name)?;
        out.push(format!(
            "hub store: {hub_name} ({bytes} source bytes, sha256 {}) -> {}",
            &sha[..12],
            b.off_host_dir
        ));
        (Some(hub_name), Some(sha))
    } else {
        (None, None)
    };

    let latest = LatestDump {
        stamp,
        unix_secs: now.timestamp(),
        forge_dump: forge_name,
        forge_dump_sha256: forge_sha,
        hub_store: hub_dump_name,
        hub_store_sha256: hub_sha,
        off_host_dir: b.off_host_dir.clone(),
    };
    let latest_bytes = serde_json::to_vec_pretty(&latest)
        .map_err(|e| other(format!("serializing latest.json: {e}")))?;
    let staged_latest = staging.join(LATEST_FILE);
    sys.write(&staged_latest, &latest_bytes, 0o600)
        .map_err(io_at(&staged_latest))?;
    copy_to_off_host(sys, &staged_latest, &b.off_host_dir, LATEST_FILE)?;
    let latest_path = dump_dir.join(LATEST_FILE);
    sys.rename(&staged_latest, &latest_path)
        .map_err(io_at(&latest_path))?;
    sys.chmod(&latest_path, 0o600)
        .map_err(io_at(&latest_path))?;

    let _ = sys.remove_dir_all(&staging);
    Ok(out)
}

/// Restore the forge SQLite database (and optionally the hub JetStream store) from off-host dump
/// archives before starting the services and running the reconcile pass.
pub fn restore_from_dump(
    sys: &dyn System,
    f: &ForgeInstall,
    forge_dump_archive: &Path,
    hub_store_archive: Option<&Path>,
    hub_store_target: Option<&Path>,
) -> Result<Vec<String>> {
    let s = f
        .server
        .as_ref()
        .ok_or_else(|| other("no [forge_install.server] in the configuration"))?;
    if s.database != ForgeDatabase::Sqlite3 {
        return Err(other(
            "automated restore supports SQLite databases only; restore Postgres manually before `forge reconcile`",
        ));
    }
    let db_path = database_file(sys, s).map_err(other)?;
    let data_dir = Path::new(s.data_dir.trim_end_matches('/'));
    sys.mkdir(data_dir).map_err(io_at(data_dir))?;
    // Hold the landing fence before overwriting DB or hub state; reconcile clears each marker.
    for repo in &f.repos {
        let marker = restore_marker_path(data_dir, repo);
        sys.write(&marker, br#"{"archived_by_restore":false}"#, 0o600)
            .map_err(io_at(&marker))?;
    }
    let work = db_path
        .parent()
        .unwrap_or(data_dir)
        .join(".restore-staging");
    sys.remove_dir_all(&work).map_err(io_at(&work))?;
    sys.mkdir(&work).map_err(io_at(&work))?;
    sys.chmod(&work, 0o700).map_err(io_at(&work))?;

    run_ok(
        sys,
        &Cmd::new("tar").args([
            "-xzf",
            &forge_dump_archive.display().to_string(),
            "-C",
            &work.display().to_string(),
        ]),
    )?;
    let extracted_db = [work.join("forge.db"), work.join("data/forge.db")]
        .into_iter()
        .find(|p| sys.exists(p))
        .ok_or_else(|| {
            other(format!(
                "{} holds no forge.db",
                forge_dump_archive.display()
            ))
        })?;
    let check = sys
        .query(
            &Cmd::new("sqlite3")
                .arg(extracted_db.display().to_string())
                .arg("PRAGMA integrity_check;"),
        )
        .map_err(|e| other(format!("cannot run sqlite3: {}", e.kind())))?;
    if !check.ok() || check.stdout.trim() != "ok" {
        return Err(other(format!(
            "restored database {} failed integrity check: {}",
            extracted_db.display(),
            check.detail()
        )));
    }
    for suffix in ["", "-wal", "-shm"] {
        let p = PathBuf::from(format!("{}{suffix}", db_path.display()));
        sys.remove_file(&p).map_err(io_at(&p))?;
    }
    sys.copy_file(&extracted_db, &db_path)
        .map_err(io_at(&db_path))?;
    sys.chmod(&db_path, 0o640).map_err(io_at(&db_path))?;
    let _ = sys.remove_dir_all(&work);
    run_ok(sys, &product_cmd(f, s, &["migrate"]))?;
    if !f.repos.is_empty() {
        let sql_safe = |val: &str| -> Result<String> {
            if val.is_empty()
                || !val
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            {
                return Err(other(format!("invalid forge identifier {val:?}")));
            }
            Ok(val.replace('\'', "''"))
        };
        let mut to_archive = Vec::new();
        for repo in &f.repos {
            let repo_q = sql_safe(repo)?;
            let query_sql = if let Some(owner) = f.owner.as_deref() {
                let owner_q = sql_safe(owner)?;
                format!(
                    "SELECT is_archived FROM repository WHERE lower_name = lower('{repo_q}') AND lower(owner_name) = lower('{owner_q}') LIMIT 1;"
                )
            } else {
                format!(
                    "SELECT is_archived FROM repository WHERE lower_name = lower('{repo_q}') LIMIT 1;"
                )
            };
            let q = sys
                .query(
                    &Cmd::new("sqlite3")
                        .arg("-readonly")
                        .arg(db_path.display().to_string())
                        .arg(query_sql),
                )
                .map_err(|e| other(format!("cannot run sqlite3: {}", e.kind())))?;
            if !q.ok() {
                return Err(other(format!(
                    "sqlite3 reading repository archive state failed: {}",
                    q.detail()
                )));
            }
            // Only restore-archive repositories that were active in the dump; preserve any
            // pre-existing operator archive across both restore and reconcile.
            let was_active = q.stdout.trim() == "0";
            let marker = restore_marker_path(data_dir, repo);
            let marker_json = serde_json::to_vec(&RestoreMarker {
                archived_by_restore: was_active,
            })
            .map_err(|e| other(format!("serializing restore marker: {e}")))?;
            sys.write(&marker, &marker_json, 0o600)
                .map_err(io_at(&marker))?;
            if was_active {
                to_archive.push(repo_q);
            }
        }
        if !to_archive.is_empty() {
            let mut stmts = String::from("PRAGMA busy_timeout = 30000; BEGIN IMMEDIATE; ");
            for repo_q in &to_archive {
                if let Some(owner) = f.owner.as_deref() {
                    let owner_q = sql_safe(owner)?;
                    stmts.push_str(&format!(
                        "UPDATE repository SET is_archived = 1 WHERE lower_name = lower('{repo_q}') AND lower(owner_name) = lower('{owner_q}'); "
                    ));
                } else {
                    stmts.push_str(&format!(
                        "UPDATE repository SET is_archived = 1 WHERE lower_name = lower('{repo_q}'); "
                    ));
                }
            }
            stmts.push_str("COMMIT;");
            run_ok(
                sys,
                &Cmd::new("sqlite3")
                    .arg(db_path.display().to_string())
                    .arg(stmts),
            )?;
        }
    }
    let mut out = vec![format!(
        "restored forge database {} from {}",
        db_path.display(),
        forge_dump_archive.display()
    )];

    if let (Some(archive), Some(target)) = (hub_store_archive, hub_store_target) {
        sys.remove_dir_all(target).map_err(io_at(target))?;
        sys.mkdir(target).map_err(io_at(target))?;
        run_ok(
            sys,
            &Cmd::new("tar").args([
                "-xzf",
                &archive.display().to_string(),
                "-C",
                &target.display().to_string(),
            ]),
        )?;
        out.push(format!(
            "restored hub store {} from {}",
            target.display(),
            archive.display()
        ));
    }
    Ok(out)
}

fn safe_archive_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('/')
        && !name.contains("..")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

fn parse_remote_target(off_host_dir: &str) -> Option<(&str, &str)> {
    let (host, dir) = off_host_dir.rsplit_once(':')?;
    if host.is_empty() || dir.is_empty() {
        return None;
    }
    Some((host, dir.trim_end_matches('/')))
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn verify_local_archive(
    sys: &dyn System,
    dir: &Path,
    label: &str,
    file: &str,
    expected_sha: &str,
    manifest_src: &str,
    fix: &str,
) -> std::result::Result<(), Check> {
    if !safe_archive_name(file) {
        return Err(Check::fail(
            "forge backup",
            format!("invalid off-host {label} name {file:?} in {manifest_src}"),
            fix,
        ));
    }
    let path = dir.join(file);
    if !sys.exists(&path) {
        return Err(Check::fail(
            "forge backup",
            format!("newest {label} {} is missing off-host", path.display()),
            fix,
        ));
    }
    match sha256_file(sys, &path) {
        Ok(got) if got == expected_sha => Ok(()),
        Ok(_) => Err(Check::fail(
            "forge backup",
            format!(
                "off-host {label} {} digest differs from {manifest_src}",
                path.display(),
            ),
            fix,
        )),
        Err(e) => Err(Check::fail(
            "forge backup",
            format!("cannot read off-host {label} {}: {e}", path.display()),
            fix,
        )),
    }
}

fn doctor_check_remote(
    sys: &dyn System,
    b: &ForgeBackup,
    host: &str,
    remote_dir: &str,
    require_hub: bool,
    now: DateTime<Utc>,
    fix: &str,
) -> Check {
    let manifest_ref = format!("{host}:{remote_dir}/{LATEST_FILE}");
    let read_cmd = format!("cat {}", sh_quote(&format!("{remote_dir}/{LATEST_FILE}")));
    let out = match sys.query(&Cmd::new("ssh").args(["-o", "BatchMode=yes", host, &read_cmd])) {
        Ok(o) if o.ok() => o.stdout,
        Ok(o) => {
            return Check::fail(
                "forge backup",
                format!("cannot read {manifest_ref}: {}", o.detail()),
                fix,
            );
        }
        Err(e) => {
            return Check::fail(
                "forge backup",
                format!("cannot read {manifest_ref}: {}", e.kind()),
                fix,
            );
        }
    };
    let latest: LatestDump = match serde_json::from_str(&out) {
        Ok(l) => l,
        Err(e) => {
            return Check::fail(
                "forge backup",
                format!("unreadable {manifest_ref}: {e}"),
                fix,
            );
        }
    };
    if !safe_archive_name(&latest.forge_dump) {
        return Check::fail(
            "forge backup",
            format!(
                "invalid dump name {:?} in {manifest_ref}",
                latest.forge_dump
            ),
            fix,
        );
    }
    if require_hub && (latest.hub_store.is_none() || latest.hub_store_sha256.is_none()) {
        return Check::fail(
            "forge backup",
            format!("off-host {manifest_ref} omits configured hub store archive"),
            fix,
        );
    }
    let mut checks = vec![(
        "dump",
        format!("{remote_dir}/{}", latest.forge_dump),
        latest.forge_dump_sha256.as_str(),
    )];
    if let (Some(hub_file), Some(hub_sha)) = (&latest.hub_store, &latest.hub_store_sha256) {
        if !safe_archive_name(hub_file) {
            return Check::fail(
                "forge backup",
                format!("invalid hub archive name {hub_file:?} in {manifest_ref}"),
                fix,
            );
        }
        checks.push((
            "hub store archive",
            format!("{remote_dir}/{hub_file}"),
            hub_sha.as_str(),
        ));
    }
    let sha_args: Vec<String> = checks.iter().map(|(_, p, _)| sh_quote(p)).collect();
    let sha_cmd = format!("sha256sum {}", sha_args.join(" "));
    let sha_out = match sys.query(&Cmd::new("ssh").args(["-o", "BatchMode=yes", host, &sha_cmd])) {
        Ok(o) if o.ok() => o.stdout,
        Ok(o) => {
            return Check::fail(
                "forge backup",
                format!("off-host archive check on {host} failed: {}", o.detail()),
                fix,
            );
        }
        Err(e) => {
            return Check::fail(
                "forge backup",
                format!("cannot verify off-host archives on {host}: {}", e.kind()),
                fix,
            );
        }
    };
    let mut digests = std::collections::BTreeMap::new();
    for line in sha_out.lines() {
        let mut parts = line.split_whitespace();
        if let (Some(digest), Some(path)) = (parts.next(), parts.next()) {
            digests.insert(path.to_string(), digest.to_string());
        }
    }
    for (label, path, expected) in &checks {
        match digests.get(path) {
            Some(got) if got.eq_ignore_ascii_case(expected) => {}
            Some(_) => {
                return Check::fail(
                    "forge backup",
                    format!("off-host {label} {host}:{path} digest differs from {manifest_ref}"),
                    fix,
                );
            }
            None => {
                return Check::fail(
                    "forge backup",
                    format!("newest {label} {host}:{path} is missing off-host"),
                    fix,
                );
            }
        }
    }
    check_manifest_age(b, &latest, now, fix)
}

fn check_manifest_age(
    b: &ForgeBackup,
    latest: &LatestDump,
    now: DateTime<Utc>,
    fix: &str,
) -> Check {
    let now_secs = now.timestamp();
    if latest.unix_secs > now_secs + 300 {
        return Check::fail(
            "forge backup",
            format!("newest dump {} has a future timestamp", latest.stamp),
            fix,
        );
    }
    let age_secs = now_secs.saturating_sub(latest.unix_secs);
    if age_secs > b.max_dump_age_secs as i64 {
        let mins = age_secs / 60;
        let limit_mins = b.max_dump_age_secs / 60;
        return Check::fail(
            "forge backup",
            format!(
                "newest dump {} is {mins}m old (limit {limit_mins}m)",
                latest.forge_dump
            ),
            fix,
        );
    }
    let age_mins = age_secs / 60;
    Check::ok(
        "forge backup",
        format!(
            "newest dump {} ({age_mins}m old) on {}",
            latest.forge_dump, b.off_host_dir
        ),
    )
}

/// `doctor` check for `[forge_install.backup]` (FORGE-15): fails when the newest off-host dump
/// (or configured hub store archive) is missing, unreadable, inconsistent, or older than
/// `[forge_install.backup] max_dump_age_secs` (default 2h).
pub fn doctor_check(
    sys: &dyn System,
    f: &ForgeInstall,
    s: &ForgeServer,
    now: DateTime<Utc>,
) -> Check {
    doctor_check_for(sys, f, s, None, now)
}

/// [`doctor_check`] with an optional explicit hub store path (such as `[server].store_dir` when
/// the hub runs on this host), matching [`required_hub_store`] used by `backup`.
pub fn doctor_check_for(
    sys: &dyn System,
    f: &ForgeInstall,
    _s: &ForgeServer,
    configured_hub_store: Option<&Path>,
    now: DateTime<Utc>,
) -> Check {
    let Some(b) = &f.backup else {
        return Check::ok("forge backup", "not configured");
    };
    let require_hub = required_hub_store(b, configured_hub_store).is_some();
    let fix = "run `hgl-ai forge backup` or `hgl-ai schedule trigger forge-backup`, then verify the hourly backup trigger";
    if !b.off_host_dir.starts_with('/') {
        let Some((host, remote_dir)) = parse_remote_target(&b.off_host_dir) else {
            return Check::fail(
                "forge backup",
                format!("unsupported off_host_dir {:?}", b.off_host_dir),
                fix,
            );
        };
        return doctor_check_remote(sys, b, host, remote_dir, require_hub, now, fix);
    }
    let off_dir = Path::new(&b.off_host_dir);
    let off_latest = off_dir.join(LATEST_FILE);
    let manifest_src = off_latest.display().to_string();
    let text = match sys.read_to_string(&off_latest) {
        Ok(t) => t,
        Err(e) => {
            return Check::fail(
                "forge backup",
                format!("cannot read {manifest_src}: {}", e.kind()),
                fix,
            );
        }
    };
    let latest: LatestDump = match serde_json::from_str(&text) {
        Ok(l) => l,
        Err(e) => {
            return Check::fail(
                "forge backup",
                format!("unreadable {manifest_src}: {e}"),
                fix,
            );
        }
    };
    if let Err(fail) = verify_local_archive(
        sys,
        off_dir,
        "dump",
        &latest.forge_dump,
        &latest.forge_dump_sha256,
        &manifest_src,
        fix,
    ) {
        return fail;
    }
    if require_hub && (latest.hub_store.is_none() || latest.hub_store_sha256.is_none()) {
        return Check::fail(
            "forge backup",
            format!("off-host {manifest_src} omits configured hub store archive"),
            fix,
        );
    }
    if let Some(hub_file) = &latest.hub_store {
        let Some(hub_sha) = &latest.hub_store_sha256 else {
            return Check::fail(
                "forge backup",
                format!("off-host {manifest_src} omits digest for {hub_file}"),
                fix,
            );
        };
        if let Err(fail) = verify_local_archive(
            sys,
            off_dir,
            "hub store archive",
            hub_file,
            hub_sha,
            &manifest_src,
            fix,
        ) {
            return fail;
        }
    }
    check_manifest_age(b, &latest, now, fix)
}

pub fn backup_unit_names(f: &ForgeInstall) -> (String, String) {
    (
        format!("{}-backup.service", f.product),
        format!("{}-backup.timer", f.product),
    )
}

/// Systemd oneshot service unit for hourly forge backups.
pub fn backup_service(exe: &Path, config: &Path, f: &ForgeInstall, s: &ForgeServer) -> String {
    render_backup_service(exe, config, f, s, None)
}

fn recovery_shell(dump_dir: &Path) -> String {
    let state_file = dump_dir.join("hub-quiesce.state");
    let active_file = dump_dir.join("hub-quiesce.active");
    format!(
        "f={st}; if [ -s \"$f\" ]; then read -r pid _ < \"$f\"; \
         case \"$pid\" in ''|*[!0-9]*) rm -f \"$f\" {act};; *) \
         if ! kill -0 \"$pid\" 2>/dev/null; then rm -f \"$f\" {act}; \
         elif [ -d /proc ] && [ ! -r \"/proc/$pid/comm\" ]; then \
         if ! kill -0 \"$pid\" 2>/dev/null; then rm -f \"$f\" {act}; else exit 1; fi; \
         elif [ -d /proc ] && [ \"$(cat \"/proc/$pid/comm\" 2>/dev/null)\" != \"nats-server\" ]; then \
         rm -f \"$f\" {act}; \
         elif kill -CONT \"$pid\" 2>/dev/null; then rm -f \"$f\" {act}; \
         else exit 1; fi;; esac; fi",
        st = sh_quote(&state_file.display().to_string()),
        act = sh_quote(&active_file.display().to_string()),
    )
}

fn locked_recovery_shell(dump_dir: &Path) -> String {
    let lock = sh_quote(&dump_dir.join("backup.lock").display().to_string());
    let state = sh_quote(&dump_dir.join("hub-quiesce.state").display().to_string());
    let recover = sh_quote(&recovery_shell(dump_dir));
    format!("if [ -s {state} ]; then exec flock -n -E 0 {lock} /bin/sh -c {recover}; fi")
}

fn render_backup_service(
    exe: &Path,
    config: &Path,
    f: &ForgeInstall,
    s: &ForgeServer,
    credential: Option<&Path>,
) -> String {
    let data = s.data_dir.trim_end_matches('/');
    let dump_dir = f
        .backup
        .as_ref()
        .map_or_else(|| PathBuf::from(data).join("backup"), |b| b.dump_dir_for(s));
    let (description, service, watch_arg, env_cred, install) = match credential {
        Some(path) => (
            "scheduled",
            "Type=simple\nRestart=on-failure\nRestartSec=10s\n",
            " --watch",
            systemd_env(hgl_ai_config::CREDENTIAL_ENV, &path.display().to_string()),
            "\n[Install]\nWantedBy=multi-user.target\n",
        ),
        None => ("hourly", "Type=oneshot\n", "", String::new(), ""),
    };
    format!(
        "[Unit]\n\
         Description={product} {description} off-host backup\n\
         After=network-online.target\n\
         \n\
         [Service]\n\
         {service}\
         KillMode=process\n\
         User={user}\n\
         Group={user}\n\
         WorkingDirectory={data}\n\
         {env_cfg}{env_cred}\
         ExecStart={exe} --config {cfg} forge backup{watch_arg}\n\
         ExecStopPost=-/bin/sh -c {rec}\n{install}",
        product = f.product,
        user = s.run_user,
        env_cfg = systemd_env("HGL_AI_CONFIG", &config.display().to_string()),
        exe = systemd_word(&exe.display().to_string()),
        cfg = systemd_word(&config.display().to_string()),
        rec = systemd_word(&locked_recovery_shell(&dump_dir)),
    )
}

/// Install and start the tick-driven service under a name distinct from the timer's oneshot.
pub fn install_watch(sys: &dyn System, f: &ForgeInstall, credential: &Path) -> Result<Vec<String>> {
    let (s, b) = backup_settings(f)?;
    watch_credential(sys, credential)?;
    let name = format!("{}-backup-watch.service", f.product);
    let unit_dir = Path::new(&s.unit_dir);
    let path = unit_dir.join(&name);
    let env = sys.env();
    let body = render_backup_service(&env.exe, &env.config_path, f, s, Some(credential));
    sys.write(&path, body.as_bytes(), 0o644)
        .map_err(io_at(&path))?;

    // A legacy unit already installed beside the watcher must use the same lock in
    // its stop hook. Replace only the previous generated hook in that unit.
    let legacy_path = unit_dir.join(backup_unit_names(f).0);
    if sys.exists(&legacy_path) {
        let legacy = sys
            .read_to_string(&legacy_path)
            .map_err(io_at(&legacy_path))?;
        let dump_dir = b.dump_dir_for(s);
        let old = format!(
            "ExecStopPost=-/bin/sh -c {}\n",
            systemd_word(&recovery_shell(&dump_dir))
        );
        let new = format!(
            "ExecStopPost=-/bin/sh -c {}\n",
            systemd_word(&locked_recovery_shell(&dump_dir))
        );
        if legacy.contains(&old) {
            sys.write(&legacy_path, legacy.replace(&old, &new).as_bytes(), 0o644)
                .map_err(io_at(&legacy_path))?;
        }
    }
    run_ok(sys, &Cmd::new(s.manager()).arg("daemon-reload"))?;
    run_ok(sys, &Cmd::new(s.manager()).args(["enable", "--now", &name]))?;
    Ok(vec![format!(
        "backup watcher: {name} enabled ({})",
        path.display()
    )])
}

pub fn watch_credential(sys: &dyn System, path: &Path) -> Result<hgl_ai_bus::Credential> {
    let credential = crate::token::read_credential(sys, path)?;
    credential
        .filter(|c| c.role() == Some(crate::users::Role::ForgeBackup.as_str()))
        .ok_or_else(|| other("forge backup watcher requires a hub NKey with role forge-backup"))
}

/// Systemd hourly timer unit for forge backups.
pub fn backup_timer(f: &ForgeInstall) -> String {
    format!(
        "[Unit]\n\
         Description={product} hourly off-host backup timer\n\
         \n\
         [Timer]\n\
         OnCalendar=hourly\n\
         Persistent=true\n\
         \n\
         [Install]\n\
         WantedBy=timers.target\n",
        product = f.product,
    )
}

/// Install and enable the hourly backup service and timer units under `s.unit_dir`.
pub fn install_timer(sys: &dyn System, f: &ForgeInstall) -> Result<Vec<String>> {
    let s = f
        .server
        .as_ref()
        .ok_or_else(|| other("no [forge_install.server] in the configuration"))?;
    let _ = f
        .backup
        .as_ref()
        .ok_or_else(|| other("no [forge_install.backup] in the configuration"))?;
    let (svc_name, timer_name) = backup_unit_names(f);
    let unit_dir = Path::new(&s.unit_dir);
    let svc_path = unit_dir.join(&svc_name);
    let timer_path = unit_dir.join(&timer_name);
    let env = sys.env();
    let svc_body = backup_service(&env.exe, &env.config_path, f, s);
    let timer_body = backup_timer(f);
    sys.write(&svc_path, svc_body.as_bytes(), 0o644)
        .map_err(io_at(&svc_path))?;
    sys.write(&timer_path, timer_body.as_bytes(), 0o644)
        .map_err(io_at(&timer_path))?;
    run_ok(sys, &Cmd::new(s.manager()).arg("daemon-reload"))?;
    run_ok(
        sys,
        &Cmd::new(s.manager()).args(["enable", "--now", &timer_name]),
    )?;
    Ok(vec![format!(
        "backup timer: {timer_name} enabled ({})",
        timer_path.display()
    )])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doctor::Level;
    use crate::sys::Output;
    use crate::sys::fake::Fake;
    use hgl_ai_bus::{ScriptedClock, TickMessage};
    use hgl_ai_proto::timer::secs_to_stamp;
    use hgl_ai_proto::{Event, EventKind, TickEvent};

    #[tokio::test(start_paused = true)]
    async fn watcher_runs_matching_scheduled_and_manual_ticks_once_while_fresh() {
        struct Msg {
            seq: u64,
            subject: String,
            payload: Vec<u8>,
        }

        impl TickMessage for Msg {
            fn seq(&self) -> u64 {
                self.seq
            }
            fn subject(&self) -> &str {
                &self.subject
            }
            fn published_at(&self) -> DateTime<Utc> {
                DateTime::UNIX_EPOCH
            }
            fn payload(&self) -> &[u8] {
                &self.payload
            }
            async fn ack(&self) -> hgl_ai_bus::Result<()> {
                Ok(())
            }
            async fn nak(&self, _: Duration) -> hgl_ai_bus::Result<()> {
                unreachable!()
            }
        }

        struct Source {
            ticks: std::collections::VecDeque<Msg>,
            clock: ScriptedClock,
        }

        impl TickSource for Source {
            type Msg = Msg;

            fn is_durable(&self) -> bool {
                true
            }

            fn cursor(&self) -> Option<u64> {
                None
            }

            async fn next_raw(&mut self, _: Duration) -> hgl_ai_bus::Result<Option<Msg>> {
                let msg = self
                    .ticks
                    .pop_front()
                    .ok_or_else(|| hgl_ai_bus::BusError::Nats("end of scripted ticks".into()))?;
                if msg.seq == 6 {
                    self.clock.advance(2);
                }
                Ok(Some(msg))
            }
        }

        let clock = ScriptedClock::new(100);
        let ticks = [
            (1, "other", 1, 110, false),
            (2, FORGE_BACKUP_SCHEDULE, 1, 99, false),
            (3, FORGE_BACKUP_SCHEDULE, 2, 110, false),
            (4, FORGE_BACKUP_SCHEDULE, 2, 110, false),
            (5, FORGE_BACKUP_SCHEDULE, 3, 110, true),
            (6, FORGE_BACKUP_SCHEDULE, 4, 101, true),
        ]
        .into_iter()
        .map(|(stream_seq, schedule, seq, expiry, manual)| {
            let due = secs_to_stamp(90);
            let mut ev = Event::new(
                format!("tick-{schedule}-{seq}"),
                due.clone(),
                "scheduler".into(),
                EventKind::Tick,
            );
            ev.tick = Some(TickEvent {
                schedule: schedule.into(),
                seq,
                due,
                not_after: secs_to_stamp(expiry),
                manual,
            });
            Msg {
                seq: stream_seq,
                subject: EventKind::Tick.subject(),
                payload: serde_json::to_vec(&ev).unwrap(),
            }
        })
        .collect();
        let source = Source {
            ticks,
            clock: clock.clone(),
        };
        let mut sub =
            TickSubscriber::with_parts(source, clock.clone(), [FORGE_BACKUP_SCHEDULE]).unwrap();
        let mut passes = 0;
        let result = run_ticks(&mut sub, &clock, std::future::pending(), async || {
            passes += 1;
            Ok(())
        })
        .await;
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("end of scripted ticks")
        );
        assert_eq!(passes, 2);
    }

    fn forge_with_backup(dir: &Path, remote_off_host: Option<&str>) -> ForgeInstall {
        let off = remote_off_host
            .map(str::to_string)
            .unwrap_or_else(|| dir.join("second-host/dumps").display().to_string());
        toml::from_str(&format!(
            r#"
product = "forgejo"
lts_line = "15"
version = "15.0.12"
url = "https://forge.example"
owner = "fleet"
repos = ["one"]
binary = "/usr/local/bin/forgejo"
[server]
listen = "127.0.0.1:3000"
run_user = "forgejo"
data_dir = "{d}/forge"
download_base = "https://dl.example/dl"
releases_url = "https://dl.example/releases"
admin_token_file = "{d}/forge/admin.token"
unit_dir = "{d}/units"
[backup]
mirror_url = "{d}/second-host/repos/{{repo}}.git"
off_host_dir = "{off}"
dump_dir = "{d}/forge/backup"
hub_store_dir = "{d}/hub-store"
"#,
            d = dir.display(),
        ))
        .unwrap()
    }

    fn write_hub_fixture(path: &Path) {
        let streams = path.join("jetstream/$G/streams");
        for name in store::required_streams() {
            let stream = streams.join(name);
            std::fs::create_dir_all(&stream).unwrap();
            std::fs::write(stream.join("meta.inf"), b"stream metadata").unwrap();
            std::fs::write(stream.join("meta.sum"), b"checksum").unwrap();
        }
        let messages = streams.join("KV_HGL_STATE/msgs");
        std::fs::create_dir_all(&messages).unwrap();
        std::fs::write(messages.join("1.blk"), b"persisted state").unwrap();
    }

    #[test]
    fn backup_copies_forge_dump_and_hub_store_off_host_and_doctor_checks_age() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge_with_backup(dir.path(), None);
        let s = f.server.as_ref().unwrap();
        let sys = Fake::new(dir.path(), crate::Os::Linux);
        sys.write(
            &dir.path().join("forge/custom/conf/app.ini"),
            b"[database]\nDB_TYPE = sqlite3\nPATH = data/forge.db\n",
            0o640,
        )
        .unwrap();
        sys.write(&dir.path().join("forge/data/forge.db"), b"db", 0o640)
            .unwrap();
        write_hub_fixture(&dir.path().join("hub-store"));
        sys.on(|c| {
            if c.program == "sqlite3" {
                // Create the staged forge.db expected by tar.
                let arg = c.args.last().map(String::as_str).unwrap_or("");
                if let Some(rest) = arg.strip_prefix(".backup '")
                    && let Some(path) = rest.strip_suffix('\'')
                {
                    std::fs::write(path, b"sqlite-snapshot").unwrap();
                }
                Output::success("")
            } else if c.program == "tar" && c.args.first().map(String::as_str) == Some("-czf") {
                std::fs::write(&c.args[1], b"tar-gz-bytes").unwrap();
                Output::success("")
            } else if c.program == "tar" && c.args.first().map(String::as_str) == Some("-xzf") {
                write_hub_fixture(Path::new(&c.args[3]));
                Output::success("")
            } else {
                Output::success("")
            }
        });

        let t0 = DateTime::parse_from_rfc3339("2026-12-03T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        // Fake procfs root: the cold-store scan must not depend on processes running on the host.
        let proc_root = dir.path().join("proc");
        std::fs::create_dir_all(&proc_root).unwrap();
        let lines = backup_at_with_proc(&sys, &f, None, t0, &proc_root).unwrap();
        assert!(
            lines
                .iter()
                .any(|l| l.contains("forge-dump-20261203T100000Z.tar.gz"))
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("hub-store-20261203T100000Z.tar.gz"))
        );
        assert!(
            dir.path()
                .join("second-host/dumps/forge-dump-20261203T100000Z.tar.gz")
                .exists()
        );
        assert!(
            dir.path()
                .join("second-host/dumps/hub-store-20261203T100000Z.tar.gz")
                .exists()
        );
        assert!(dir.path().join("second-host/dumps/latest.json").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            for rel in [
                "forge/backup/forge-dump-20261203T100000Z.tar.gz",
                "forge/backup/hub-store-20261203T100000Z.tar.gz",
                "forge/backup/latest.json",
                "second-host/dumps/forge-dump-20261203T100000Z.tar.gz",
                "second-host/dumps/hub-store-20261203T100000Z.tar.gz",
                "second-host/dumps/latest.json",
            ] {
                let mode = std::fs::metadata(dir.path().join(rel))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(mode, 0o600, "{rel} mode={mode:o}");
            }
        }

        // Within 2 hours -> ok.
        let ok = doctor_check(&sys, &f, s, t0 + chrono::Duration::minutes(119));
        assert_eq!(ok.level, Level::Ok, "{ok:?}");

        // Over 2 hours -> FAIL.
        let stale = doctor_check(&sys, &f, s, t0 + chrono::Duration::seconds(7201));
        assert_eq!(stale.level, Level::Fail, "{stale:?}");
        assert!(stale.detail.contains("limit 120m"), "{stale:?}");

        let dump_dir = f.backup.as_ref().unwrap().dump_dir_for(s);
        let latest = dump_dir.join(LATEST_FILE);
        let manifest = sys.read(&latest).unwrap();
        let quiesce = dump_dir.join("hub-quiesce.state");
        sys.write(&quiesce, b"simulated in-flight backup\n", 0o600)
            .unwrap();
        let lock = sys.lock_exclusive(&dump_dir.join("backup.lock")).unwrap();
        let err = backup_at_with_proc(&sys, &f, None, t0, &proc_root).unwrap_err();
        assert!(
            err.to_string()
                .contains("another `forge backup` is running")
        );
        assert_eq!(sys.read(&latest).unwrap(), manifest);
        assert_eq!(sys.read(&quiesce).unwrap(), b"simulated in-flight backup\n");
        drop(lock);

        backup_at_with_proc(&sys, &f, None, t0, &proc_root).unwrap();
        assert!(!sys.exists(&quiesce));
        let refreshed: LatestDump = serde_json::from_slice(&sys.read(&latest).unwrap()).unwrap();
        assert_eq!(refreshed.forge_dump, "forge-dump-20261203T100000Z-2.tar.gz");
        assert_eq!(
            refreshed.hub_store.as_deref(),
            Some("hub-store-20261203T100000Z-2.tar.gz")
        );
        assert!(sys.exists(&dump_dir.join("forge-dump-20261203T100000Z.tar.gz")));
    }

    #[test]
    fn off_host_manifest_commits_before_local_and_hub_mismatch_fails_doctor() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge_with_backup(dir.path(), Some("backup@second:/srv/dumps"));
        let s = f.server.as_ref().unwrap();
        let sys = Fake::new(dir.path(), crate::Os::Linux);
        sys.write(
            &dir.path().join("forge/custom/conf/app.ini"),
            b"[database]\nDB_TYPE = sqlite3\nPATH = data/forge.db\n",
            0o640,
        )
        .unwrap();
        sys.write(&dir.path().join("forge/data/forge.db"), b"db", 0o640)
            .unwrap();
        write_hub_fixture(&dir.path().join("hub-store"));
        sys.on(|c| {
            if c.program == "sqlite3" {
                let arg = c.args.last().map(String::as_str).unwrap_or("");
                if let Some(rest) = arg.strip_prefix(".backup '")
                    && let Some(path) = rest.strip_suffix('\'')
                {
                    std::fs::write(path, b"sqlite-snapshot").unwrap();
                }
                Output::success("")
            } else if c.program == "tar" && c.args.first().map(String::as_str) == Some("-czf") {
                std::fs::write(&c.args[1], b"tar-gz-bytes").unwrap();
                Output::success("")
            } else if c.program == "tar" && c.args.first().map(String::as_str) == Some("-xzf") {
                write_hub_fixture(Path::new(&c.args[3]));
                Output::success("")
            } else if c.program == "scp"
                && c.args.last().is_some_and(|a| a.ends_with("/latest.json"))
            {
                Output::failure(1, "scp latest.json failed")
            } else {
                Output::success("")
            }
        });

        let t0 = Utc::now();
        // Fake procfs root: the cold-store scan must not depend on processes running on the host.
        let proc_root = dir.path().join("proc");
        std::fs::create_dir_all(&proc_root).unwrap();
        assert!(backup_at_with_proc(&sys, &f, None, t0, &proc_root).is_err());
        assert!(!dir.path().join("forge/backup/latest.json").exists());

        // Remote doctor check inspects off-host manifest and archives over ssh.
        let dump_sha = hex::encode(Sha256::digest(b"dump"));
        let hub_sha = hex::encode(Sha256::digest(b"hub"));
        let manifest = serde_json::to_string(&LatestDump {
            stamp: "20261203T100000Z".into(),
            unix_secs: t0.timestamp(),
            forge_dump: "forge-dump-1.tar.gz".into(),
            forge_dump_sha256: dump_sha.clone(),
            hub_store: Some("hub-store-1.tar.gz".into()),
            hub_store_sha256: Some(hub_sha),
            off_host_dir: "backup@second:/srv/dumps".into(),
        })
        .unwrap();
        let manifest_bad = manifest.clone();
        sys.on(move |c| {
            if c.program == "ssh" {
                let cmd = c.args.last().map(String::as_str).unwrap_or("");
                if cmd.starts_with("cat ") {
                    Output::success(&manifest_bad)
                } else {
                    Output::success(format!(
                        "{dump_sha}  /srv/dumps/forge-dump-1.tar.gz\n{dead}  /srv/dumps/hub-store-1.tar.gz\n",
                        dead = "0".repeat(64)
                    ))
                }
            } else {
                Output::success("")
            }
        });
        let c = doctor_check(&sys, &f, s, t0);
        assert_eq!(c.level, Level::Fail, "{c:?}");
        assert!(c.detail.contains("hub store archive"), "{c:?}");

        // Co-located hub configured only via `[server].store_dir` (no `hub_store_dir`) uses the same rule.
        let mut f_coloc = f.clone();
        f_coloc.backup.as_mut().unwrap().hub_store_dir = None;
        let hub_path = dir.path().join("hub-store");
        let c_coloc = doctor_check_for(&sys, &f_coloc, s, Some(&hub_path), t0);
        assert_eq!(c_coloc.level, Level::Fail, "{c_coloc:?}");
        assert!(c_coloc.detail.contains("hub store archive"), "{c_coloc:?}");
    }

    #[test]
    fn doctor_fails_when_latest_dump_is_missing_corrupt_or_off_host_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge_with_backup(dir.path(), None);
        let s = f.server.as_ref().unwrap();
        let sys = Fake::new(dir.path(), crate::Os::Linux);
        let now = Utc::now();

        // Missing off-host latest.json (even if local exists).
        sys.write(&dir.path().join("forge/backup/latest.json"), b"{}", 0o600)
            .unwrap();
        let c = doctor_check(&sys, &f, s, now);
        assert_eq!(c.level, Level::Fail, "{c:?}");

        // Corrupt off-host latest.json.
        sys.write(
            &dir.path().join("second-host/dumps/latest.json"),
            b"{bad",
            0o600,
        )
        .unwrap();
        let c = doctor_check(&sys, &f, s, now);
        assert_eq!(c.level, Level::Fail, "{c:?}");

        // Valid off-host latest.json, tampered off-host dump.
        let dump_bytes = b"good-dump";
        let sha = hex::encode(Sha256::digest(dump_bytes));
        sys.write(
            &dir.path().join("second-host/dumps/forge-dump-1.tar.gz"),
            b"tampered",
            0o600,
        )
        .unwrap();
        let latest = LatestDump {
            stamp: "20261203T100000Z".into(),
            unix_secs: now.timestamp(),
            forge_dump: "forge-dump-1.tar.gz".into(),
            forge_dump_sha256: sha,
            hub_store: None,
            hub_store_sha256: None,
            off_host_dir: dir.path().join("second-host/dumps").display().to_string(),
        };
        sys.write(
            &dir.path().join("second-host/dumps/latest.json"),
            serde_json::to_vec(&latest).unwrap().as_slice(),
            0o600,
        )
        .unwrap();
        let c = doctor_check(&sys, &f, s, now);
        assert_eq!(c.level, Level::Fail, "{c:?}");
        assert!(c.detail.contains("digest differs"), "{c:?}");
    }

    #[test]
    fn remote_off_host_uses_scp_and_timer_units_render() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge_with_backup(dir.path(), Some("backup@second:/srv/dumps"));
        let s = f.server.as_ref().unwrap();
        let sys = Fake::new(dir.path(), crate::Os::Linux);
        let res = install_timer(&sys, &f).unwrap();
        assert!(res[0].contains("forgejo-backup.timer"));
        let svc = std::fs::read_to_string(dir.path().join("units/forgejo-backup.service")).unwrap();
        assert!(svc.contains("User=forgejo"));
        assert!(svc.contains("forge backup"));
        assert!(svc.contains("KillMode=process"), "{svc}");
        assert!(svc.contains("ExecStopPost=-/bin/sh -c"), "{svc}");
        assert!(svc.contains("hub-quiesce.state"), "{svc}");
        let tmr = std::fs::read_to_string(dir.path().join("units/forgejo-backup.timer")).unwrap();
        assert!(tmr.contains("OnCalendar=hourly"));
        assert!(tmr.contains("Persistent=true"));
        // Simulate the previously installed oneshot, alongside the new watcher.
        let legacy_path = dir.path().join("units/forgejo-backup.service");
        let dump_dir = f.backup.as_ref().unwrap().dump_dir_for(s);
        let locked = systemd_word(&locked_recovery_shell(&dump_dir));
        let old = systemd_word(&recovery_shell(&dump_dir));
        sys.write(&legacy_path, svc.replace(&locked, &old).as_bytes(), 0o644)
            .unwrap();
        let mut users = crate::users::Registry::default();
        let credential = users
            .issue("backup", crate::users::Role::ForgeBackup, false)
            .unwrap();
        let credential_path = dir.path().join("backup.cred");
        sys.write(&credential_path, credential.as_bytes(), 0o600)
            .unwrap();
        install_watch(&sys, &f, &credential_path).unwrap();
        let watch = sys
            .read_to_string(&dir.path().join("units/forgejo-backup-watch.service"))
            .unwrap();
        for line in [
            "Type=simple",
            "Restart=on-failure",
            "KillMode=process",
            "User=forgejo",
            "forge backup --watch",
            "HGL_AI_HUB_CREDENTIAL=",
            "ExecStopPost=-/bin/sh -c",
            "hub-quiesce.state",
            "backup.lock",
        ] {
            assert!(watch.contains(line), "{line}\n{watch}");
        }
        assert!(!watch.contains("[Timer]"));
        assert_eq!(sys.read_to_string(&legacy_path).unwrap(), svc);
        assert_eq!(
            sys.read_to_string(&dir.path().join("units/forgejo-backup.timer"))
                .unwrap(),
            tmr
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn proc_quiesce_verification_rejects_recycled_pids_inaccessible_nats_and_hidepid() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("hub-store");
        let other_store = dir.path().join("other-store");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::create_dir_all(&other_store).unwrap();

        // Missing /proc must fail closed on cold check.
        assert!(
            verify_cold_store_via_proc(&dir.path().join("missing-proc"), &store, None).is_err()
        );

        let proc_root = dir.path().join("proc");
        let p_sleep = proc_root.join("4242");
        std::fs::create_dir_all(p_sleep.join("fd")).unwrap();
        std::fs::write(p_sleep.join("comm"), b"sleep\n").unwrap();
        std::fs::write(p_sleep.join("cmdline"), b"sleep\x0010\0").unwrap();
        // Reused PID belonging to `sleep` must fail positive nats-server check.
        let recycled = verify_pid_is_store_nats_server(&proc_root, 4242, &store).unwrap_err();
        assert!(
            recycled.to_string().contains("not nats-server"),
            "{recycled}"
        );

        // nats-server for another store must fail positive nats.pid check.
        let p_other = proc_root.join("4243");
        std::fs::create_dir_all(p_other.join("fd")).unwrap();
        std::fs::write(p_other.join("comm"), b"nats-server\n").unwrap();
        std::fs::write(
            p_other.join("cmdline"),
            format!(
                "/usr/local/bin/nats-server\0-sd\0{}\0",
                other_store.display()
            )
            .as_bytes(),
        )
        .unwrap();
        let wrong_store = verify_pid_is_store_nats_server(&proc_root, 4243, &store).unwrap_err();
        assert!(
            wrong_store
                .to_string()
                .contains("cannot be positively matched"),
            "{wrong_store}"
        );

        // Positive nats-server owning `store` succeeds.
        let p_own = proc_root.join("4244");
        std::fs::create_dir_all(p_own.join("fd")).unwrap();
        std::fs::write(p_own.join("comm"), b"nats-server\n").unwrap();
        std::fs::write(
            p_own.join("cmdline"),
            format!("/usr/local/bin/nats-server\0-sd\0{}\0", store.display()).as_bytes(),
        )
        .unwrap();
        symlink(store.join("jetstream.lck"), p_own.join("fd/3")).unwrap();
        verify_pid_is_store_nats_server(&proc_root, 4244, &store).unwrap();

        // Active open FD under another PID must fail cold verification.
        assert!(verify_cold_store_via_proc(&proc_root, &store, None).is_err());

        // Configured writer for `store` BETWEEN descriptor opens (empty fd dir!) must still fail cold verification!
        std::fs::remove_file(p_own.join("fd/3")).unwrap();
        let between_fds_err = verify_cold_store_via_proc(&proc_root, &store, None).unwrap_err();
        assert!(
            between_fds_err.to_string().contains("4244"),
            "configured writer between descriptor opens must fail cold check: {between_fds_err}"
        );

        // Stale quiesce recovery must preserve state/active markers if SIGCONT or proc verification fails.
        let sys = Fake::new(dir.path(), crate::Os::Linux);
        let q_dir = dir.path().join("quiesce");
        std::fs::create_dir_all(&q_dir).unwrap();
        sys.write(&q_dir.join("hub-quiesce.state"), b"4244\n", 0o600)
            .unwrap();
        sys.write(&q_dir.join("hub-quiesce.active"), b"9999\n", 0o600)
            .unwrap();
        sys.on(|c| {
            if c.program == "kill" && c.args.first().map(String::as_str) == Some("-CONT") {
                Output::failure(1, "EPERM resuming nats-server")
            } else {
                Output::success("")
            }
        });
        assert!(recover_stale_quiesce_state_with(&sys, &q_dir, &proc_root).is_err());
        assert!(
            q_dir.join("hub-quiesce.state").exists() && q_dir.join("hub-quiesce.active").exists(),
            "recovery markers must survive failed SIGCONT"
        );
        // Once SIGCONT succeeds, markers are cleanly retired.
        sys.on(|_| Output::success(""));
        recover_stale_quiesce_state_with(&sys, &q_dir, &proc_root).unwrap();
        assert!(
            !q_dir.join("hub-quiesce.state").exists() && !q_dir.join("hub-quiesce.active").exists()
        );

        // Inaccessible fd dir on nats-server with ambiguous store_dir must fail cold verification.
        std::fs::remove_dir_all(&p_own).unwrap();
        std::fs::remove_dir_all(&p_sleep).unwrap();
        let p_inacc = proc_root.join("4245");
        std::fs::create_dir_all(p_inacc.join("fd")).unwrap();
        std::fs::write(p_inacc.join("comm"), b"nats-server\n").unwrap();
        std::fs::write(p_inacc.join("cmdline"), b"/usr/local/bin/nats-server\0").unwrap();
        // Make `store` world-accessible so even UID checks don't treat it as isolated, and chmod fd 0o000.
        std::fs::set_permissions(p_inacc.join("fd"), std::fs::Permissions::from_mode(0o000))
            .unwrap();
        // Note: as root (uid 0) chmod 0o000 still allows read_dir; skip chmod failure check when euid == 0.
        if unsafe { libc::geteuid() } != 0 {
            std::fs::write(
                p_inacc.join("status"),
                b"Name:\tnats-server\nState:\tS (sleeping)\nThreads:\t1\n",
            )
            .unwrap();
            assert!(verify_cold_store_via_proc(&proc_root, &store, None).is_err());
            // Ambiguous zombie status without Threads count must fail closed.
            std::fs::write(
                p_inacc.join("status"),
                b"Name:\tnats-server\nState:\tZ (zombie)\n",
            )
            .unwrap();
            assert!(verify_cold_store_via_proc(&proc_root, &store, None).is_err());
            // Dead leader with live sibling thread (Z/2) must fail closed.
            std::fs::write(
                p_inacc.join("status"),
                b"Name:\tnats-server\nState:\tZ (zombie)\nThreads:\t2\n",
            )
            .unwrap();
            assert!(verify_cold_store_via_proc(&proc_root, &store, None).is_err());
            // Single remaining zombie leader thread (Z/1) lost all descriptors and is accepted.
            std::fs::write(
                p_inacc.join("status"),
                b"Name:\tnats-server\nState:\tZ (zombie)\nThreads:\t1\n",
            )
            .unwrap();
            verify_cold_store_via_proc(&proc_root, &store, None).unwrap();
        }
        let _ =
            std::fs::set_permissions(p_inacc.join("fd"), std::fs::Permissions::from_mode(0o700));
        std::fs::remove_dir_all(&p_inacc).unwrap();

        // Readable but empty leader fd dir (e.g. privileged reader) must still reject a zombie
        // leader with a surviving sibling thread (`Z/2`) or ambiguous status, while accepting `Z/1`.
        let p_zleader = proc_root.join("4246");
        std::fs::create_dir_all(p_zleader.join("fd")).unwrap();
        std::fs::create_dir_all(p_zleader.join("task/4247/fd")).unwrap();
        std::fs::write(p_zleader.join("comm"), b"nats-server\n").unwrap();
        std::fs::write(p_zleader.join("cmdline"), b"").unwrap();
        symlink(
            store.join("jetstream.lck"),
            p_zleader.join("task/4247/fd/3"),
        )
        .unwrap();
        std::fs::write(
            p_zleader.join("task/4247/status"),
            b"Name:\tnats-server\nState:\tS (sleeping)\nThreads:\t2\n",
        )
        .unwrap();
        std::fs::write(
            p_zleader.join("status"),
            b"Name:\tnats-server\nState:\tZ (zombie)\nThreads:\t2\n",
        )
        .unwrap();
        let z2_err = verify_cold_store_via_proc(&proc_root, &store, None).unwrap_err();
        assert!(z2_err.to_string().contains("4246"), "{z2_err}");

        std::fs::write(
            p_zleader.join("status"),
            b"Name:\tnats-server\nState:\tZ (zombie)\n",
        )
        .unwrap();
        let z_ambig_err = verify_cold_store_via_proc(&proc_root, &store, None).unwrap_err();
        assert!(z_ambig_err.to_string().contains("4246"), "{z_ambig_err}");

        std::fs::remove_dir_all(p_zleader.join("task")).unwrap();
        std::fs::write(
            p_zleader.join("status"),
            b"Name:\tnats-server\nState:\tZ (zombie)\nThreads:\t1\n",
        )
        .unwrap();
        verify_cold_store_via_proc(&proc_root, &store, None).unwrap();
    }

    /// hgl-ai#1207: another process's `fd` directory that cannot be read for a moment (a nats-server
    /// of another hub mid-`exec`) is read again; a held store or a process that stays unreadable is
    /// not accepted. The pause is a closure, so no test waits.
    #[cfg(target_os = "linux")]
    #[test]
    fn cold_store_scan_reads_an_unreadable_process_again_and_fails_closed() {
        use std::cell::Cell;
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        // A root reader is never refused the directory, so there is nothing to retry.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("hub-store");
        std::fs::create_dir_all(&store).unwrap();
        let proc_root = dir.path().join("proc");
        let pid_dir = proc_root.join("4300");
        let fd_dir = pid_dir.join("fd");
        std::fs::create_dir_all(&fd_dir).unwrap();
        std::fs::write(pid_dir.join("comm"), b"nats-server\n").unwrap();
        std::fs::write(pid_dir.join("cmdline"), b"/usr/local/bin/nats-server\0").unwrap();
        std::fs::write(
            pid_dir.join("status"),
            b"Name:\tnats-server\nState:\tS (sleeping)\nThreads:\t1\n",
        )
        .unwrap();
        let mode = |m: u32| std::fs::set_permissions(&fd_dir, std::fs::Permissions::from_mode(m));
        mode(0o000).unwrap();

        // Readable on the second look: accepted after exactly one pause.
        let pauses = Cell::new(0u32);
        verify_cold_store_settled(&proc_root, &store, None, 5, &|| {
            pauses.set(pauses.get() + 1);
            mode(0o700).unwrap();
        })
        .unwrap();
        assert_eq!(pauses.get(), 1);

        // Unreadable on every attempt: refused after the last, with one pause fewer than attempts.
        mode(0o000).unwrap();
        pauses.set(0);
        let err = verify_cold_store_settled(&proc_root, &store, None, 4, &|| {
            pauses.set(pauses.get() + 1);
        })
        .unwrap_err();
        assert!(
            err.to_string().contains("inaccessible descriptors"),
            "{err}"
        );
        assert_eq!(pauses.get(), 3);

        // A store that is held is refused at once, not read again.
        mode(0o700).unwrap();
        symlink(store.join("jetstream.lck"), fd_dir.join("3")).unwrap();
        pauses.set(0);
        let err = verify_cold_store_settled(&proc_root, &store, None, 4, &|| {
            pauses.set(pauses.get() + 1);
        })
        .unwrap_err();
        assert!(err.to_string().contains("4300"), "{err}");
        assert_eq!(pauses.get(), 0);
    }
}
