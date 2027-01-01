//! The receiver hook in a real Forgejo with a protected main (#2962). The test
//! plays the lander with plain Git pushes. Named pipes in the hook script are
//! the barriers: one before the receiver's check, one while it holds its locks.
use super::program;
use hgl_ai_forge::receiver::{
    Answer, Attempt, By, Evidence, Land, MARK, Refusal,
    hub::{Bound, Passed},
};
use hgl_ai_kit::{
    Draft, Hub, UtcClock,
    testing::{
        layout::{LaidOut, Layout},
        schema::Schemas,
    },
};
use serde_json::{Value, json};
use sha2::Sha256;
use std::{
    collections::BTreeSet,
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{
            fs::{OpenOptionsExt, PermissionsExt},
            net::UnixDatagram,
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};

#[path = "receiver/hub.rs"]
mod hub;
#[path = "receiver/risk.rs"]
mod risk;
// Resolve from the unit root on either side of the integration move (#5927).
#[path = "../../integration/live/receiver/train.rs"]
mod train;
#[path = "receiver/words.rs"]
mod words;

const MAIN: &str = "refs/heads/main";
const TASK: &str = "refs/heads/task";
const NONE: &str = "0000000000000000000000000000000000000000";

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// Hang guard for every wait in the receiver integration tests (hgl-ai#5558).
const WAIT_LIMIT: Duration = Duration::from_secs(60);

fn ok(cmd: &mut Command) -> String {
    let out = run_output(cmd, Stall::default());
    assert!(out.status.success(), "{cmd:?}: {}", text(&out));
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// A line of a branch's history before its time and after it.
fn parts(line: &str) -> [&str; 2] {
    let (who, rest) = line.split_once("> ").unwrap();
    [&line[..=who.len()], rest.split_once(' ').unwrap().1]
}

fn write(path: &Path, text: &str, mode: u32) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

const README: &str = include_str!("../../README.md");
const RULES: &str = "doc.rules.rules";
const BUILD: &str = "doc.builder.build.20261222-120000-ab0001";
/// The receiver's own identity, for a tree without its contract file.
const RIGHTS: &str = "unit = \"receiver\"\nidentity = \"receiver\"\n";

fn layout() -> Layout {
    let made: &[(String, String)] = include!(concat!(env!("OUT_DIR"), "/layout.rs"));
    let mut files = made.to_vec();
    if !files.iter().any(|(name, _)| name == "receiver/hub.toml") {
        files.push(("receiver/hub.toml".into(), RIGHTS.into()));
    }
    Layout::from_files(&files).unwrap()
}

/// The builder's identity, that of one host where its row gives each host one.
fn builder() -> String {
    let layout = layout();
    let own = layout.units.iter().find(|u| u.unit == "builder").unwrap();
    let id = own.identity.clone().unwrap();
    if own.per_host {
        format!("{id}.host-a")
    } else {
        id
    }
}

async fn start_hub() -> LaidOut {
    let builder = &*builder();
    let hub = LaidOut::start(
        &layout(),
        &[
            "receiver",
            "rules",
            builder,
            "owner",
            "bridge.host-a",
            "tester.host-a",
            "forge",
            "lander",
        ],
    )
    .await;
    for (who, doc) in [("rules", RULES), (builder, BUILD)] {
        let h = hub.connect(who, Arc::new(UtcClock)).await.unwrap();
        h.doc_create(doc, json!({"n": 1})).await.unwrap();
    }
    hub
}

/// `subject` bound at the place where its stream stands now.
async fn now(hub: &LaidOut, stream: &str, subject: &str) -> Bound {
    let at = hub.admin().get_stream(stream).await.unwrap();
    let info = at.cached_info();
    let made = info.created;
    Bound {
        stream: stream.into(),
        subject: subject.into(),
        after: info.state.last_sequence,
        created: chrono::DateTime::from_timestamp(made.unix_timestamp(), made.nanosecond())
            .unwrap(),
    }
}

/// What a lander reads: two documents, the set of owner threads, two kinds of
/// events. Each is bound at the place where its stream stands now.
async fn bound(hub: &LaidOut) -> Vec<Bound> {
    let mut all = Vec::new();
    for (stream, subject) in [
        ("KV_doc_rules", "$KV.doc_rules.rules".to_owned()),
        (
            "KV_doc_builder",
            format!("$KV.doc_builder.{}", &BUILD["doc.builder.".len()..]),
        ),
        ("KV_doc_owner", "$KV.doc_owner.thread.>".to_owned()),
        ("EVT", "evt.builder.>".to_owned()),
        ("EVT", "evt.bridge.turn".to_owned()),
    ] {
        all.push(now(hub, stream, &subject).await);
    }
    all
}

async fn change(hub: &LaidOut, who: &str, doc: &str) {
    let h = hub.connect(who, Arc::new(UtcClock)).await.unwrap();
    let old = h.doc_get(doc).await.unwrap().unwrap();
    h.doc_update(doc, json!({"n": 2}), old.revision)
        .await
        .unwrap();
}

async fn event(hub: &LaidOut, who: &str, kind: &str) {
    let h = hub.connect(who, Arc::new(UtcClock)).await.unwrap();
    h.publish(Draft::new(kind, json!({}))).await.unwrap();
}

/// Outcome of polling fds (and optionally a watched process) up to a deadline.
enum Wait {
    Ready,
    Exited,
    TimedOut,
}

/// A verified process handle owned by this test (`pidfd` opened before ownership checks).
struct Handle {
    pid: u32,
    pidfd: OwnedFd,
}

/// An owned process or process group tracked from spawn.
struct Tracked {
    label: String,
    pid: u32,
    pidfd: Option<OwnedFd>,
    /// True for a direct child spawned with `process_group(0)` that has not been reaped yet.
    group: bool,
}

/// What a timed-out wait reports and stops.
#[derive(Default)]
struct Stall<'a> {
    root: Option<&'a Path>,
    server: Option<(u32, Option<&'a OwnedFd>)>,
    state: Option<PathBuf>,
    tracked: Option<&'a Mutex<Vec<Tracked>>>,
    extra: Vec<(String, u32, Option<OwnedFd>)>,
}

impl Stall<'_> {
    fn ensure_tracked(&mut self, label: &str, pid: u32) {
        if let Some(tracked) = self.tracked {
            let mut list = tracked
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !list.iter().any(|t| t.pid == pid) {
                list.push(Tracked {
                    label: label.to_owned(),
                    pid,
                    pidfd: pidfd(pid),
                    group: true,
                });
            }
        } else if !self.extra.iter().any(|(_, p, _)| *p == pid) {
            self.extra.push((label.to_owned(), pid, pidfd(pid)));
        }
    }

    fn untrack(&self, pid: u32) {
        if let Some(tracked) = self.tracked {
            let mut list = tracked
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            list.retain(|t| t.pid != pid);
        }
    }

    fn timeout_report(&self, what: &str) -> String {
        self.report(&format!(
            "wait timed out after {}s: {what}",
            WAIT_LIMIT.as_secs()
        ))
    }

    fn report(&self, headline: &str) -> String {
        let mut out = Vec::new();
        out.push(headline.to_owned());
        out.push("processes:".into());
        let procs = self.describe_processes();
        if procs.is_empty() {
            out.push("  (none)".into());
        } else {
            out.push(procs);
        }
        if let Some(root) = self.root {
            out.push("web.log (tail):".into());
            let tail = tail_file(&root.join("web.log"), 50);
            if tail.is_empty() {
                out.push("  (empty)".into());
            } else {
                out.push(tail);
            }
        }
        out.push("refusals:".into());
        let refusals = self.read_refusals();
        if refusals.is_empty() {
            out.push("  (empty)".into());
        } else {
            out.push(refusals);
        }
        out.join("\n")
    }

    fn describe_processes(&self) -> String {
        let mut seen = BTreeSet::new();
        let mut lines = Vec::new();
        if let Some(tracked) = self.tracked {
            let active: Vec<(String, u32)> = {
                let list = tracked
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                list.iter().map(|t| (t.label.clone(), t.pid)).collect()
            };
            for (label, pid) in active {
                collect_tree(&label, pid, &mut seen, &mut lines);
            }
        }
        for (label, pid, _) in &self.extra {
            collect_tree(label, *pid, &mut seen, &mut lines);
        }
        if let Some((server, _)) = self.server {
            collect_tree("forgejo", server, &mut seen, &mut lines);
        }
        if let Some(root) = self.root {
            for holder in find_holders(root, None) {
                collect_tree("holder", holder.pid, &mut seen, &mut lines);
            }
        }
        lines.join("\n")
    }

    fn read_refusals(&self) -> String {
        if let Some(state) = &self.state {
            return std::fs::read_to_string(state.join("refusals")).unwrap_or_default();
        }
        let Some(root) = self.root else {
            return String::new();
        };
        let Ok(entries) = std::fs::read_dir(root) else {
            return String::new();
        };
        let mut parts = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path().join("refusals");
            if let Ok(text) = std::fs::read_to_string(&path)
                && !text.is_empty()
            {
                parts.push(text);
            }
        }
        parts.join("\n")
    }

    /// Signal only verified processes and process groups owned by this test.
    fn stop(&self) {
        if let Some(tracked) = self.tracked {
            let list = tracked
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for item in list.iter() {
                if item.group {
                    kill_group(item.pid);
                }
                if let Some(fd) = &item.pidfd {
                    kill_pidfd(fd);
                }
            }
        }
        for (_, pid, pfd) in &self.extra {
            kill_group(*pid);
            if let Some(fd) = pfd {
                kill_pidfd(fd);
            }
        }
        if let Some(root) = self.root {
            for holder in find_holders(root, None) {
                for child in find_child_handles(&holder, None) {
                    kill_pidfd(&child.pidfd);
                }
                kill_pidfd(&holder.pidfd);
            }
        }
        if let Some((server, pfd)) = self.server {
            kill_group(server);
            if let Some(fd) = pfd {
                kill_pidfd(fd);
            }
        }
    }
}

fn proc_children(pid: u32) -> Vec<u32> {
    let mut kids = Vec::new();
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return kids;
    };
    for task in tasks.flatten() {
        let Ok(list) = std::fs::read_to_string(task.path().join("children")) else {
            continue;
        };
        for word in list.split_whitespace() {
            if let Ok(child) = word.parse::<u32>() {
                kids.push(child);
            }
        }
    }
    kids
}

fn proc_line(label: &str, pid: u32) -> String {
    let Ok(status) = std::fs::read_to_string(format!("/proc/{pid}/status")) else {
        return format!("  [{label}] pid={pid} state=gone");
    };
    let field = |name: &str| {
        status
            .lines()
            .find_map(|line| line.strip_prefix(name))
            .map(str::trim)
            .unwrap_or("?")
    };
    let state = field("State:");
    let ppid = field("PPid:");
    let wchan = std::fs::read_to_string(format!("/proc/{pid}/wchan"))
        .map(|s| s.trim().to_owned())
        .unwrap_or_else(|_| "?".into());
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    let text = String::from_utf8_lossy(&raw).replace('\0', " ");
    let cmd = text.trim();
    let cmd = if cmd.is_empty() { field("Name:") } else { cmd };
    format!("  [{label}] pid={pid} ppid={ppid} state={state} wchan={wchan} cmd={cmd}")
}

fn collect_tree(label: &str, pid: u32, seen: &mut BTreeSet<u32>, lines: &mut Vec<String>) {
    if !seen.insert(pid) {
        return;
    }
    lines.push(proc_line(label, pid));
    for child in proc_children(pid) {
        collect_tree(label, child, seen, lines);
    }
}

fn proc_ppid(pid: u32) -> Option<u32> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    status
        .lines()
        .find_map(|line| line.strip_prefix("PPid:"))
        .and_then(|s| s.trim().parse::<u32>().ok())
}

fn is_descendant_of(mut pid: u32, ancestor: u32) -> bool {
    let mut hops = 16;
    while hops > 0 {
        hops -= 1;
        let Some(ppid) = proc_ppid(pid) else {
            return false;
        };
        if ppid == ancestor {
            return true;
        }
        if ppid <= 1 || ppid == pid {
            return false;
        }
        pid = ppid;
    }
    false
}

fn pidfd_alive(fd: &OwnedFd) -> bool {
    let mut pfd = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `pfd` points to one valid pollfd for the duration of the call.
    unsafe { libc::poll(&mut pfd, 1, 0) == 0 }
}

/// Verify that an already-open `handle` is a live `hold` process for `root` (and `server`).
fn is_owned_holder(root: &Path, handle: &Handle, server: Option<u32>) -> bool {
    let Ok(expected_exe) = std::fs::canonicalize(program()) else {
        return false;
    };
    let Ok(exe) = std::fs::read_link(format!("/proc/{}/exe", handle.pid)) else {
        return false;
    };
    let Ok(exe) = std::fs::canonicalize(exe) else {
        return false;
    };
    if exe != expected_exe {
        return false;
    }
    let Ok(cmdline) = std::fs::read(format!("/proc/{}/cmdline", handle.pid)) else {
        return false;
    };
    let state_prefix = format!("\0--state\0{}/", root.display());
    let has_state = cmdline
        .windows(state_prefix.len())
        .any(|w| w == state_prefix.as_bytes());
    let matches_hold = match server {
        Some(s) => cmdline.ends_with(format!("\0--push\0{s}\0hold\0").as_bytes()),
        None => cmdline.ends_with(b"\0hold\0"),
    };
    has_state && matches_hold && pidfd_alive(&handle.pidfd)
}

/// Open verified pidfds for detached `hold` processes belonging to `root` (and optionally
/// `server`), checking `exe` and `cmdline` while each pidfd is already open and alive.
fn find_holders(root: &Path, server: Option<u32>) -> Vec<Handle> {
    let self_pid = std::process::id();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        if pid == self_pid {
            continue;
        }
        // Open pidfd first so later PID reuse cannot redirect signals to another process.
        let Some(pfd) = pidfd(pid) else { continue };
        let handle = Handle { pid, pidfd: pfd };
        if is_owned_holder(root, &handle, server) {
            found.push(handle);
        }
    }
    found
}

/// Open verified pidfds for live direct children of `parent`, optionally matching `comm`.
/// Re-checks `parent`'s pidfd after verification so `parent.pid` cannot have been reused.
fn find_child_handles(parent: &Handle, comm: Option<&str>) -> Vec<Handle> {
    if !pidfd_alive(&parent.pidfd) {
        return Vec::new();
    }
    let mut found = Vec::new();
    for pid in proc_children(parent.pid) {
        let Some(pfd) = pidfd(pid) else { continue };
        if proc_ppid(pid) != Some(parent.pid) {
            continue;
        }
        if let Some(want) = comm {
            let Ok(actual) = std::fs::read_to_string(format!("/proc/{pid}/comm")) else {
                continue;
            };
            if actual.trim() != want {
                continue;
            }
        }
        if pidfd_alive(&pfd) {
            found.push(Handle { pid, pidfd: pfd });
        }
    }
    if !pidfd_alive(&parent.pidfd) {
        return Vec::new();
    }
    found
}

fn tail_file(path: &Path, max_lines: usize) -> String {
    let Ok(text) = std::fs::read_to_string(path) else {
        return String::new();
    };
    let mut lines: Vec<&str> = text.lines().rev().take(max_lines).collect();
    lines.reverse();
    lines.join("\n")
}

fn kill_group(pid: u32) {
    if pid == 0 || pid == std::process::id() {
        return;
    }
    if let Ok(pgid) = libc::pid_t::try_from(pid) {
        // SAFETY: sending SIGKILL to an unreaped owned child's process group.
        unsafe {
            let _ = libc::kill(-pgid, libc::SIGKILL);
        }
    }
}

fn signal_pidfd(fd: &OwnedFd, signal: i32) -> libc::c_long {
    // SAFETY: `fd` is a valid pidfd, `signal` is an OS signal, siginfo is null, flags is 0.
    unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_raw_fd(),
            signal,
            std::ptr::null::<libc::siginfo_t>(),
            0 as libc::c_uint,
        )
    }
}

fn signal_handle(handle: &Handle, signal: i32) {
    assert_eq!(signal_pidfd(&handle.pidfd, signal), 0);
}

fn kill_pidfd(fd: &OwnedFd) {
    let _ = signal_pidfd(fd, libc::SIGKILL);
}

fn set_nonblocking(fd: i32) -> bool {
    // SAFETY: `fd` is an open descriptor owned by the caller.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        flags >= 0 && libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) >= 0
    }
}

fn clear_nonblocking(fd: i32) {
    // SAFETY: `fd` is an open descriptor owned by the caller.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            let _ = libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK);
        }
    }
}

fn remaining(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

fn expired(deadline: Instant) -> bool {
    remaining(deadline).is_zero()
}

/// Poll `fds` up to `deadline`, enforcing absolute expiry before calling `libc::poll`.
fn poll_fds(fds: &mut [libc::pollfd], deadline: Instant) -> Wait {
    let count = fds.len() as libc::nfds_t;
    // test-sleeps: exception: hang guard for #5558
    loop {
        let left = remaining(deadline);
        if left.is_zero() {
            return Wait::TimedOut;
        }
        let ms = i32::try_from(left.as_millis()).unwrap_or(i32::MAX).max(1);
        // SAFETY: `fds` holds `count` valid entries for the length of the call.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), count, ms) };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            panic!("poll failed: {err}");
        }
        if n == 0 {
            return Wait::TimedOut;
        }
        return Wait::Ready;
    }
}

/// Wait up to `deadline` for `fd` to become readable, or for `watch` to exit.
fn poll_until(fd: i32, watch: Option<u32>, deadline: Instant) -> Wait {
    let mut watched = None;
    if let Some(pid) = watch {
        let Some(fd) = pidfd(pid) else {
            return Wait::Exited;
        };
        watched = Some(fd);
    }
    let mut fds = [
        libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: watched.as_ref().map_or(-1, AsRawFd::as_raw_fd),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    let slice = if watched.is_some() {
        &mut fds[..2]
    } else {
        &mut fds[..1]
    };
    match poll_fds(slice, deadline) {
        Wait::Ready => {
            if slice[0].revents != 0 {
                Wait::Ready
            } else {
                Wait::Exited
            }
        }
        other => other,
    }
}

/// Reap `child` after signalling it without blocking past `WAIT_LIMIT`.
fn reap_bounded(child: &mut Child, pfd: Option<&OwnedFd>) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    let fallback = pfd.is_none().then(|| pidfd(child.id())).flatten();
    let Some(fd) = pfd.or(fallback.as_ref()) else {
        let _ = child.try_wait();
        return;
    };
    if matches!(
        poll_until(fd.as_raw_fd(), None, Instant::now() + WAIT_LIMIT),
        Wait::Ready
    ) {
        let _ = child.try_wait();
    }
}

const MAX_DRAIN: usize = 64 * 1024;

/// Drain `pipe` up to EOF, `MAX_DRAIN`, or `deadline`, returning `(text, timed_out)`.
fn drain_until(mut pipe: impl Read + AsRawFd, deadline: Instant) -> (String, bool) {
    if !set_nonblocking(pipe.as_raw_fd()) {
        return (String::new(), false);
    }
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    let mut timed_out = false;
    loop {
        if expired(deadline) {
            timed_out = true;
            break;
        }
        match pipe.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let room = MAX_DRAIN.saturating_sub(out.len());
                out.extend_from_slice(&buf[..n.min(room)]);
                if out.len() >= MAX_DRAIN {
                    break;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                match poll_until(pipe.as_raw_fd(), None, deadline) {
                    Wait::Ready => {}
                    Wait::Exited | Wait::TimedOut => {
                        timed_out = true;
                        break;
                    }
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    (String::from_utf8_lossy(&out).into_owned(), timed_out)
}

const MAX_OUTPUT: usize = 4 * 1024 * 1024;

/// Outcome of one nonblocking chunk read from a child pipe.
enum Chunk {
    Read,
    WouldBlock,
    Eof,
}

/// Read at most one chunk from nonblocking `pipe`, retaining up to `MAX_OUTPUT` bytes.
fn read_chunk_nonblocking(pipe: &mut impl Read, dst: &mut Vec<u8>) -> Chunk {
    let mut buf = [0u8; 4096];
    loop {
        match pipe.read(&mut buf) {
            Ok(0) => return Chunk::Eof,
            Ok(n) => {
                let room = MAX_OUTPUT.saturating_sub(dst.len());
                if room > 0 {
                    dst.extend_from_slice(&buf[..n.min(room)]);
                }
                return Chunk::Read;
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => return Chunk::WouldBlock,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Chunk::Eof,
        }
    }
}

/// Read one line (up to `\n` or EOF) from `pipe` within `WAIT_LIMIT`.
fn read_line_guarded(
    pipe: &mut (impl Read + AsRawFd),
    process: u32,
    what: &str,
    stall: &Stall<'_>,
) -> String {
    let deadline = Instant::now() + WAIT_LIMIT;
    let mut bytes = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match poll_until(pipe.as_raw_fd(), Some(process), deadline) {
            Wait::Ready => match pipe.read(&mut byte) {
                Ok(0) => break,
                Ok(_) => {
                    bytes.push(byte[0]);
                    if byte[0] == b'\n' || bytes.len() >= MAX_DRAIN {
                        break;
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => panic!("{what}: {err}"),
            },
            Wait::Exited => {
                if !set_nonblocking(pipe.as_raw_fd()) {
                    break;
                }
                while !expired(deadline) {
                    match pipe.read(&mut byte) {
                        Ok(1) => {
                            bytes.push(byte[0]);
                            if byte[0] == b'\n' || bytes.len() >= MAX_DRAIN {
                                break;
                            }
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                        _ => break,
                    }
                }
                break;
            }
            Wait::TimedOut => {
                let report = stall.timeout_report(what);
                stall.stop();
                panic!("{report}");
            }
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Wait until `fd` can be read, or until `process` ends (then false), up to `deadline`.
fn readable_until(
    fd: &impl AsRawFd,
    process: u32,
    deadline: Instant,
    what: &str,
    stall: &Stall<'_>,
) -> bool {
    match poll_until(fd.as_raw_fd(), Some(process), deadline) {
        Wait::Ready => true,
        Wait::Exited => false,
        Wait::TimedOut => {
            let report = stall.timeout_report(what);
            stall.stop();
            panic!("{report}");
        }
    }
}

/// Wait until `fd` can be read, or until the process ends: then false.
fn readable(fd: &impl AsRawFd, process: u32, what: &str, stall: &Stall<'_>) -> bool {
    readable_until(fd, process, Instant::now() + WAIT_LIMIT, what, stall)
}

/// Wait for `child` to finish and return its output within `WAIT_LIMIT`.
/// Keeps `child` unreaped until after any timeout diagnostics and group cleanup finish.
fn wait_child(what: &str, mut child: Child, mut stall: Stall<'_>) -> Output {
    let pid = child.id();
    stall.ensure_tracked("push", pid);
    drop(child.stdin.take());
    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    if let Some(ref f) = out_pipe
        && !set_nonblocking(f.as_raw_fd())
    {
        out_pipe = None;
    }
    if let Some(ref f) = err_pipe
        && !set_nonblocking(f.as_raw_fd())
    {
        err_pipe = None;
    }
    let mut status = None;
    let pfd = match pidfd(pid) {
        Some(fd) => Some(fd),
        None => match child.try_wait() {
            Ok(Some(done)) => {
                stall.untrack(pid);
                status = Some(done);
                None
            }
            _ => {
                let report = stall.report(&format!("{what}: pidfd_open failed for pid {pid}"));
                kill_group(pid);
                let _ = child.kill();
                stall.stop();
                stall.untrack(pid);
                let _ = child.try_wait();
                panic!("{report}");
            }
        },
    };
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut exited = status.is_some();
    let deadline = Instant::now() + WAIT_LIMIT;
    let mut timed_out = false;
    loop {
        if expired(deadline) {
            timed_out = true;
            break;
        }
        let mut progressed = false;
        if let Some(ref mut f) = out_pipe {
            match read_chunk_nonblocking(f, &mut stdout) {
                Chunk::Read => progressed = true,
                Chunk::WouldBlock => {}
                Chunk::Eof => out_pipe = None,
            }
        }
        if let Some(ref mut f) = err_pipe {
            match read_chunk_nonblocking(f, &mut stderr) {
                Chunk::Read => progressed = true,
                Chunk::WouldBlock => {}
                Chunk::Eof => err_pipe = None,
            }
        }
        if exited && out_pipe.is_none() && err_pipe.is_none() {
            break;
        }
        if progressed {
            continue;
        }
        let mut fds = [
            libc::pollfd {
                fd: out_pipe.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: err_pipe.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: if exited {
                    -1
                } else {
                    pfd.as_ref().map_or(-1, AsRawFd::as_raw_fd)
                },
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        match poll_fds(&mut fds, deadline) {
            Wait::Ready => {
                if fds[2].revents != 0 {
                    exited = true;
                }
            }
            Wait::Exited | Wait::TimedOut => {
                timed_out = true;
                break;
            }
        }
    }
    if timed_out {
        let report = stall.timeout_report(what);
        stall.stop();
        stall.untrack(pid);
        reap_bounded(&mut child, pfd.as_ref());
        panic!("{report}");
    }
    let status = match status {
        Some(done) => done,
        None => {
            stall.untrack(pid);
            match child.try_wait() {
                Ok(Some(done)) => done,
                _ => {
                    let report = stall.report(&format!("{what}: child {pid} not reapable"));
                    kill_group(pid);
                    if let Some(fd) = &pfd {
                        kill_pidfd(fd);
                    }
                    stall.stop();
                    reap_bounded(&mut child, pfd.as_ref());
                    panic!("{report}");
                }
            }
        }
    };
    Output {
        status,
        stdout,
        stderr,
    }
}

/// Run `cmd` to completion within `WAIT_LIMIT` and return its output.
fn run_output(cmd: &mut Command, stall: Stall<'_>) -> Output {
    let what = format!("Command::output {cmd:?}");
    let child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap();
    wait_child(&what, child, stall)
}

/// None if the process has already ended and was reaped.
fn pidfd(pid: u32) -> Option<OwnedFd> {
    // SAFETY: the call takes two integers. What it returns is ours alone.
    unsafe {
        let fd = libc::syscall(libc::SYS_pidfd_open, pid, 0) as i32;
        (fd >= 0).then(|| OwnedFd::from_raw_fd(fd))
    }
}

/// A free port on a loopback address that no other forge has. The port is free
/// again until the forge takes it, seconds later. A forge that finds it taken
/// still says that it is ready, and its test would then talk to another one.
fn address() -> SocketAddr {
    static NEXT: AtomicU8 = AtomicU8::new(1);
    let [.., high, low] = std::process::id().to_be_bytes();
    let own = Ipv4Addr::new(127, NEXT.fetch_add(1, Ordering::Relaxed), high, low);
    let free = TcpListener::bind((own, 0)).unwrap();
    free.local_addr().unwrap()
}

struct Forge {
    hub: LaidOut,
    dir: tempfile::TempDir,
    server: Child,
    server_pidfd: Option<OwnedFd>,
    tracked: Mutex<Vec<Tracked>>,
    at: SocketAddr,
    client: reqwest::Client,
    tokens: Vec<(&'static str, String)>,
}

impl Drop for Forge {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.stall().stop();
        } else {
            self.stop_direct_children();
            kill_group(self.server.id());
            if let Some(fd) = &self.server_pidfd {
                kill_pidfd(fd);
            }
        }
        reap_bounded(&mut self.server, self.server_pidfd.as_ref());
    }
}

impl Forge {
    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn command(dir: &Path, args: &[&str]) -> Command {
        let mut cmd = Command::new("forgejo");
        cmd.arg("--config").arg(dir.join("app.ini")).args(args);
        cmd.env("HOME", dir).env("GIT_CONFIG_NOSYSTEM", "1");
        let path = std::env::var("PATH").unwrap();
        cmd.env("PATH", format!("{}/bin:{path}", dir.display()));
        cmd
    }

    async fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("bin")).unwrap();
        std::os::unix::fs::symlink(program(), root.join("bin/hgl-ai-forge")).unwrap();
        let at = address();
        let user = ok(Command::new("id").arg("-un"));
        let secret = |kind: &str| ok(Command::new("forgejo").args(["generate", "secret", kind]));
        let dir_name = root.display();
        let ini = format!(
            "RUN_USER = {user}\nRUN_MODE = prod\nWORK_PATH = {dir_name}\n[server]\n\
             HTTP_ADDR = {}\nHTTP_PORT = {}\nROOT_URL = http://{at}/\n\
             DISABLE_SSH = true\nOFFLINE_MODE = true\nAPP_DATA_PATH = {dir_name}/data\n\
             [database]\nDB_TYPE = sqlite3\nPATH = {dir_name}/forge.db\nSQLITE_JOURNAL_MODE = WAL\n\
             SQLITE_TIMEOUT = 30000\n[repository]\nROOT = {dir_name}/repos\n[security]\n\
             INSTALL_LOCK = true\nSECRET_KEY = {}\nINTERNAL_TOKEN = {}\n[oauth2]\n\
             JWT_SECRET = {}\n[service]\nDISABLE_REGISTRATION = true\n\
             REQUIRE_SIGNIN_VIEW = true\n[mailer]\nENABLED = false\n[actions]\n\
             ENABLED = false\n[log]\nMODE = console\nLEVEL = warn\n",
            at.ip(),
            at.port(),
            secret("SECRET_KEY"),
            secret("INTERNAL_TOKEN"),
            secret("JWT_SECRET"),
        );
        write(&root.join("app.ini"), &ini, 0o600);
        ok(&mut Self::command(root, &["migrate"]));
        let mut tokens = Vec::new();
        for name in ["owner", "lander", "writer"] {
            let mut create = Self::command(root, &["admin", "user", "create", "--username", name]);
            create.args(["--email", &format!("{name}@lab.invalid")]);
            create.args(["--random-password", "--must-change-password=false"]);
            if name == "owner" {
                create.arg("--admin");
            }
            ok(&mut create);
            let mut token = Self::command(root, &["admin", "user", "generate-access-token"]);
            token.args(["--username", name, "--token-name", "t", "--scopes", "all"]);
            let token = ok(token.arg("--raw"));
            // Never on a command line: Git reads the header from this file.
            let git = format!(
                "[http]\n\textraHeader = Authorization: token {token}\n[user]\n\
                 \tname = {name}\n\temail = {name}@lab.invalid\n"
            );
            write(&root.join(format!("{name}.gitconfig")), &git, 0o600);
            tokens.push((name, token));
        }
        // A socket's address has room for about 100 bytes and the path of a step's
        // directory can be longer, so it goes through a descriptor of the directory. The
        // tester's sandbox takes only a process's own `self/fd`, so the forge inherits
        // this descriptor: a duplicate stays open across exec.
        let open = rustix::io::dup(std::fs::File::open(root).unwrap()).unwrap();
        let at_ready = format!("/proc/self/fd/{}/ready", open.as_raw_fd());
        let ready = UnixDatagram::bind(&at_ready).unwrap();
        let log = std::fs::File::create(root.join("web.log")).unwrap();
        let mut server = Self::command(root, &["web"])
            .env("NOTIFY_SOCKET", &at_ready)
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .process_group(0)
            .spawn()
            .unwrap();
        let server_pidfd = pidfd(server.id());
        let mut buf = [0; 512];
        let deadline = Instant::now() + WAIT_LIMIT;
        let stall = Stall {
            root: Some(root),
            server: Some((server.id(), server_pidfd.as_ref())),
            state: None,
            tracked: None,
            extra: Vec::new(),
        };
        loop {
            match poll_until(ready.as_raw_fd(), Some(server.id()), deadline) {
                Wait::Ready => {}
                Wait::Exited => {
                    reap_bounded(&mut server, server_pidfd.as_ref());
                    panic!(
                        "the forge ended: {}",
                        std::fs::read_to_string(root.join("web.log")).unwrap_or_default()
                    );
                }
                Wait::TimedOut => {
                    let report = stall.timeout_report("Forge::start waiting for READY=1");
                    stall.stop();
                    reap_bounded(&mut server, server_pidfd.as_ref());
                    panic!("{report}");
                }
            }
            let n = ready.recv(&mut buf).unwrap();
            if String::from_utf8_lossy(&buf[..n]).contains("READY=1") {
                break;
            }
        }
        let hub = start_hub().await;
        let credential = hub.credential("receiver").render();
        write(&dir.path().join("hub.key"), &credential, 0o600);
        write(&dir.path().join("landing.toml"), "tier = 2\n", 0o600);
        Self {
            hub,
            dir,
            server,
            server_pidfd,
            tracked: Mutex::new(Vec::new()),
            at,
            client: reqwest::Client::builder()
                .tls_backend_preconfigured(tls())
                // test-sleeps: exception: hang guard for #5558
                .timeout(WAIT_LIMIT)
                .build()
                .unwrap(),
            tokens,
        }
    }

    fn stall(&self) -> Stall<'_> {
        Stall {
            root: Some(self.dir.path()),
            server: Some((self.server.id(), self.server_pidfd.as_ref())),
            state: None,
            tracked: Some(&self.tracked),
            extra: Vec::new(),
        }
    }

    fn stop_direct_children(&self) {
        let list = self
            .tracked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for item in list.iter() {
            if item.group {
                kill_group(item.pid);
                if let Some(fd) = &item.pidfd {
                    kill_pidfd(fd);
                }
            }
        }
    }

    fn track_child(&self, label: &str, pid: u32) {
        let mut list = self
            .tracked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !list.iter().any(|t| t.pid == pid) {
            list.push(Tracked {
                label: label.to_owned(),
                pid,
                pidfd: pidfd(pid),
                group: true,
            });
        }
    }

    fn track_handle(&self, label: &str, handle: &Handle) {
        let mut list = self
            .tracked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !list.iter().any(|t| t.pid == handle.pid)
            && let Ok(pfd) = rustix::io::dup(&handle.pidfd)
        {
            list.push(Tracked {
                label: label.to_owned(),
                pid: handle.pid,
                pidfd: Some(pfd),
                group: false,
            });
        }
    }

    fn spawn(&self, label: &str, cmd: &mut Command) -> Child {
        let child = cmd
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        self.track_child(label, child.id());
        child
    }

    fn ok(&self, cmd: &mut Command) -> String {
        let out = run_output(cmd, self.stall());
        assert!(out.status.success(), "{cmd:?}: {}", text(&out));
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn end_server(&self, signal: i32) {
        let Some(pfd) = &self.server_pidfd else {
            return;
        };
        assert_eq!(signal_pidfd(pfd, signal), 0);
        let what = format!("end_server(pid={}, sig={signal})", self.server.id());
        ended_for(pfd, &what, &self.stall());
    }

    fn end_handle_with(&self, handle: &Handle, signal: i32, stall: &Stall<'_>) {
        assert_eq!(signal_pidfd(&handle.pidfd, signal), 0);
        let what = format!("end(pid={}, sig={signal})", handle.pid);
        ended_for(&handle.pidfd, &what, stall);
    }

    async fn api(&self, who: &str, method: &str, path: &str, body: Value) -> Value {
        let token = &self.tokens.iter().find(|t| t.0 == who).unwrap().1;
        let url = format!("http://{}/api/v1/{path}", self.at);
        let reply = self
            .client
            .request(method.parse().unwrap(), url)
            .header("authorization", format!("token {token}"))
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .unwrap_or_else(|err| {
                let stall = self.stall();
                let what = format!("forge.api {method} {path}: {err}");
                let report = if err.is_timeout() {
                    stall.timeout_report(&what)
                } else {
                    stall.report(&what)
                };
                stall.stop();
                panic!("{report}");
            });
        let status = reply.status();
        let body = reply.text().await.unwrap_or_else(|err| {
            let stall = self.stall();
            let what = format!("forge.api body {method} {path}: {err}");
            let report = if err.is_timeout() {
                stall.timeout_report(&what)
            } else {
                stall.report(&what)
            };
            stall.stop();
            panic!("{report}");
        });
        assert!(status.is_success(), "{method} {path}: {status} {body}");
        serde_json::from_str(&body).unwrap_or(Value::Null)
    }
}

fn tls() -> rustls::ClientConfig {
    let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
    rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(rustls::RootCertStore::empty())
        .with_no_client_auth()
}

/// One repository with an open pull request whose source may be in a fork.
struct Repo<'a> {
    forge: &'a Forge,
    id: u64,
    name: String,
    source: String,
    base: String,
    head: String,
    merge: String,
    mark: String,
    receiver: String,
}

impl<'a> Repo<'a> {
    async fn new(forge: &'a Forge, name: &str, fork: bool) -> Self {
        Self::initial(forge, name, fork, None).await.marked()
    }

    fn marked(mut self) -> Self {
        self.mark = self.mark_after("", None);
        self.ok(self.push("lander", "owner", &format!("{}:{MARK}", self.mark)));
        self
    }

    async fn unmarked(forge: &'a Forge, name: &str, fork: bool) -> Self {
        Self::initial(forge, name, fork, None).await
    }

    async fn initial(forge: &'a Forge, name: &str, fork: bool, tests: Option<&str>) -> Self {
        let files = tests.map(|t| ("tests.toml", t));
        Self::with_files(forge, name, fork, files.as_slice()).await
    }

    async fn with_files(forge: &'a Forge, name: &str, fork: bool, files: &[(&str, &str)]) -> Self {
        let made = forge
            .api("owner", "POST", "user/repos", json!({"name": name}))
            .await;
        let full = format!("repos/owner/{name}");
        for who in ["lander", "writer"] {
            let path = format!("{full}/collaborators/{who}");
            forge
                .api("owner", "PUT", &path, json!({"permission": "write"}))
                .await;
        }
        let mut r = Self {
            forge,
            id: made["id"].as_u64().unwrap(),
            name: name.into(),
            source: "owner".into(),
            base: String::new(),
            head: String::new(),
            merge: String::new(),
            mark: String::new(),
            receiver: String::new(),
        };
        r.ok(Command::new("git").args(["init", "-q"]).arg(r.work()));
        for &(path, text) in files {
            let file = r.work().join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            write(&file, text, 0o600);
            r.ok(r.git("owner").args(["add", path]));
        }
        let tree = r.ok(r.git("owner").arg("write-tree"));
        r.base = r.commit_tree("owner", &tree, &[]);
        r.ok(r.push("owner", "owner", &format!("{}:{MAIN}", r.base)));
        let rule = json!({"rule_name": "main", "enable_push": true,
            "enable_push_whitelist": true, "push_whitelist_usernames": ["lander"]});
        forge
            .api("owner", "POST", &format!("{full}/branch_protections"), rule)
            .await;
        if fork {
            forge
                .api("writer", "POST", &format!("{full}/forks"), json!({}))
                .await;
            r.source = "writer".into();
        }
        r.head = r.commit_tree("writer", &tree, &[&r.base]);
        let pr = r.open_pull(&r.source, TASK, &r.head, "work").await;
        assert_eq!(pr["number"], 1);
        r.merge = r.commit_tree("lander", &tree, &[&r.base, &r.head]);
        r.install();
        r.receiver = r.probe(None).receiver;
        r
    }

    async fn open_pull(&self, source: &str, branch: &str, head: &str, title: &str) -> Value {
        self.ok(self.push("writer", source, &format!("{head}:{branch}")));
        // The forge records a pushed branch later, from a queue.
        self.ok(&mut Forge::command(
            self.forge.dir.path(),
            &["manager", "flush-queues"],
        ));
        let name = branch.strip_prefix("refs/heads/").unwrap();
        let head = if source == "owner" {
            name.to_owned()
        } else {
            format!("{source}:{name}")
        };
        let ask = json!({"title": title, "head": head, "base": "main"});
        let pulls = format!("repos/owner/{}/pulls", self.name);
        self.forge.api("writer", "POST", &pulls, ask).await
    }

    fn work(&self) -> PathBuf {
        self.forge.path(&format!("work-{}", self.name))
    }

    fn bare(&self, owner: &str) -> PathBuf {
        self.forge.path(&format!("repos/{owner}/{}.git", self.name))
    }

    /// Longer than the address of a socket may be, wherever the tests run.
    fn state(&self) -> PathBuf {
        self.forge
            .path(&format!("state-{}-{}", self.name, "x".repeat(108)))
    }

    fn git(&self, who: &str) -> Command {
        let mut cmd = Command::new("git");
        cmd.current_dir(self.work())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env(
                "GIT_CONFIG_GLOBAL",
                self.forge.path(&format!("{who}.gitconfig")),
            );
        cmd
    }

    fn stall(&self) -> Stall<'_> {
        Stall {
            state: Some(self.state()),
            ..self.forge.stall()
        }
    }

    fn output(&self, cmd: &mut Command) -> Output {
        run_output(cmd, self.stall())
    }

    fn ok(&self, cmd: &mut Command) -> String {
        let out = self.output(cmd);
        assert!(out.status.success(), "{cmd:?}: {}", text(&out));
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn ok_both(&self, cmd: &mut Command) -> String {
        let out = self.output(cmd);
        assert!(out.status.success(), "{cmd:?}: {}", text(&out));
        text(&out)
    }

    fn wait_output(&self, what: &str, child: Child) -> Output {
        wait_child(what, child, self.stall())
    }

    fn end_handle(&self, handle: &Handle, signal: i32) {
        self.forge.end_handle_with(handle, signal, &self.stall());
    }

    fn track_holder_for(&self, server: u32) {
        if server == 0 {
            return;
        }
        for holder in find_holders(self.forge.dir.path(), Some(server)) {
            for child in find_child_handles(&holder, None) {
                self.forge.track_handle("holder-child", &child);
            }
            self.forge.track_handle("holder", &holder);
        }
    }

    fn lockers(&self, server: u32) -> [Handle; 3] {
        let mut holders = find_holders(self.forge.dir.path(), Some(server));
        assert_eq!(holders.len(), 1, "expected one holder for push {server}");
        let holder = holders.remove(0);
        let mut db = find_child_handles(&holder, Some("sqlite3"));
        let mut git = find_child_handles(&holder, Some("git"));
        assert_eq!(db.len(), 1, "expected one sqlite3 child of {}", holder.pid);
        assert_eq!(git.len(), 1, "expected one git child of {}", holder.pid);
        let db = db.remove(0);
        let git = git.remove(0);
        self.forge.track_handle("holder", &holder);
        self.forge.track_handle("holder-db", &db);
        self.forge.track_handle("holder-git", &git);
        [holder, db, git]
    }

    fn local(&self, owner: &str, args: &[&str]) -> Output {
        let mut cmd = Command::new("git");
        cmd.arg("--git-dir").arg(self.bare(owner)).args(args);
        self.output(&mut cmd)
    }

    /// A new commit each time, even with the same parents.
    fn commit(&self, who: &str, parents: &[&str]) -> String {
        let tree = self.ok(self.git(who).args(["mktree"]).stdin(Stdio::null()));
        self.commit_tree(who, &tree, parents)
    }

    fn commit_tree(&self, who: &str, tree: &str, parents: &[&str]) -> String {
        let mut cmd = self.git(who);
        cmd.args(["commit-tree", tree, "-m", &hgl_ai_kit::hub::new_id()]);
        for p in parents {
            cmd.args(["-p", p]);
        }
        self.ok(&mut cmd)
    }

    fn push_many(&self, who: &str, owner: &str, refs: &[&str]) -> Command {
        let url = format!("http://{}/{owner}/{}.git", self.forge.at, self.name);
        let mut cmd = self.git(who);
        cmd.args(["push", "--atomic", "--porcelain"])
            .arg(url)
            .args(refs);
        cmd
    }

    fn push(&self, who: &str, owner: &str, spec: &str) -> &'static mut Command {
        Box::leak(Box::new(self.push_many(who, owner, &[spec])))
    }

    fn settings(&self, more: &str) {
        let root = self.forge.dir.path().display();
        let text = format!(
            "[receiver]\nlander = 2\nrepositories = \"{root}/repos\"\ndatabase = \"{root}/forge.db\"\n\
             landing_settings = \"{root}/landing.toml\"\n{more}\
             [receiver.hub]\nurl = \"{}\"\ncredential = \"{root}/hub.key\"\n",
            self.forge.hub.url()
        );
        write(&self.state().join("receiver.toml"), &text, 0o600);
    }

    /// `init` or `renew`, as the operator runs it, or a hook without Git.
    fn receive(&self, what: &str) -> Command {
        let mut cmd = Command::new(program());
        cmd.args(["receive", "--config"]);
        cmd.arg(self.state().join("receiver.toml"));
        cmd.arg("--state").arg(self.state());
        cmd.args(["--push", "1", what]);
        if what != "pre-receive" {
            cmd.arg(self.id.to_string());
        }
        cmd
    }

    /// `show`, which takes no repository.
    fn show(&self) -> Command {
        let mut cmd = Command::new(program());
        cmd.args(["receive", "--config"]);
        cmd.arg(self.state().join("receiver.toml"));
        cmd.arg("--state").arg(self.state());
        cmd.args(["--push", "1", "show"]);
        cmd
    }

    fn install(&self) {
        let state = self.state();
        std::fs::create_dir(&state).unwrap();
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
        self.settings("");
        self.ok(&mut self.receive("init"));
        let run = format!(
            "{} receive --config {s}/receiver.toml --state {s}",
            program().display(),
            s = state.display()
        );
        let hooks = self.bare("owner").join("hooks");
        write(
            &hooks.join("pre-receive.d/receiver"),
            &format!(
                "#!/bin/sh\nin=$(cat)\nprintf '%s\\n' \"$in\" | {run} --push $PPID pre-receive || exit 1\n\
                 case \"$in\" in *{MAIN}*) [ -p {s}/late ] && {{ exec 9<>{s}/late; echo > {s}/late.at; read x <&9; exec 9<&-; }};; esac\nexit 0\n",
                s = state.display()
            ),
            0o700,
        );
        std::fs::create_dir(state.join("bin")).unwrap();
        write(
            &state.join("bin/sqlite3"),
            &format!(
                "#!/bin/sh\n[ -p {s}/database ] && {{ exec 9<>{s}/database; echo $PPID $$ > {s}/database.at; read x <&9; exec 9<&-; }}\n\
                 PATH=${{PATH#*:}}\nexec sqlite3 \"$@\"\n",
                s = state.display()
            ),
            0o700,
        );
        write(
            &hooks.join("reference-transaction"),
            &format!(
                "#!/bin/sh\nPATH={s}/bin:$PATH\nin=$(cat)\n\
                 stop() {{ [ -p {s}/$1 ] || return 0; exec 9<>{s}/$1; echo $PPID $$ > {s}/$1.at; read x <&9; exec 9<&-; }}\n\
                 case \"$1 $in\" in prepared*{MARK}*) stop before;; committed*{MAIN}*) stop after;; esac\n\
                 printf '%s\\n' \"$in\" | {run} --push $PPID $1 2>> {s}/refusals; rc=$?\n\
                 case \"$1 $in\" in committed*{MAIN}*) stop done;; esac\n\
                 [ $rc = 0 ] || exit 1\n\
                 case \"$1 $in\" in prepared*{MARK}*) stop held;; esac\n\
                 [ $1 != committed ] || printf '%s\\n' \"$in\" >> {s}/committed\n\
                 exit 0\n",
                s = state.display()
            ),
            0o700,
        );
    }

    /// The two hooks as the README gives them, with its two names filled in.
    fn install_as_documented(&self) {
        let state = self.state().display().to_string();
        for name in ["reference-transaction", "pre-receive.d/receiver"] {
            let (_, after) = README
                .split_once(&format!("`hooks/{name}`:\n\n```sh\n"))
                .unwrap();
            let (hook, _) = after.split_once("```").unwrap();
            let hook = hook.replace("FILE", &format!("{state}/receiver.toml"));
            let hook = hook.replace("STATE", &state);
            write(&self.bare("owner").join("hooks").join(name), &hook, 0o755);
        }
    }

    /// Change one setting. The hook reads the file on its next run.
    fn set(&self, line: &str) {
        let path = self.state().join("receiver.toml");
        let text = std::fs::read_to_string(&path).unwrap();
        write(
            &path,
            &text.replacen("[receiver]", &format!("[receiver]\n{line}"), 1),
            0o600,
        );
    }

    fn probe(&self, issues: Option<&str>) -> Answer {
        self.probe_for(1, issues)
    }

    fn probe_for(&self, pr: u64, issues: Option<&str>) -> Answer {
        let said = self.question_for(pr, issues);
        let line = said
            .lines()
            .find_map(|l| l.split_once("hgl-receiver "))
            .unwrap_or_else(|| panic!("no answer: {said}"));
        serde_json::from_str(line.1.trim()).unwrap()
    }

    /// What the receiver says to a question, whether or not it is an answer.
    fn question(&self, issues: Option<&str>) -> String {
        self.question_for(1, issues)
    }

    fn question_for(&self, pr: u64, issues: Option<&str>) -> String {
        let object = self.commit("lander", &[]);
        let name = format!("refs/lander/probe/{}", hgl_ai_kit::hub::new_id());
        let mut cmd = self.push_many("lander", "owner", &[&format!("{object}:{name}")]);
        if let Some(issues) = issues {
            cmd.args([
                "-o",
                &format!("hgl-pr={pr}"),
                "-o",
                &format!("hgl-issues={issues}"),
            ]);
        }
        let out = self.output(&mut cmd);
        assert!(!out.status.success(), "a question is never stored");
        text(&out)
    }

    /// The source branch's history.
    fn history(&self) -> PathBuf {
        self.bare(&self.source).join("logs").join(TASK)
    }

    /// Give the source branch's newest move another time.
    fn moved_at(&self, second: u64) {
        let log = std::fs::read_to_string(self.history()).unwrap();
        let newest = log.split_inclusive('\n').next_back().unwrap();
        let older = &log[..log.len() - newest.len()];
        let [who, zone] = parts(newest);
        std::fs::write(self.history(), format!("{older}{who} {second} {zone}")).unwrap();
    }

    async fn land(&self) -> Land {
        self.land_for("").await
    }

    /// A landing by the rules, with everything as it stands now.
    async fn land_for(&self, issues: &str) -> Land {
        let source = self.probe(Some(issues)).source.unwrap();
        let settings = std::fs::read(self.forge.path("landing.toml")).unwrap();
        Land {
            pr: 1,
            base: self.base.clone(),
            head: self.head.clone(),
            visit: source.visit,
            by: By::Rules,
            evidence: Some(Evidence {
                issues: issues.split(',').filter_map(|i| i.parse().ok()).collect(),
                facts: source.facts,
                hub: bound(&self.forge.hub).await,
                settings: hex::encode(<Sha256 as sha2::Digest>::digest(settings)),
            }),
        }
    }

    fn mark_after(&self, previous: &str, land: Option<Land>) -> String {
        let attempt = Attempt {
            v: 1,
            receiver: self.receiver.clone(),
            nonce: hgl_ai_kit::hub::new_id(),
            land,
        };
        self.mark_with(previous, &attempt)
    }

    fn mark_with(&self, previous: &str, attempt: &Attempt) -> String {
        self.mark_message(previous, &attempt.message().unwrap())
    }

    fn mark_message(&self, previous: &str, message: &str) -> String {
        let tree = self.ok(self.git("lander").arg("mktree").stdin(Stdio::null()));
        let mut cmd = self.git("lander");
        cmd.args(["commit-tree", &tree, "-m", message]);
        if !previous.is_empty() {
            cmd.args(["-p", previous]);
        }
        self.ok(&mut cmd)
    }

    fn landing(&self, mark: &str) -> Command {
        let main = format!("{}:{MAIN}", self.merge);
        self.push_many("lander", "owner", &[&main, &format!("{mark}:{MARK}")])
    }

    fn fence(&self, mark: &str) -> Command {
        self.push_many("lander", "owner", &[&format!("{mark}:{MARK}")])
    }

    /// What `renew` replaces.
    fn seed(&self) -> PathBuf {
        self.state().join(format!("{}.id", self.id))
    }

    fn at(&self, name: &str) -> String {
        let out = self.local("owner", &["rev-parse", "--verify", "-q", name]);
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn assert_unmoved(&self, why: &str) {
        assert_eq!(self.at(MAIN), self.base, "{why}");
        assert_eq!(self.at(MARK), self.mark, "{why}");
    }

    /// Nothing says how a push ended, so a question, a fence and a landing are
    /// all refused, and the reason names the operator's way out.
    fn assert_unrecorded(&self, landing: &str) {
        let object = self.commit("lander", &[]);
        let fence = self.mark_after(&self.mark, None);
        for mut push in [
            self.push_many(
                "lander",
                "owner",
                &[&format!("{object}:refs/lander/probe/x")],
            ),
            self.fence(&fence),
            self.landing(landing),
        ] {
            let out = self.output(&mut push);
            assert!(!out.status.success(), "{push:?}");
            let said = text(&out);
            assert!(said.contains("is not recorded"), "{said}");
            assert!(said.contains(&format!("`renew {}`", self.id)), "{said}");
            assert!(!said.contains("hgl-receiver "), "{said}");
            self.assert_unmoved("not recorded");
        }
    }

    fn assert_landed(&self, mark: &str) {
        assert_eq!(self.at(MAIN), self.merge);
        assert_eq!(self.at(MARK), mark);
    }

    fn kill_held_push(&self, mark: &str, check: impl FnOnce(&Self)) {
        self.arm("held");
        let mut push = self.spawn("push", &mut self.landing(mark));
        let [server, hook] = self.stands_handles("held", &mut push);
        let [holder, ..] = self.lockers(server.pid);
        check(self);
        self.end_handle(&server, libc::SIGTERM);
        self.open_watching("held", hook.pid);
        assert!(
            !self
                .wait_output("push wait_with_output", push)
                .status
                .success()
        );
        ended_for(&holder.pidfd, "holder exit", &self.stall());
        self.assert_unmoved("killed");
    }

    fn arm(&self, barrier: &str) {
        for name in [barrier.to_owned(), format!("{barrier}.at")] {
            self.ok(Command::new("mkfifo").arg(self.state().join(name)));
        }
    }

    /// The process that receives the push now stands at the barrier. A push
    /// that ends first never gets there.
    fn reached(&self, barrier: &str, push: &mut Child) -> u32 {
        self.stands(barrier, push)[0]
    }

    /// Git's process, stopped after its `prepared` hook has ended and before it
    /// writes a ref. SIGCONT lets it go on.
    fn past_the_hook(&self, push: &mut Child) -> Handle {
        let [server, hook] = self.stands_handles("held", push);
        // It waits for the hook, and stops before it can see it end.
        signal_handle(&server, libc::SIGSTOP);
        self.open("held", push);
        ended_for(
            &hook.pidfd,
            "past_the_hook waiting for hook exit",
            &self.stall(),
        );
        server
    }

    /// Verified handles for the process that started the script at the barrier and the script.
    fn stands_handles(&self, barrier: &str, push: &mut Child) -> [Handle; 2] {
        let [parent, script] = self.stands_raw(barrier, push);
        assert!(parent != 0 && script != 0, "no pids at {barrier:?}");
        let parent = Handle {
            pid: parent,
            pidfd: pidfd(parent).expect("barrier parent exited"),
        };
        let script = Handle {
            pid: script,
            pidfd: pidfd(script).expect("barrier script exited"),
        };
        let root = self.forge.dir.path();
        let canonical_root = std::fs::canonicalize(root).ok();
        let root_dir = format!("{}/", root.display());
        let cwd = std::fs::read_link(format!("/proc/{}/cwd", script.pid));
        let script_cwd_ok = cwd.is_ok_and(|cwd| {
            cwd.starts_with(root)
                || canonical_root
                    .as_ref()
                    .is_some_and(|canon| cwd.starts_with(canon))
        });
        let cmd = std::fs::read(format!("/proc/{}/cmdline", script.pid));
        let script_cmd_ok = cmd.is_ok_and(|cmd| {
            cmd.windows(root_dir.len())
                .any(|w| w == root_dir.as_bytes())
        });
        let script_ok =
            proc_ppid(script.pid) == Some(parent.pid) && (script_cwd_ok || script_cmd_ok);
        let server_alive = self.forge.server_pidfd.as_ref().is_some_and(pidfd_alive);
        let from_server = server_alive && is_descendant_of(parent.pid, self.forge.server.id());
        let parent_ok = from_server || is_owned_holder(root, &parent, None);
        assert!(
            script_ok && parent_ok && pidfd_alive(&parent.pidfd) && pidfd_alive(&script.pidfd),
            "barrier participants at {barrier:?} could not be verified"
        );
        self.track_holder_for(parent.pid);
        [parent, script]
    }

    /// The process that started the script at the barrier, and the script's own.
    fn stands(&self, barrier: &str, push: &mut Child) -> [u32; 2] {
        let ids = self.stands_raw(barrier, push);
        self.track_holder_for(ids[0]);
        ids
    }

    fn stands_raw(&self, barrier: &str, push: &mut Child) -> [u32; 2] {
        let mut at = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(self.state().join(format!("{barrier}.at")))
            .unwrap();
        let deadline = Instant::now() + WAIT_LIMIT;
        let stall = self.stall();
        let what = format!("Repo::stands({barrier:?})");
        if !readable_until(&at, push.id(), deadline, &what, &stall) {
            let err = push.stderr.take().unwrap();
            let (said, timed_out) = drain_until(err, deadline);
            if timed_out {
                let report = stall.timeout_report(&format!("{what} draining stderr"));
                stall.stop();
                panic!("no push at {barrier:?}: {said}\n{report}");
            }
            panic!("no push at {barrier:?}: {said}{}", self.refusals());
        }
        let mut text = [0; 32];
        let n = at.read(&mut text).unwrap();
        let text = std::str::from_utf8(&text[..n]).unwrap();
        let mut ids = text.split_whitespace().map(|id| id.parse().unwrap());
        [(); 2].map(|()| ids.next().unwrap_or_default())
    }

    fn open(&self, barrier: &str, push: &Child) {
        self.open_watching(barrier, push.id());
    }

    fn open_watching(&self, barrier: &str, watch: u32) {
        let mut gate = self.gate_watching(barrier, watch);
        gate.write_all(b"\n").unwrap();
    }

    /// Only the script that stands at the barrier waits, for a line in this file.
    /// Those that come later pass.
    fn gate(&self, barrier: &str, watch: &Child) -> std::fs::File {
        self.gate_watching(barrier, watch.id())
    }

    /// Nonblocking open of the barrier FIFO; the hook opens it `O_RDWR` before writing `.at`.
    fn gate_watching(&self, barrier: &str, watch: u32) -> std::fs::File {
        let path = self.state().join(barrier);
        let stall = self.stall();
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).custom_flags(libc::O_NONBLOCK);
        match opts.open(&path) {
            Ok(gate) => {
                clear_nonblocking(gate.as_raw_fd());
                self.disarm(barrier);
                gate
            }
            Err(err) if err.raw_os_error() == Some(libc::ENXIO) => {
                let what = format!("Repo::gate({barrier:?}): no reader (watch pid={watch})");
                let report = stall.report(&what);
                stall.stop();
                panic!("{report}");
            }
            Err(err) => panic!("Repo::gate({barrier:?}): {err}"),
        }
    }

    /// Without a script at the barrier.
    fn disarm(&self, barrier: &str) {
        for name in [barrier.to_owned(), format!("{barrier}.at")] {
            std::fs::remove_file(self.state().join(name)).unwrap();
        }
    }

    fn back_up(&self) {
        let bare = self.bare("owner");
        let backup = bare.with_extension("backup");
        self.ok(Command::new("cp").arg("-a").arg(bare).arg(backup));
    }

    /// Put the refs of the backup back into the same directory.
    fn restore(&self) {
        let bare = self.bare("owner");
        let backup = bare.with_extension("backup");
        for part in ["refs", "logs", "packed-refs"] {
            let (from, to) = (backup.join(part), bare.join(part));
            self.ok(Command::new("rm").arg("-rf").arg(&to));
            if from.exists() {
                self.ok(Command::new("cp").arg("-a").arg(from).arg(to));
            }
        }
        self.assert_unmoved("restored");
    }

    fn spawn(&self, label: &str, cmd: &mut Command) -> Child {
        self.forge.spawn(label, cmd)
    }

    /// The receiver's own log.
    fn reports(&self) -> String {
        std::fs::read_to_string(self.state().join("receiver.log")).unwrap_or_default()
    }

    /// The files of the reports that the hub has not taken.
    fn waiting(&self) -> Vec<PathBuf> {
        let files = std::fs::read_dir(self.state()).unwrap();
        files
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|end| end == "report"))
            .collect()
    }

    /// The hub's address in the settings, for one where nothing listens or back.
    fn move_hub(&self, from: &str, to: &str) {
        let file = self.state().join("receiver.toml");
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains(from), "{text}");
        write(&file, &text.replace(from, to), 0o600);
    }

    fn refusals(&self) -> String {
        std::fs::read_to_string(self.state().join("refusals")).unwrap_or_default()
    }

    /// Move the source, as Git does under any writer, without the pull ref.
    /// Without `to` it is deleted.
    fn move_source(&self, to: &str, from: &str) {
        let mut args = vec!["-c", "core.logAllRefUpdates=true", "update-ref"];
        if to.is_empty() {
            args.extend(["-d", TASK, from]);
        } else {
            let mut fetch = Command::new("git");
            fetch.arg("--git-dir").arg(self.bare(&self.source));
            fetch.args(["fetch", "-q", "--no-write-fetch-head"]);
            self.ok(fetch.arg(self.work()).arg(to));
            args.extend([TASK, to, from]);
        }
        let out = self.local(&self.source, &args);
        assert!(out.status.success(), "{}", text(&out));
    }
}

const REPORT: &str = "evt.receiver.report";

/// The only report of repository `name` on the hub, checked against the contract.
async fn reported(hub: &LaidOut, name: &str) -> Value {
    let mut all = reports_of(hub, name).await;
    assert_eq!(all.len(), 1, "{name}: {all:?}");
    let event = all.remove(0);
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("evt.receiver.report.v1.schema.json");
    let schema = include_str!("../../../../contracts/receiver/evt.receiver.report.v1.schema.json");
    write(&file, schema, 0o600);
    let wrong = Schemas::new(&[dir.path().into()]).validate(&file, &event["body"]);
    assert!(wrong.is_empty(), "{event}: {wrong:?}");
    event
}

/// Every report of repository `name` that the hub has, in order.
async fn reports_of(hub: &LaidOut, name: &str) -> Vec<Value> {
    let events = hub.admin().get_stream("EVT").await.unwrap();
    let mut found = Vec::new();
    for seq in 1..=events.cached_info().state.last_sequence {
        let raw = events.get_raw_message(seq).await.unwrap();
        if raw.subject.as_str() == REPORT {
            let event: Value = serde_json::from_slice(&raw.payload).unwrap();
            if event["env"]["about"]["repo"] == name {
                found.push(event);
            }
        }
    }
    found
}

/// Every change here finishes after the lander's last read and after Git has
/// locked main and the mark, before the receiver looks.
#[tokio::test]
async fn a_source_change_that_wins_refuses_both_refs() {
    let forge = Forge::start().await;
    for (n, change) in [
        "move", "delete", "return", "again", "fork", "rename", "close", "rebase",
    ]
    .into_iter()
    .enumerate()
    {
        let r = Repo::new(&forge, &format!("first{n}"), change == "fork").await;
        let mark = r.mark_after(&r.mark, Some(r.land().await));
        r.arm("before");
        let mut push = r.spawn("push", &mut r.landing(&mark));
        r.reached("before", &mut push);
        let next = r.commit("writer", &[&r.head]);
        let pull = json!({"state": "closed"});
        let api = format!("repos/owner/{}", r.name);
        let why = match change {
            "move" | "fork" => {
                r.move_source(&next, &r.head);
                assert_eq!(r.at("refs/pull/1/head"), r.head, "a stale pull ref");
                "the head moved"
            }
            "delete" => {
                r.move_source("", &r.head);
                assert_eq!(r.at("refs/pull/1/head"), r.head);
                "the head moved"
            }
            "return" => {
                r.move_source(&next, &r.head);
                r.move_source(&r.head, &next);
                assert_eq!(r.at(TASK), r.head);
                "since the attempt's visit"
            }
            "again" => {
                // Deleted and made again by the same pusher. Only the time of
                // the entry tells the two apart.
                let same = std::fs::read_to_string(r.history()).unwrap();
                r.move_source("", &r.head);
                assert!(!r.history().exists());
                let who = same.split_once(' ').unwrap().1.split_once(' ').unwrap().1;
                let (name, rest) = who.split_once(" <").unwrap();
                let (email, _) = rest.split_once('>').unwrap();
                let made = r.local(
                    "owner",
                    &[
                        "-c",
                        "core.logAllRefUpdates=true",
                        "-c",
                        &format!("user.name={name}"),
                        "-c",
                        &format!("user.email={email}"),
                        "update-ref",
                        "-m",
                        same.trim_end().split_once('\t').unwrap().1,
                        TASK,
                        &r.head,
                        NONE,
                    ],
                );
                assert!(made.status.success(), "{}", text(&made));
                let again = std::fs::read_to_string(r.history()).unwrap();
                assert_eq!(parts(&again)[0], parts(&same)[0]);
                "since the attempt's visit"
            }
            "rename" => {
                forge
                    .api(
                        "writer",
                        "PATCH",
                        &format!("{api}/branches/task"),
                        json!({"name": "other"}),
                    )
                    .await;
                "since the attempt's visit"
            }
            "close" => {
                forge
                    .api("writer", "PATCH", &format!("{api}/pulls/1"), pull)
                    .await;
                // The adaptor finds a branch's closed pull request by this path.
                let path = format!("{api}/pulls/main/task");
                let found = forge.api("writer", "GET", &path, Value::Null).await;
                assert_eq!(found["number"], 1);
                assert_eq!(found["state"], "closed");
                "is not open onto main"
            }
            _ => {
                let new = json!({"new_branch_name": "side", "old_branch_name": "main"});
                forge
                    .api("writer", "POST", &format!("{api}/branches"), new)
                    .await;
                forge
                    .api(
                        "writer",
                        "PATCH",
                        &format!("{api}/pulls/1"),
                        json!({"base": "side"}),
                    )
                    .await;
                "is not open onto main"
            }
        };
        r.open("before", &push);
        let out = r.wait_output("push wait_with_output", push);
        assert!(!out.status.success(), "{change}: {}", text(&out));
        r.assert_unmoved(change);
        assert!(r.refusals().contains(why), "{change}: {}", r.refusals());
        if change == "close" {
            // Of two, the path names one. The list has both, the newest first.
            let ask = json!({"title": "again", "head": "task", "base": "main"});
            let made = forge
                .api("writer", "POST", &format!("{api}/pulls"), ask)
                .await;
            assert_eq!(made["number"], 2);
            let path = format!("{api}/pulls/main/task");
            let named = forge.api("writer", "GET", &path, Value::Null).await;
            assert!(named["number"] == 1 || named["number"] == 2, "{named}");
            let path = format!("{api}/pulls?state=all&limit=50");
            let listed = forge.api("writer", "GET", &path, Value::Null).await;
            assert_eq!(listed.as_array().unwrap().len(), 2);
            assert_eq!([&listed[0]["number"], &listed[1]["number"]], [2, 1]);
        }
    }
}

/// `git gc` writes the source branch's history into another file, with the same
/// text. That is no move.
#[tokio::test]
async fn a_gc_between_the_question_and_the_landing_changes_no_visit() {
    use std::os::unix::fs::MetadataExt;
    let forge = Forge::start().await;
    for (name, fork) in [("own", false), ("forked", true)] {
        let r = Repo::new(&forge, name, fork).await;
        let land = r.land().await;
        let file = || std::fs::metadata(r.history()).unwrap().ino();
        // Open, so that no other file can take its number.
        let _old = std::fs::File::open(r.history()).unwrap();
        let before = file();
        let gc = r.local(&r.source, &["gc", "--quiet"]);
        assert!(gc.status.success(), "{}", text(&gc));
        assert_ne!(file(), before, "{name}: the history is not written again");
        assert_eq!(r.probe(Some("")).source.unwrap().visit, land.visit);
        let mark = r.mark_after(&r.mark, Some(land));
        r.ok(&mut r.landing(&mark));
        r.assert_landed(&mark);
    }
}

/// `gc` after a push packs the refs with that push's environment. It moves none,
/// so it passes, is no landing and leaves the record as it is.
#[tokio::test]
async fn a_pack_passes_and_a_deletion_of_a_packed_mark_does_not() {
    let forge = Forge::start().await;
    let r = Repo::new(&forge, "packed", false).await;
    let bare = r.bare("owner");
    let run = |pusher: Option<&str>, args: &[&str]| {
        let mut cmd = Command::new("git");
        cmd.arg("--git-dir").arg(&bare).args(args);
        if let Some(pusher) = pusher {
            cmd.env("GITEA_REPO_ID", r.id.to_string());
            cmd.env("GITEA_PUSHER_ID", pusher);
        }
        r.output(&mut cmd)
    };
    let record = || std::fs::read_to_string(r.state().join(format!("{}.refs", r.id))).unwrap();
    let (before, reports) = (record(), r.reports());
    // The writer's push, the lander's, and the host's own shell.
    for pusher in [Some("3"), Some("2"), None] {
        // In files of their own, as after a landing.
        for (name, oid) in [(MAIN, &r.base), (MARK, &r.mark)] {
            std::fs::create_dir_all(bare.join(name).parent().unwrap()).unwrap();
            std::fs::write(bare.join(name), format!("{oid}\n")).unwrap();
        }
        let out = run(pusher, &["pack-refs", "--all", "--prune"]);
        assert!(out.status.success(), "{pusher:?}: {}", text(&out));
        let packed = std::fs::read_to_string(bare.join("packed-refs")).unwrap();
        for (name, oid) in [(MAIN, &r.base), (MARK, &r.mark)] {
            assert!(packed.contains(&format!("{oid} {name}\n")), "{packed}");
            assert!(!bare.join(name).exists(), "{pusher:?}: {name}");
        }
        r.assert_unmoved("packed");
        assert_eq!(record(), before, "{pusher:?}");
        assert_eq!(r.reports(), reports, "{pusher:?}");
        let out = run(pusher, &["update-ref", "-d", MARK]);
        assert!(!out.status.success(), "{pusher:?}: the mark is deleted");
        r.assert_unmoved("a packed mark");
        // The log tells of the one from the shell.
        assert_eq!(r.reports() == reports, pusher.is_some());
    }
    let mark = r.mark_after(&r.mark, Some(r.land().await));
    r.ok(&mut r.landing(&mark));
    r.assert_landed(&mark);
}

/// Forgejo lets a writer push refs outside branches and tags. One below the mark
/// would keep Git from making it.
#[tokio::test]
async fn a_writer_cannot_block_the_first_mark() {
    let forge = Forge::start().await;
    let r = Repo::unmarked(&forge, "first", false).await;
    for name in ["refs/lander", "refs/lander/mark/x", "refs/lander/other"] {
        let spec = format!("{}:{name}", r.head);
        let out = r.output(r.push("writer", "owner", &spec));
        assert!(!out.status.success(), "{name}");
        assert!(text(&out).contains("only the lander"), "{}", text(&out));
        assert_eq!(r.at(name), "");
    }
    let mark = r.mark_after("", None);
    r.ok(&mut r.fence(&mark));
    assert_eq!(r.at(MARK), mark);
}

/// The question and the attempt name the same issues, each in its own order.
#[tokio::test]
async fn the_order_of_the_issues_changes_no_facts() {
    let forge = Forge::start().await;
    let r = Repo::new(&forge, "order", false).await;
    let mut issues = Vec::new();
    for title in ["one", "two"] {
        let path = "repos/owner/order/issues";
        let made = forge
            .api("writer", "POST", path, json!({"title": title}))
            .await;
        issues.push(made["number"].as_u64().unwrap());
    }
    let (a, b) = (issues[0], issues[1]);
    let facts = |issues: String| r.probe(Some(&issues)).source.unwrap().facts;
    let mut land = r.land_for(&format!("{a},{b}")).await;
    let evidence = land.evidence.as_mut().unwrap();
    assert_eq!(facts(format!("{b},{a},{b}")), evidence.facts);
    assert_ne!(facts(a.to_string()), evidence.facts);
    evidence.issues = vec![b, a];
    let mark = r.mark_after(&r.mark, Some(land));
    r.ok(&mut r.landing(&mark));
    r.assert_landed(&mark);
}

/// The record refuses after the holder has made its socket.
#[tokio::test]
async fn a_refused_holder_leaves_no_file() {
    let forge = Forge::start().await;
    let r = Repo::new(&forge, "left", false).await;
    let mark = r.mark_after(&r.mark, Some(r.land().await));
    r.arm("before");
    let mut push = r.spawn("push", &mut r.landing(&mark));
    r.reached("before", &mut push);
    let file = r.state().join(format!("{}.refs", r.id));
    let kept = std::fs::read_to_string(&file).unwrap();
    assert!(kept.contains(&r.base), "{kept}");
    std::fs::write(&file, kept.replace(&r.base, &r.head)).unwrap();
    r.open("before", &push);
    assert!(
        !r.wait_output("push wait_with_output", push)
            .status
            .success()
    );
    r.assert_unmoved("another record");
    let said = r.refusals();
    assert!(said.contains("not where this receiver left it"), "{said}");
    let left: Vec<_> = std::fs::read_dir(r.state())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|e| e == "sock" || e == "wait"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
    std::fs::write(&file, kept).unwrap();
    r.ok(&mut r.landing(&mark));
    r.assert_landed(&mark);
}

#[tokio::test]
async fn a_question_reports_the_newest_move_of_the_source_branch() {
    let forge = Forge::start().await;
    let r = Repo::new(&forge, "moves", true).await;
    r.moved_at(1_704_067_200);
    let first = r.probe(Some("")).source.unwrap();
    assert_eq!(first.moved.as_deref(), Some("2024-01-01T00:00:00Z"));

    let next = r.commit("writer", &[&r.head]);
    r.move_source(&next, &r.head);
    r.moved_at(1_704_067_201);
    let away = r.probe(Some("")).source.unwrap();
    assert_eq!(away.head, next);
    assert_eq!(away.moved.as_deref(), Some("2024-01-01T00:00:01Z"));

    r.move_source(&r.head, &next);
    r.moved_at(1_704_067_202);
    let returned = r.probe(Some("")).source.unwrap();
    assert_eq!(returned.head, first.head);
    assert_ne!(returned.visit, first.visit);
    assert_eq!(returned.moved.as_deref(), Some("2024-01-01T00:00:02Z"));
}

#[tokio::test]
async fn a_source_without_history_supplies_no_move_boundary() {
    let forge = Forge::start().await;
    let r = Repo::new(&forge, "no-history", false).await;
    std::fs::remove_file(r.history()).unwrap();
    let said = r.question(Some(""));
    assert!(said.contains("the source branch has no history"), "{said}");
    assert!(!said.contains("hgl-receiver "), "{said}");
}

/// A branch made again within the second of its newest move would have the same
/// history, so no visit is told before that second is over.
#[tokio::test]
async fn a_question_is_answered_once_the_newest_moves_second_is_over() {
    let forge = Forge::start().await;
    let r = Repo::new(&forge, "second", false).await;
    let now = || {
        let now = std::time::SystemTime::now();
        now.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
    };
    let moved = now();
    r.moved_at(moved);
    r.probe(Some(""));
    assert!(now() > moved);
    // The clock went back: that second can come again.
    r.moved_at(now() + 3600);
    let said = r.question(Some(""));
    assert!(said.contains("later than the forge's clock"), "{said}");
    assert!(!said.contains("hgl-receiver "), "{said}");
}

/// While the receiver holds its locks no writer can change the source or the
/// forge's facts. What they started goes through after both refs committed.
#[tokio::test]
async fn an_accepted_landing_commits_before_a_competing_change() {
    let forge = Forge::start().await;
    for (name, fork) in [("own", false), ("forked", true)] {
        let r = Repo::new(&forge, name, fork).await;
        let mark = r.mark_after(&r.mark, Some(r.land().await));
        r.arm("held");
        let mut push = r.spawn("push", &mut r.landing(&mark));
        r.reached("held", &mut push);
        let next = r.commit("writer", &[&r.head]);
        for args in [
            vec!["update-ref", TASK, &r.base, &r.head],
            vec!["update-ref", "-d", TASK, &r.head],
            vec!["branch", "-m", "task", "other"],
        ] {
            let out = r.local(&r.source, &args);
            assert!(!out.status.success(), "{args:?} passed the lock");
        }
        let dismiss = || {
            let mut db = Command::new("sqlite3");
            db.args(["-batch", "-init", "/dev/null"]);
            db.arg(forge.path("forge.db"));
            r.output(db.arg("UPDATE review SET dismissed = 1;"))
        };
        assert!(text(&dismiss()).contains("locked"));
        r.assert_unmoved("held, not committed");
        let writer = r.spawn(
            "writer",
            r.push("writer", &r.source, &format!("{next}:{TASK}")),
        );
        r.open("held", &push);
        let out = r.wait_output("landing wait_with_output", push);
        assert!(out.status.success(), "{}", text(&out));
        r.assert_landed(&mark);
        let out = r.wait_output("writer wait_with_output", writer);
        assert!(out.status.success(), "{}", text(&out));
        assert!(dismiss().status.success());
        if !fork {
            let log = std::fs::read_to_string(r.state().join("committed")).unwrap();
            let line = |name: &str| {
                log.lines().position(|l| {
                    l.starts_with(&r.base) && l.ends_with(name)
                        || l.contains(&format!("{next} {name}"))
                })
            };
            assert!(line(MAIN).unwrap() < line(TASK).unwrap(), "{log}");
        }
        assert!(
            std::fs::read_dir(r.state())
                .unwrap()
                .all(|e| { e.unwrap().path().extension().is_none_or(|x| x != "sock") })
        );
    }
}

#[tokio::test]
async fn a_wrong_or_missing_guard_moves_nothing() {
    let forge = Forge::start().await;
    let r = Repo::new(&forge, "guard", false).await;
    let good = r.land().await;
    let main = format!("{}:{MAIN}", r.merge);
    let refuse = |mut cmd: Command, why: &str| {
        let out = r.output(&mut cmd);
        assert!(!out.status.success(), "{why}");
        assert!(text(&out).contains(why), "{why}: {}", text(&out));
        r.assert_unmoved(why);
    };
    refuse(
        r.push_many("lander", "owner", &[&main]),
        "only with its mark",
    );
    let other = r.mark_after("", None);
    refuse(
        r.push_many("writer", "owner", &[&format!("+{other}:{MARK}")]),
        "only the lander moves its mark",
    );
    refuse(
        r.push_many("lander", "owner", &[&format!(":{MARK}")]),
        "nothing else",
    );
    refuse(r.landing(&r.mark_after(&r.mark, None)), "disagree");
    refuse(
        r.landing(&r.commit("lander", &[&r.mark])),
        "states no attempt",
    );
    let spent = format!("+{}:{MARK}", r.mark_after("", Some(good.clone())));
    refuse(
        r.push_many("lander", "owner", &[&main, &spent]),
        "does not follow",
    );
    for (land, why) in [
        (
            Land {
                pr: 2,
                ..good.clone()
            },
            "no pull request 2",
        ),
        (
            Land {
                base: r.head.clone(),
                ..good.clone()
            },
            "not at the attempt's base",
        ),
        (
            Land {
                head: r.base.clone(),
                ..good.clone()
            },
            "does not join",
        ),
        (
            Land {
                visit: "0".repeat(64),
                ..good.clone()
            },
            "since the attempt's visit",
        ),
        (
            Land {
                evidence: good.evidence.clone().map(|e| Evidence {
                    facts: "0".repeat(64),
                    ..e
                }),
                ..good.clone()
            },
            "changed on the forge",
        ),
    ] {
        refuse(r.landing(&r.mark_after(&r.mark, Some(land))), why);
    }
    let elsewhere = Attempt {
        v: 1,
        receiver: "0".repeat(32),
        nonce: hgl_ai_kit::hub::new_id(),
        land: Some(good.clone()),
    };
    refuse(
        r.landing(&r.mark_with(&r.mark, &elsewhere)),
        "names another receiver",
    );
    // Protection still decides who may push main at all.
    let out = r.output(r.push("writer", "owner", &main));
    assert!(!out.status.success());
    r.assert_unmoved("protected");
    let mark = r.mark_after(&r.mark, Some(good));
    r.ok(&mut r.landing(&mark));
    r.assert_landed(&mark);
}

/// A dismissal or a new label with no webhook. The rules attempt loses; the
/// override sets evidence aside and still needs the head and the visit.
#[tokio::test]
async fn forge_facts_that_change_first_refuse_rules_and_not_an_override() {
    let forge = Forge::start().await;
    for change in ["dismiss", "label", "edit", "title"] {
        let r = Repo::new(&forge, change, false).await;
        let api = format!("repos/owner/{}", r.name);
        let issue = forge
            .api(
                "writer",
                "POST",
                &format!("{api}/issues"),
                json!({"title": "task"}),
            )
            .await["number"]
            .to_string();
        let review = json!({"event": "APPROVED", "commit_id": r.head, "body": "P2: slow"});
        let review = forge
            .api("owner", "POST", &format!("{api}/pulls/1/reviews"), review)
            .await["id"]
            .to_string();
        let land = r.land_for(&issue).await;
        let mark = r.mark_after(&r.mark, Some(land.clone()));
        r.arm("before");
        let mut push = r.spawn("push", &mut r.landing(&mark));
        r.reached("before", &mut push);
        if change == "dismiss" {
            let path = format!("{api}/pulls/1/reviews/{review}/dismissals");
            forge
                .api("owner", "POST", &path, json!({"message": "no"}))
                .await;
        } else if change == "edit" {
            let mut find = Command::new("sqlite3");
            find.args(["-readonly", "-init", "/dev/null"]);
            find.arg(forge.path("forge.db"));
            let comment = r.ok(find.arg(format!(
                "SELECT id FROM comment WHERE type = 22 AND review_id = {review};"
            )));
            let path = format!("{api}/issues/comments/{comment}");
            forge
                .api("owner", "PATCH", &path, json!({"body": "P1: slow"}))
                .await;
        } else if change == "title" {
            let path = format!("{api}/pulls/1");
            forge
                .api("writer", "PATCH", &path, json!({"title": "more work"}))
                .await;
        } else {
            let label = json!({"name": "risk-high", "color": "#ff0000"});
            let id = &forge
                .api("owner", "POST", &format!("{api}/labels"), label)
                .await["id"];
            let path = format!("{api}/issues/{issue}/labels");
            forge
                .api("owner", "POST", &path, json!({"labels": [id]}))
                .await;
        }
        r.open("before", &push);
        assert!(
            !r.wait_output("push wait_with_output", push)
                .status
                .success()
        );
        r.assert_unmoved(change);
        assert!(
            r.refusals().contains("changed on the forge"),
            "{}",
            r.refusals()
        );
        let mark = r.mark_after(
            &r.mark,
            Some(Land {
                by: By::Override,
                evidence: None,
                ..land
            }),
        );
        r.ok(&mut r.landing(&mark));
        r.assert_landed(&mark);
    }
}

/// Each input of `facts` in `receiver-answer.v1`, changed alone and with no
/// webhook. The landing compares the same digest.
#[tokio::test]
async fn every_forge_fact_changes_the_digest() {
    let forge = Forge::start().await;
    let r = Repo::new(&forge, "facts", false).await;
    let sql = |text: &str| {
        let mut db = Command::new("sqlite3");
        db.args(["-batch", "-bail", "-init", "/dev/null"]);
        r.ok(db.arg(forge.path("forge.db")).arg(text))
    };
    let review = json!({"event": "COMMENT", "commit_id": r.head, "body": "P2: slow"});
    let path = "repos/owner/facts/pulls/1/reviews";
    let review = forge.api("writer", "POST", path, review).await["id"].to_string();
    // From here on nothing else uses the database, and Git's part is played.
    forge.end_server(libc::SIGTERM);
    let facts = || {
        let mut hook = r.receive("pre-receive");
        hook.env("GIT_DIR", r.bare("owner"));
        hook.env("GITEA_REPO_ID", r.id.to_string());
        hook.env("GITEA_PUSHER_ID", "2");
        hook.env("GIT_PUSH_OPTION_COUNT", "1");
        hook.env("GIT_PUSH_OPTION_0", "hgl-pr=1");
        hook.stdin(Stdio::piped());
        let mut hook = r.spawn("hook", &mut hook);
        let question = format!("{NONE} {} refs/lander/probe/x\n", r.base);
        let mut stdin = hook.stdin.take().unwrap();
        stdin.write_all(question.as_bytes()).unwrap();
        drop(stdin);
        let said = text(&r.wait_output("hook wait_with_output", hook));
        let answer = said.lines().find_map(|l| l.strip_prefix("hgl-receiver "));
        let answer: Answer = serde_json::from_str(answer.expect(&said)).unwrap();
        answer.source.unwrap().facts
    };
    // The commits here have no files, so the forge itself takes no code comment.
    let comment = sql(&format!(
        "INSERT INTO comment (type, poster_id, original_author, original_author_id, issue_id, \
         review_id, resolve_doer_id, invalidated, tree_path, line, commit_sha, old_ref, content) \
         SELECT 21, reviewer_id, '', 0, issue_id, id, 0, 0, 'a.rs', 3, '{0}', '{0}', 'P2' \
         FROM review WHERE id = {review}; SELECT last_insert_rowid();",
        r.head
    ));
    let writer = sql(&format!(
        "SELECT reviewer_id FROM review WHERE id = {review};"
    ));
    let pull = sql(&format!("SELECT issue_id FROM review WHERE id = {review};"));
    let mut last = facts();
    assert_eq!(facts(), last);
    for (table, id, change) in [
        ("comment", &comment, "poster_id = 2"),
        ("comment", &comment, "original_author = 'someone'"),
        ("comment", &comment, "original_author_id = 9"),
        ("comment", &comment, "tree_path = 'b.rs'"),
        ("comment", &comment, "line = -3"),
        ("comment", &comment, "commit_sha = 'c'"),
        ("comment", &comment, "old_ref = 'c'"),
        ("comment", &comment, "content = 'P1'"),
        ("comment", &comment, "resolve_doer_id = 2"),
        ("comment", &comment, "invalidated = 1"),
        // The review still has its first author: another name, another kind.
        ("user", &writer, "lower_name = 'bot'"),
        ("user", &writer, "type = 4"),
        ("review", &review, "reviewer_id = 2"),
        ("review", &review, "reviewer_team_id = 1"),
        ("review", &review, "original_author = 'someone'"),
        ("review", &review, "original_author_id = 9"),
        ("review", &review, "type = 1"),
        ("review", &review, "commit_id = 'c'"),
        ("review", &review, "content = 'P1'"),
        ("review", &review, "dismissed = 1"),
        ("issue", &pull, "name = 'more work'"),
        ("issue", &pull, "content = 'more text'"),
    ] {
        sql(&format!("UPDATE {table} SET {change} WHERE id = {id};"));
        let now = facts();
        assert_ne!(now, last, "{table}: {change}");
        last = now;
    }
}

/// The original push stays in the forge past the recovery fence. Then the
/// other case: it was accepted and only its answer was lost.
#[tokio::test]
async fn a_fence_refuses_a_late_push_and_keeps_an_accepted_one() {
    let forge = Forge::start().await;
    let mut r = Repo::new(&forge, "late", false).await;
    let mark = r.mark_after(&r.mark, Some(r.land().await));
    r.arm("late");
    let mut push = r.spawn("push", &mut r.landing(&mark));
    r.reached("late", &mut push);
    let fence = r.mark_after(&r.mark, None);
    r.ok(r.push("lander", "owner", &format!("{fence}:{MARK}")));
    r.mark = fence;
    r.open("late", &push);
    assert!(
        !r.wait_output("push wait_with_output", push)
            .status
            .success()
    );
    r.assert_unmoved("fenced");

    let mark = r.mark_after(&r.mark, Some(r.land().await));
    r.ok(&mut r.landing(&mark));
    // The source may move now. Two restarts fence before they read main.
    let next = r.commit("writer", &[&r.head]);
    r.ok(r.push("writer", "owner", &format!("{next}:{TASK}")));
    let mut last = mark.clone();
    for _ in 0..2 {
        assert_eq!(r.probe(None).receiver, r.receiver);
        let fence = r.mark_after(&last, None);
        r.ok(r.push("lander", "owner", &format!("{fence}:{MARK}")));
        assert_eq!(r.at(MAIN), r.merge);
        last = fence;
    }
    assert!(!r.output(&mut r.landing(&mark)).status.success());
    assert_eq!(r.at(MARK), last);
}

fn ended_for(process: &OwnedFd, what: &str, stall: &Stall<'_>) {
    match poll_until(process.as_raw_fd(), None, Instant::now() + WAIT_LIMIT) {
        Wait::Ready => {}
        Wait::Exited | Wait::TimedOut => {
            let report = stall.timeout_report(what);
            stall.stop();
            panic!("{report}");
        }
    }
}

/// The holder ends with the push it serves. An unfinished push leaves no lock.
#[tokio::test]
async fn a_killed_push_lets_go_and_leaves_its_end_to_the_operator() {
    let forge = Forge::start().await;
    let mut r = Repo::new(&forge, "killed", false).await;
    let mark = r.mark_after(&r.mark, Some(r.land().await));
    r.kill_held_push(&mark, |_| {});
    let said = r.reports();
    let line = format!(
        "the push that lands pull request 1 at {} was killed",
        r.head
    );
    assert!(said.contains(&line) && said.contains("`renew "), "{said}");
    let event = reported(&forge.hub, "killed").await;
    assert_eq!(event["body"]["what"], "end_unknown");
    assert_eq!(event["env"]["about"]["pr"], 1);
    assert_eq!(event["env"]["about"]["head"], r.head);
    // Both refs are where they were. A backup put back looks the same.
    r.assert_unrecorded(&mark);
    // The operator is told what this case needs. To ask changes nothing.
    let said = r.ok_both(&mut r.receive("state"));
    assert!(said.contains("no ref shows its move"), "{said}");
    assert!(said.contains(&format!("{MAIN}: now {}", r.base)), "{said}");
    assert!(said.contains(&format!("`renew {}`", r.id)), "{said}");
    // Refs below a deleted one are not taken for it.
    let below = [format!("{MAIN}/a"), format!("{MAIN}/b")];
    let set = |args: &[&str]| {
        let git = &["-c", "core.hooksPath=/dev/null", "update-ref"][..];
        let args = [git, args].concat();
        let out = r.local("owner", &args);
        assert!(out.status.success(), "{args:?}: {}", text(&out));
    };
    set(&["-d", MAIN]);
    for name in &below {
        set(&[name, &r.head]);
    }
    let said = r.ok_both(&mut r.receive("state"));
    let gone = format!("{MAIN}: now nothing, last {}", r.base);
    assert!(said.contains(&gone), "{said}");
    for name in &below {
        set(&["-d", name]);
    }
    set(&[MAIN, &r.base]);
    r.assert_unrecorded(&mark);
    let next = r.commit("writer", &[&r.head]);
    r.ok(r.push("writer", "owner", &format!("{next}:refs/heads/other")));
    r.ok(r.receive("renew").args(["--reason", "no backup came back"]));
    let said = r.reports();
    assert!(said.contains("was renewed: no backup came back"), "{said}");
    r.receiver = r.probe(None).receiver;
    let mark = r.mark_after(&r.mark, Some(r.land().await));
    r.ok(&mut r.landing(&mark));
    r.assert_landed(&mark);
    r.ok(r.push("writer", "owner", &format!("{next}:{TASK}")));
    assert_eq!(r.at(TASK), next);
}

/// Another writer that has the forge's database until its input closes. It does
/// not wait for the lock: if anything else has it, the test fails here.
fn holds_database(forge: &Forge) -> Child {
    let mut cmd = Command::new("sqlite3");
    cmd.args(["-batch", "-bail", "-init", "/dev/null"])
        .arg(forge.path("forge.db"))
        .stdin(Stdio::piped());
    let mut writer = forge.spawn("holds_database", &mut cmd);
    let ask = writer.stdin.as_mut().unwrap();
    ask.write_all(b"BEGIN IMMEDIATE;\n.print held\n").unwrap();
    let pid = writer.id();
    let said = read_line_guarded(
        writer.stdout.as_mut().unwrap(),
        pid,
        "holds_database waiting for BEGIN IMMEDIATE",
        &forge.stall(),
    );
    assert_eq!(said, "held\n", "something else has the forge's database");
    writer
}

/// Time runs out only while Git can still abort both refs.
#[tokio::test]
async fn a_check_that_takes_too_long_moves_nothing() {
    let forge = Forge::start().await;
    let r = Repo::new(&forge, "slow", false).await;
    r.settings("check_limit = \"1s\"\ndatabase_wait = \"1h\"\n");
    let mark = r.mark_after(&r.mark, Some(r.land().await));
    // The forge's own writes for this push come before the lock.
    r.arm("before");
    let mut push = r.spawn("push", &mut r.landing(&mark));
    r.reached("before", &mut push);
    let writer = holds_database(&forge);
    r.open("before", &push);
    let out = r.wait_output("push wait_with_output", push);
    assert!(!out.status.success());
    r.assert_unmoved("slow");
    assert!(r.refusals().contains("took too long"), "{}", r.refusals());
    // `wait_with_output` closes its input first, and that ends the transaction.
    let out = r.wait_output("holds_database wait", writer);
    assert!(out.status.success());
    r.settings("");
    r.ok(&mut r.landing(&mark));
    r.assert_landed(&mark);
}

/// The time counts from the hook's start, also for its own two file locks.
#[tokio::test]
async fn a_check_that_waits_for_a_file_lock_moves_nothing() {
    let forge = Forge::start().await;
    let r = Repo::new(&forge, "queue", false).await;
    for name in ["receiver.lock".to_owned(), format!("{}.lock", r.id)] {
        r.settings("check_limit = \"1s\"\n");
        let mark = r.mark_after(&r.mark, Some(r.land().await));
        r.arm("before");
        let mut push = r.spawn("push", &mut r.landing(&mark));
        r.reached("before", &mut push);
        let other = std::fs::File::open(r.state().join(&name)).unwrap();
        other.lock().unwrap();
        // Changed settings need the first lock.
        r.settings("check_limit = \"1s\"\nschema = [305, 306]\n");
        r.open("before", &push);
        assert!(
            !r.wait_output("push wait_with_output", push)
                .status
                .success()
        );
        r.assert_unmoved(&name);
        assert!(r.refusals().contains("took too long"), "{}", r.refusals());
        std::fs::remove_file(r.state().join("refusals")).unwrap();
    }
    r.settings("");
    let mark = r.mark_after(&r.mark, Some(r.land().await));
    r.ok(&mut r.landing(&mark));
    r.assert_landed(&mark);
}

/// `systemctl restart` sends SIGTERM to every process of the forge at once. It
/// comes here when the hook has ended and Git has not written a ref yet.
#[tokio::test]
async fn a_restart_of_the_forge_keeps_both_locks_until_git_commits() {
    let forge = Forge::start().await;
    let r = Repo::new(&forge, "restart", false).await;
    let review = json!({"event": "APPROVED", "commit_id": r.head, "body": "good"});
    let path = "repos/owner/restart/pulls/1/reviews";
    forge.api("owner", "POST", path, review).await;
    // The forge has the commit before the locks, which stop its own writes.
    let next = r.commit("writer", &[&r.head]);
    r.ok(r.push("writer", "owner", &format!("{next}:refs/heads/spare")));
    let mark = r.mark_after(&r.mark, Some(r.land().await));
    r.arm("held");
    let mut push = r.spawn("push", &mut r.landing(&mark));
    let server = r.past_the_hook(&mut push);
    let holders = r.lockers(server.pid);
    for h in &holders {
        signal_handle(h, libc::SIGTERM);
        let status = std::fs::read_to_string(format!("/proc/{}/status", h.pid)).unwrap();
        let waiting = status.lines().find_map(|l| l.strip_prefix("ShdPnd:"));
        let waiting = u64::from_str_radix(waiting.unwrap().trim(), 16).unwrap();
        assert_ne!(waiting & 1 << (libc::SIGTERM - 1), 0, "{status}");
    }
    // Neither waits for its lock.
    let source = || {
        let mut git = Command::new("git");
        git.arg("--git-dir").arg(r.bare("owner"));
        git.args(["-c", "core.filesRefLockTimeout=0"]);
        git.args(["update-ref", TASK, &next, &r.head]);
        git
    };
    let dismiss = || {
        let mut db = Command::new("sqlite3");
        db.args(["-batch", "-init", "/dev/null"]);
        db.arg(forge.path("forge.db"));
        db.arg("UPDATE review SET dismissed = 1; SELECT changes();");
        db
    };
    let out = r.output(&mut source());
    assert!(!out.status.success(), "the source moved");
    assert!(text(&out).contains("task.lock"), "{}", text(&out));
    let out = r.output(&mut dismiss());
    assert!(!out.status.success(), "the review changed");
    assert!(text(&out).contains("locked"), "{}", text(&out));
    r.assert_unmoved("not committed yet");
    signal_handle(&server, libc::SIGCONT);
    let out = r.wait_output("push wait_with_output", push);
    assert!(out.status.success(), "{}", text(&out));
    r.assert_landed(&mark);
    // The forge's own work after the push may still write to the database.
    forge.end_server(libc::SIGTERM);
    r.ok(&mut source());
    assert_eq!(r.at(TASK), next);
    assert_eq!(r.ok(&mut dismiss()), "1");
    assert_eq!(r.reports(), "");
}

/// Git commits without asking again, so the loss can only be reported.
#[tokio::test]
async fn a_landing_that_lost_a_lock_is_reported() {
    let forge = Forge::start().await;
    for (n, name) in ["holder", "database", "source"].into_iter().enumerate() {
        let r = Repo::new(&forge, name, false).await;
        let mark = r.mark_after(&r.mark, Some(r.land().await));
        r.arm("held");
        let mut push = r.spawn("push", &mut r.landing(&mark));
        let server = r.past_the_hook(&mut push);
        let holders = r.lockers(server.pid);
        r.end_handle(&holders[n], libc::SIGKILL);
        r.assert_unmoved(name);
        signal_handle(&server, libc::SIGCONT);
        let out = r.wait_output("push wait_with_output", push);
        assert!(out.status.success(), "{name}: {}", text(&out));
        r.assert_landed(&mark);
        let said = r.reports();
        let line = format!(
            "pull request 1 landed at {}, but its locks were lost",
            r.head
        );
        assert!(said.contains(&line), "{name}: {said}");
        let event = reported(&forge.hub, name).await;
        assert_eq!(event["body"]["what"], "locks_lost", "{name}");
        assert_eq!(event["env"]["about"]["head"], r.head, "{name}");
        assert_eq!(r.waiting(), [] as [PathBuf; 0], "{name}");
        if name == "source" {
            // As the README says: a killed Git leaves its lock behind.
            assert!(r.bare("owner").join(format!("{TASK}.lock")).exists());
        }
    }
}

/// The locks were kept, and the record cannot be read when the push has ended.
#[tokio::test]
async fn an_end_that_cannot_be_recorded_is_reported() {
    let forge = Forge::start().await;
    let mut r = Repo::new(&forge, "unrecorded", false).await;
    let mark = r.mark_after(&r.mark, Some(r.land().await));
    r.arm("held");
    let mut push = r.spawn("push", &mut r.landing(&mark));
    let server = r.past_the_hook(&mut push);
    write(&r.state().join(format!("{}.refs", r.id)), "{", 0o600);
    signal_handle(&server, libc::SIGCONT);
    let out = r.wait_output("push wait_with_output", push);
    assert!(out.status.success(), "{}", text(&out));
    r.assert_landed(&mark);
    let event = reported(&forge.hub, "unrecorded").await;
    assert_eq!(event["body"]["what"], "end_unrecorded");
    let said = event["body"]["text"].as_str().unwrap();
    assert!(
        said.contains("the end of this push is not recorded"),
        "{said}"
    );
    assert!(r.reports().contains(said), "{}", r.reports());
    // A renewal is the way past it, though it cannot read the record either.
    let out = r.output(&mut r.fence(&r.mark_after(&mark, None)));
    assert!(!out.status.success());
    assert!(
        text(&out).contains(&format!("`renew {}`", r.id)),
        "{}",
        text(&out)
    );
    r.ok(&mut r.receive("renew"));
    r.receiver = r.probe(None).receiver;
    r.ok(&mut r.fence(&r.mark_after(&mark, None)));
}

/// The hub is away when a landing loses a lock, and at the next question. Once it
/// is back an ordinary push sends nothing, and a question sends the report once.
#[tokio::test]
async fn a_report_that_the_hub_did_not_take_is_sent_again() {
    let forge = Forge::start().await;
    let r = Repo::new(&forge, "again", false).await;
    let mut land = r.land().await;
    (land.by, land.evidence) = (By::Override, None);
    // Bound to the end of the test, so that nobody else gets the port, and not listening.
    let away = tokio::net::TcpSocket::new_v4().unwrap();
    away.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let away = (away.local_addr().unwrap(), away);
    let gone = format!("nats://{}", away.0);
    r.move_hub(forge.hub.url(), &gone);
    let mark = r.mark_after(&r.mark, Some(land));
    r.arm("held");
    let mut push = r.spawn("push", &mut r.landing(&mark));
    let server = r.past_the_hook(&mut push);
    let [holder, ..] = r.lockers(server.pid);
    r.end_handle(&holder, libc::SIGKILL);
    signal_handle(&server, libc::SIGCONT);
    let out = r.wait_output("push wait_with_output", push);
    assert!(out.status.success(), "{}", text(&out));
    r.assert_landed(&mark);
    let [file] = <[PathBuf; 1]>::try_from(r.waiting()).unwrap();
    let kept = std::fs::read_to_string(&file).unwrap();
    // Still away: the question is answered, and the report stays as it is.
    assert_eq!(r.probe(None).receiver, r.receiver);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), kept);
    assert!(r.reports().contains("did not take a report that waits"));

    r.move_hub(&gone, forge.hub.url());
    let next = r.commit("writer", &[&r.head]);
    r.ok(r.push("writer", "owner", &format!("{next}:{TASK}")));
    assert_eq!(r.waiting(), [file]);
    assert_eq!(reports_of(&forge.hub, "again").await, [] as [Value; 0]);
    for _ in 0..2 {
        assert_eq!(r.probe(None).receiver, r.receiver);
        assert_eq!(r.waiting(), [] as [PathBuf; 0]);
        let event = reported(&forge.hub, "again").await;
        let kept: Value = serde_json::from_str(&kept).unwrap();
        assert_eq!(event["env"]["id"], kept["id"]);
        assert_eq!(event["body"]["at"], kept["at"]);
        assert_eq!(event["body"]["what"], "locks_lost");
        assert_eq!(event["env"]["about"]["head"], r.head);
    }
}

/// With the README's hooks and nothing else, on a push that succeeds: Git and
/// the forge drop what such a hook prints. The holder is killed when it has been
/// asked and has not answered, by the `sqlite3` that it started.
#[tokio::test]
async fn a_report_arrives_with_the_documented_hooks() {
    let forge = Forge::start().await;
    let real = forge.ok(Command::new("sh").args(["-c", "command -v sqlite3"]));
    let kill = format!(
        "#!/bin/sh\nwhile IFS= read -r line; do\n\
         case $line in ROLLBACK*) kill -9 $PPID;; esac\n\
         printf '%s\\n' \"$line\"\ndone | {real} \"$@\"\n"
    );
    write(&forge.path("bin/sqlite3"), &kill, 0o755);
    let closed = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = closed.local_addr().unwrap().port();
    drop(closed);
    for hub in [true, false] {
        let r = Repo::new(&forge, if hub { "heard" } else { "alone" }, false).await;
        r.install_as_documented();
        // An override needs no hub, so it also lands without one.
        let mut land = r.land().await;
        (land.by, land.evidence) = (By::Override, None);
        if !hub {
            let file = r.state().join("receiver.toml");
            let text = std::fs::read_to_string(&file).unwrap();
            let gone = format!("nats://127.0.0.1:{port}");
            write(&file, &text.replace(forge.hub.url(), &gone), 0o600);
        }
        let mark = r.mark_after(&r.mark, Some(land));
        r.ok(&mut r.landing(&mark));
        r.assert_landed(&mark);
        let said = r.reports();
        let line = format!("pull request 1 landed at {}, but its locks", r.head);
        assert_eq!(said.matches(&line).count(), 1, "{said}");
        assert_eq!(said.contains("the hub did not take"), !hub, "{said}");
        let shown = r.ok_both(&mut r.show());
        assert!(shown.contains(&line), "{shown}");
        let events = forge.hub.admin().get_stream("EVT").await.unwrap();
        let sent = events
            .get_last_raw_message_by_subject("evt.receiver.report")
            .await
            .unwrap();
        let sent: Value = serde_json::from_slice(&sent.payload).unwrap();
        // The second landing could not send its own.
        assert_eq!(sent["env"]["about"]["repo"], "heard");
        assert_eq!(sent["env"]["about"]["pr"], 1);
        if hub {
            assert_eq!(sent["env"]["about"]["head"], r.head);
            assert!(sent["body"]["text"].as_str().unwrap().contains(&line));
        }
    }
}

/// A lock that cannot answer counts as lost, and the forge goes on without it.
#[tokio::test]
async fn a_lock_that_gives_no_answer_is_reported_and_released() {
    let forge = Forge::start().await;
    let r = Repo::new(&forge, "silent", false).await;
    r.settings("answer_wait = \"1s\"\n");
    let mark = r.mark_after(&r.mark, Some(r.land().await));
    r.arm("held");
    let mut push = r.spawn("push", &mut r.landing(&mark));
    let server = r.past_the_hook(&mut push);
    let [holder, database, _] = r.lockers(server.pid);
    signal_handle(&database, libc::SIGSTOP);
    signal_handle(&server, libc::SIGCONT);
    let out = r.wait_output("push wait_with_output", push);
    assert!(out.status.success(), "{}", text(&out));
    r.assert_landed(&mark);
    assert!(r.reports().contains("gave no answer"), "{}", r.reports());
    ended_for(&holder.pidfd, "holder exit", &r.stall());
    let next = r.commit("writer", &[&r.head]);
    r.ok(r.push("writer", "owner", &format!("{next}:{TASK}")));
}

/// The hook waits as long as the holder may take for both locks, by the figure
/// that the push was admitted with.
#[tokio::test]
async fn the_hook_and_the_holder_wait_by_the_same_figure() {
    let forge = Forge::start().await;
    for (name, later) in [("both", "1s"), ("holder", "1h")] {
        let r = Repo::new(&forge, name, false).await;
        r.settings("answer_wait = \"1s\"\n");
        let mark = r.mark_after(&r.mark, Some(r.land().await));
        r.arm("held");
        let mut push = r.spawn("push", &mut r.landing(&mark));
        let server = r.past_the_hook(&mut push);
        let [holder, database, source] = r.lockers(server.pid);
        r.settings(&format!("answer_wait = \"{later}\"\n"));
        let stopped = if name == "both" {
            vec![&database, &source]
        } else {
            vec![&holder]
        };
        for handle in &stopped {
            signal_handle(handle, libc::SIGSTOP);
        }
        // The forge's own work after the push needs the database again.
        r.arm("done");
        signal_handle(&server, libc::SIGCONT);
        r.reached("done", &mut push);
        r.assert_landed(&mark);
        let said = r.reports();
        assert!(said.contains("gave no answer"), "{said}");
        assert!(!said.contains("settings refused"), "{said}");
        let socket = r.state().join(format!("{}.sock", server.pid));
        if name == "both" {
            // The hook did not go before the holder was done with both.
            assert!(!socket.exists());
        } else {
            signal_handle(&holder, libc::SIGCONT);
        }
        ended_for(&holder.pidfd, "holder exit", &r.stall());
        assert!(!socket.exists() && !socket.with_extension("wait").exists());
        r.open("done", &push);
        let out = r.wait_output("push wait_with_output", push);
        assert!(out.status.success(), "{}", text(&out));
    }
}

/// The hook has no answer yet, so Git can still abort both refs.
#[tokio::test]
async fn a_holder_killed_before_its_answer_moves_nothing() {
    let forge = Forge::start().await;
    let r = Repo::new(&forge, "early", false).await;
    let mark = r.mark_after(&r.mark, Some(r.land().await));
    r.arm("before");
    let mut push = r.spawn("push", &mut r.landing(&mark));
    r.reached("before", &mut push);
    // The next `sqlite3` is the holder's.
    r.arm("database");
    r.open("before", &push);
    let [holder, wrapper] = r.stands_handles("database", &mut push);
    r.end_handle(&holder, libc::SIGKILL);
    assert!(
        !r.wait_output("push wait_with_output", push)
            .status
            .success()
    );
    r.open_watching("database", wrapper.pid);
    r.assert_unmoved("early");
    assert!(
        r.refusals().contains("ended with no answer"),
        "{}",
        r.refusals()
    );
    r.ok(&mut r.landing(&mark));
    r.assert_landed(&mark);
}

/// The forge moves a repository's directory before its own database write,
/// which waits for the receiver.
#[tokio::test]
async fn a_source_repository_renamed_under_its_lock_keeps_no_lock() {
    let forge = Forge::start().await;
    let r = Repo::new(&forge, "moved", true).await;
    let mark = r.mark_after(&r.mark, Some(r.land().await));
    r.arm("held");
    let mut push = r.spawn("push", &mut r.landing(&mark));
    r.reached("held", &mut push);
    let (old, new) = (r.bare("writer"), forge.path("repos/writer/other.git"));
    std::fs::rename(&old, &new).unwrap();
    let lock = |dir: &Path| dir.join(format!("{TASK}.lock")).exists();
    assert!(lock(&new));
    r.open("held", &push);
    let out = r.wait_output("push wait_with_output", push);
    assert!(out.status.success(), "{}", text(&out));
    r.assert_landed(&mark);
    assert!(!lock(&new));
}

/// The directory stays, so the identity does too. Its refs are old.
#[tokio::test]
async fn a_backup_put_back_in_place_is_refused_until_renewed() {
    let forge = Forge::start().await;
    let mut r = Repo::new(&forge, "restored", false).await;
    r.back_up();
    let landed = r.mark_after(&r.mark, Some(r.land().await));
    r.ok(&mut r.landing(&landed));
    r.assert_landed(&landed);
    r.restore();
    let fence = format!("{}:{MARK}", r.mark_after(&r.mark, None));
    let probe = format!("{}:refs/lander/probe/x", r.base);
    let main = format!("{}:{MAIN}", r.merge);
    for (who, refs) in [
        ("lander", vec![fence.as_str()]),
        ("lander", vec![main.as_str(), &format!("{landed}:{MARK}")]),
        ("lander", vec![probe.as_str()]),
    ] {
        let out = r.output(&mut r.push_many(who, "owner", &refs));
        assert!(!out.status.success());
        assert!(
            text(&out).contains("not where this receiver left it"),
            "{}",
            text(&out)
        );
        assert!(!text(&out).contains("hgl-receiver "));
        r.assert_unmoved("restored");
    }
    r.ok(&mut r.receive("renew"));
    let renewed = r.probe(None).receiver;
    assert_ne!(renewed, r.receiver);
    r.receiver = renewed;
    let out = r.output(r.push("lander", "owner", &fence));
    assert!(text(&out).contains("names another receiver"));
    let mark = r.mark_after(&r.mark, Some(r.land().await));
    r.ok(&mut r.landing(&mark));
    r.assert_landed(&mark);
}

/// The owner's push has passed the early check when a landing overtakes it. It
/// goes on while the landing holds main, or has moved it and not recorded that.
/// It is not atomic, as the forge's own merge is not: Git may then run its hooks
/// even though it has refused it main.
#[tokio::test]
async fn a_push_that_a_landing_overtakes_leaves_the_record_right() {
    let forge = Forge::start().await;
    for barrier in ["held", "after"] {
        let r = Repo::new(&forge, &format!("two-{barrier}"), false).await;
        let path = format!("repos/owner/{}/branch_protections/main", r.name);
        let rule = json!({"enable_push": true, "enable_push_whitelist": true,
            "push_whitelist_usernames": ["lander", "owner"]});
        forge.api("owner", "PATCH", &path, rule).await;
        let mark = r.mark_after(&r.mark, Some(r.land().await));

        r.arm("late");
        let own = r.commit("owner", &[&r.base]);
        let mut second = r.push_many("owner", "owner", &[&format!("{own}:{MAIN}")]);
        let mut second = r.spawn("second", second.arg("--no-atomic"));
        r.reached("late", &mut second);
        let mut late = r.gate("late", &second);

        r.arm(barrier);
        let mut landing = r.spawn("landing", &mut r.landing(&mark));
        r.reached(barrier, &mut landing);
        let mut landed = r.gate(barrier, &landing);
        late.write_all(b"\n").unwrap();
        drop(late);
        let out = r.wait_output(&format!("second wait_with_output ({barrier})"), second);
        assert!(!out.status.success(), "{barrier}: {}", text(&out));

        landed.write_all(b"\n").unwrap();
        drop(landed);
        let out = r.wait_output(&format!("landing wait_with_output ({barrier})"), landing);
        assert!(out.status.success(), "{barrier}: {}", text(&out));
        r.assert_landed(&mark);
        // Nothing is locked: a question is answered and a fence goes through.
        assert_eq!(r.probe(None).receiver, r.receiver, "{barrier}");
        r.ok(&mut r.fence(&r.mark_after(&mark, None)));
    }
}

/// The hook's answer cannot be taken back, so `renew` lets that push end first.
/// It comes here when the hook has ended and Git has not written a ref yet.
#[tokio::test]
async fn a_renewal_waits_for_an_accepted_push() {
    let forge = Forge::start().await;
    for lands in [true, false] {
        let mut r = Repo::new(&forge, if lands { "landing" } else { "fence" }, false).await;
        let land = r.land().await;
        let mark = r.mark_after(&r.mark, lands.then_some(land));
        let mut push = if lands {
            r.landing(&mark)
        } else {
            r.fence(&mark)
        };
        r.arm("held");
        let mut push = r.spawn("push", &mut push);
        let server = r.past_the_hook(&mut push);
        let old = std::fs::read(r.seed()).unwrap();
        let mut renew = r.spawn("renew", &mut r.receive("renew"));
        let mut err = renew.stderr.take().unwrap();
        let said = read_line_guarded(&mut err, renew.id(), "renew waiting for stderr", &r.stall());
        // Without a wait it has ended by now, and the old attempt still commits.
        let waits = said.contains(&format!("waiting for push {}", server.pid));
        let kept = std::fs::read(r.seed()).unwrap() == old;
        r.assert_unmoved("not committed yet");
        signal_handle(&server, libc::SIGCONT);
        let out = r.wait_output("push wait_with_output", push);
        assert!(waits && kept, "renewed under an accepted push: {said}");
        assert!(out.status.success(), "{}", text(&out));
        assert_eq!(r.at(MARK), mark);
        assert_eq!(r.at(MAIN), if lands { &*r.merge } else { &*r.base });
        assert!(r.wait_output("renew wait", renew).status.success());
        assert_ne!(std::fs::read(r.seed()).unwrap(), old);
        // Nothing that names the old identity commits from here on.
        let late = r.output(&mut r.fence(&r.mark_after(&mark, None)));
        assert!(text(&late).contains("names another receiver"));
        assert_eq!(r.at(MARK), mark);
        r.receiver = r.probe(None).receiver;
        r.ok(&mut r.fence(&r.mark_after(&mark, None)));
    }
}

/// The hook has checked the identity, and the holder has not taken its locks.
#[tokio::test]
async fn a_landing_renewed_before_its_locks_moves_nothing() {
    let forge = Forge::start().await;
    let r = Repo::new(&forge, "between", false).await;
    let mark = r.mark_after(&r.mark, Some(r.land().await));
    r.arm("before");
    let mut push = r.spawn("push", &mut r.landing(&mark));
    r.reached("before", &mut push);
    // The next `sqlite3` is the holder's.
    r.arm("database");
    r.open("before", &push);
    r.reached("database", &mut push);
    r.ok(&mut r.receive("renew"));
    r.open("database", &push);
    assert!(
        !r.wait_output("push wait_with_output", push)
            .status
            .success()
    );
    r.assert_unmoved("renewed");
    let said = r.refusals();
    assert!(said.contains("names another receiver"), "{said}");
}

/// A fence has no holder. Its hook comes to the record's lock while a renewal
/// has it, here played by the test.
#[tokio::test]
async fn a_fence_that_waits_for_a_renewal_moves_nothing() {
    let forge = Forge::start().await;
    let r = Repo::new(&forge, "turn", false).await;
    r.arm("before");
    let mut push = r.spawn("push", &mut r.fence(&r.mark_after(&r.mark, None)));
    r.reached("before", &mut push);
    let path = r.state().join(format!("{}.lock", r.id));
    let lock = std::fs::File::open(&path).unwrap();
    lock.lock().unwrap();
    let opened = opening(&path);
    r.open("before", &push);
    let seen = readable(&opened, push.id(), "inotify open record lock", &r.stall());
    assert!(seen, "{}", r.refusals());
    write(&r.seed(), &hgl_ai_kit::hub::new_id(), 0o600);
    drop(lock);
    assert!(
        !r.wait_output("push wait_with_output", push)
            .status
            .success()
    );
    r.assert_unmoved("renewed");
    let said = r.refusals();
    assert!(said.contains("names another receiver"), "{said}");
}

/// Can be read once a process has opened `path`.
fn opening(path: &Path) -> OwnedFd {
    let path = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
    // SAFETY: `path` ends in NUL. The new descriptor is ours alone.
    unsafe {
        let fd = libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK);
        assert!(fd >= 0);
        assert!(libc::inotify_add_watch(fd, path.as_ptr(), libc::IN_OPEN) >= 0);
        OwnedFd::from_raw_fd(fd)
    }
}

/// Both refs are committed, and the forge dies before its hook records that.
/// A backup from before the landing then looks like a push that never landed.
/// The holder may look before the backup is back, after it, or never.
#[tokio::test]
async fn a_backup_from_before_an_unrecorded_landing_is_refused() {
    let forge = Forge::start().await;
    for holder_looks in ["first", "last", "never"] {
        let mut r = Repo::new(&forge, holder_looks, false).await;
        r.back_up();
        let mark = r.mark_after(&r.mark, Some(r.land().await));
        r.arm("after");
        let mut push = r.spawn("push", &mut r.landing(&mark));
        let [server, hook] = r.stands_handles("after", &mut push);
        r.assert_landed(&mark);
        r.end_handle(&hook, libc::SIGKILL);
        let [holder, ..] = r.lockers(server.pid);
        match holder_looks {
            "last" => signal_handle(&holder, libc::SIGSTOP),
            "never" => r.end_handle(&holder, libc::SIGKILL),
            _ => {}
        }
        r.end_handle(&server, libc::SIGKILL);
        r.wait_output("push wait_with_output", push);
        r.disarm("after");
        if holder_looks == "last" {
            r.restore();
            signal_handle(&holder, libc::SIGCONT);
            ended_for(&holder.pidfd, "holder exit", &r.stall());
        } else {
            ended_for(&holder.pidfd, "holder exit", &r.stall());
            // Where the push put them the refs prove the landing.
            assert_eq!(r.probe(None).receiver, r.receiver);
            r.restore();
        }
        if holder_looks == "first" {
            let fence = r.mark_after(&r.mark, None);
            let out = r.output(&mut r.fence(&fence));
            assert!(text(&out).contains("not where this receiver left it"));
            r.assert_unmoved("restored");
        } else {
            r.assert_unrecorded(&mark);
        }
        r.ok(&mut r.receive("renew"));
        r.receiver = r.probe(None).receiver;
        let mark = r.mark_after(&r.mark, Some(r.land().await));
        r.ok(&mut r.landing(&mark));
        r.assert_landed(&mark);
    }
}

/// The branch in the settings is not the repository's own main branch, and no
/// push has moved it yet.
#[tokio::test]
async fn a_configured_branch_stays_guarded_without_the_settings() {
    let forge = Forge::start().await;
    let r = Repo::new(&forge, "target", false).await;
    let push = |name: &str| {
        let next = r.commit("owner", &[&r.base]);
        let spec = format!("{next}:refs/heads/{name}");
        r.output(r.push("lander", "owner", &spec))
    };
    r.settings("main = \"release\"\n");
    assert!(push("side").status.success());
    r.settings("main = \"not a branch\"\n");
    assert!(text(&push("release")).contains("only with its mark"));
    for name in ["receiver.toml", "receiver.good.toml"] {
        std::fs::remove_file(r.state().join(name)).unwrap();
    }
    assert!(text(&push("release")).contains("no last good settings"));
    assert!(push("other").status.success());
    // Nothing says which branch it is now.
    std::fs::remove_file(r.state().join("receiver.main")).unwrap();
    assert!(text(&push("third")).contains("no last good settings"));
    assert_eq!(r.at("refs/heads/release"), "");
}

#[tokio::test]
async fn unreadable_settings_stop_only_the_guarded_refs() {
    let forge = Forge::start().await;
    let r = Repo::new(&forge, "unread", false).await;
    let mark = r.mark_after(&r.mark, Some(r.land().await));
    for name in ["receiver.toml", "receiver.good.toml"] {
        std::fs::remove_file(r.state().join(name)).unwrap();
    }
    let next = r.commit("writer", &[&r.head]);
    r.ok(r.push("writer", "owner", &format!("{next}:{TASK}")));
    let main = format!("{}:{MAIN}", r.merge);
    for refs in [vec![main.clone()], vec![main, format!("{mark}:{MARK}")]] {
        let refs: Vec<&str> = refs.iter().map(String::as_str).collect();
        let out = r.output(&mut r.push_many("lander", "owner", &refs));
        assert!(!out.status.success());
        assert!(
            text(&out).contains("no last good settings"),
            "{}",
            text(&out)
        );
        r.assert_unmoved("unreadable");
    }
}

/// A full copy of the repository's files, state and marks is not the primary.
#[tokio::test]
async fn a_copy_of_the_primary_has_another_identity() {
    let forge = Forge::start().await;
    let r = Repo::new(&forge, "primary", false).await;
    let mark = r.mark_after(&r.mark, Some(r.land().await));
    let bare = r.bare("owner");
    let real = bare.with_extension("real");
    std::fs::rename(&bare, &real).unwrap();
    r.ok(Command::new("cp").arg("-a").arg(&real).arg(&bare));
    r.assert_unmoved("the copy has the same refs");
    assert_ne!(r.probe(None).receiver, r.receiver);
    let fence = r.mark_after(&r.mark, None);
    let refused = r.output(r.push("lander", "owner", &format!("{fence}:{MARK}")));
    assert!(text(&refused).contains("names another receiver"));
    assert!(!r.output(&mut r.landing(&mark)).status.success());
    r.assert_unmoved("the copy");
    std::fs::remove_dir_all(&bare).unwrap();
    std::fs::rename(&real, &bare).unwrap();
    assert_eq!(r.probe(None).receiver, r.receiver);
    r.ok(&mut r.landing(&mark));
    r.assert_landed(&mark);
    assert_ne!(r.at(MAIN), NONE);
}
