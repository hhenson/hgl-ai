//! One kernel-inherited Seatbelt profile per builder step. Parent links,
//! process groups, sessions and environment variables can all disappear.
//! Query a pair of metadata decisions instead. No file is ever created.
//! A normal builder-step profile denies both names, an unconfined process
//! allows both. Only this step allows the first and denies the second.
use super::{Process, get};
use std::ffi::{CStr, CString};
use std::io;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[link(name = "sandbox")]
unsafe extern "C" {
    fn sandbox_check(
        pid: libc::pid_t,
        op: *const libc::c_char,
        kind: libc::c_int,
        ...
    ) -> libc::c_int;
}

pub struct StepTree {
    marker: CString,
    // An integration test running inside a seat cannot nest Seatbelt.
    // Substitute just the membership decision for a known worker.
    #[cfg(all(test, feature = "integration-tests"))]
    fixture: Option<(u32, u64)>,
}

#[derive(Default)]
pub(crate) struct Sample {
    pub members: Vec<Process>,
    pub rss: u64,
    pub complete: bool,
    zombies: std::collections::BTreeSet<u32>,
}

impl StepTree {
    pub fn new(nonce: &str) -> io::Result<Self> {
        if !crate::container::valid_nonce(nonce) {
            return Err(io::Error::other("invalid step nonce"));
        }
        Ok(Self {
            marker: CString::new(format!("/.hgl-ai-step-{nonce}"))?,
            #[cfg(all(test, feature = "integration-tests"))]
            fixture: None,
        })
    }

    pub fn marker(&self) -> &str {
        self.marker.to_str().unwrap()
    }

    /// An empty observation after KILL is required too. The caller still
    /// holds both the leader and the pool permit for this entire loop.
    pub(crate) fn drain(&self, leader: u32, grace: Duration) {
        let start = Instant::now();
        let mut zombies = Default::default();
        loop {
            let sample = self.sample(leader);
            // A newly observed zombie might have forked between enumeration
            // and lookup. Require a fresh enumeration after its exit.
            if sample.complete && sample.members.is_empty() && sample.zombies.is_subset(&zombies) {
                return;
            }
            sample.signal(if start.elapsed() < grace {
                libc::SIGTERM
            } else {
                libc::SIGKILL
            });
            zombies = sample.zombies;
            std::thread::sleep(crate::POLL);
        }
    }

    fn contains(&self, pid: u32) -> io::Result<bool> {
        let allows = |path: &CStr| {
            // SAFETY: F_PATH | NO_REPORT takes a single live NUL-terminated string.
            match unsafe {
                sandbox_check(
                    pid as i32,
                    c"file-read-metadata".as_ptr(),
                    0x40000001,
                    path.as_ptr(),
                )
            } {
                0 => Ok(true),
                1 => Ok(false),
                _ => Err(io::Error::last_os_error()),
            }
        };
        Ok(allows(&self.marker)? && !allows(c"/.hgl-ai-step-control")?)
    }

    fn member(&self, pid: u32) -> io::Result<Option<(Process, u64)>> {
        #[cfg(all(test, feature = "integration-tests"))]
        if self.fixture.is_some_and(|(worker, _)| worker != pid) {
            return Ok(None);
        }
        let p = Process::open(pid)?;
        let matched = self.contains(pid)?;
        #[cfg(all(test, feature = "integration-tests"))]
        let matched = match self.fixture {
            Some((_, token)) => p.start_token()? == token,
            None => matched,
        };
        if !matched {
            p.handle.still(pid)?;
            return Ok(None);
        }
        let info = get(pid)
            .filter(|p| !p.zombie)
            .ok_or_else(|| io::Error::other("step process has no resident sample"))?;
        // Bind membership, RSS and any later signal to the same generation.
        p.handle.still(pid)?;
        Ok(Some((p, info.rss)))
    }

    pub(crate) fn sample(&self, leader: u32) -> Sample {
        let Ok(pids) = user_pids() else {
            return Sample::default();
        };
        let mut sample = Sample {
            complete: true,
            ..Sample::default()
        };
        for pid in pids {
            if pid == leader {
                continue;
            }
            match self.member(pid) {
                Ok(Some((p, rss))) => {
                    sample.members.push(p);
                    sample.rss = sample.rss.saturating_add(rss);
                }
                Ok(None) => (),
                // A vanished parent could have forked after the snapshot. Never
                // decide the tree is empty on an incomplete sweep.
                Err(_) if get(pid).is_some_and(|p| p.zombie) => {
                    sample.zombies.insert(pid);
                }
                Err(_) => sample.complete = false,
            }
        }
        sample
    }
}

fn probe_profile(tree: &StepTree) -> String {
    format!(
        r##"(version 1)(allow default)
        (deny file-read-metadata (regex #"^/[.]hgl-ai-step-"#))
        (allow file-read-metadata (literal "{}"))"##,
        tree.marker()
    )
}

impl Sample {
    pub(crate) fn signal(&self, signal: i32) {
        for p in &self.members {
            let _ = p.signal(signal);
        }
    }
}

/// Only this service account's processes. A short, truncated or failed
/// enumeration is not evidence of an empty tree.
fn user_pids() -> io::Result<Vec<u32>> {
    const PROC_UID_ONLY: u32 = 4;
    let mut pids = vec![0u32; 1024];
    loop {
        let bytes = std::mem::size_of_val(&pids[..]) as i32;
        // SAFETY: libproc writes at most bytes bytes into this pid buffer.
        let n = unsafe {
            libc::proc_listpids(
                PROC_UID_ONLY,
                libc::geteuid(),
                pids.as_mut_ptr().cast(),
                bytes,
            )
        };
        if n <= 0 || n % 4 != 0 || n > bytes {
            return Err(io::Error::other("cannot list builder processes"));
        }
        if n < bytes {
            pids.truncate(n as usize / 4);
            if !pids.contains(&std::process::id()) {
                return Err(io::Error::other("process list omits the builder"));
            }
            return Ok(pids);
        }
        if pids.len() >= 1 << 20 {
            return Err(io::Error::other("truncated builder process list"));
        }
        pids.resize(pids.len() * 2, 0);
    }
}

/// Run as the builder account at startup and in doctor. Both probes are
/// alive throughout the check. EOF releases either one even on an error.
pub fn probe() -> io::Result<()> {
    use std::io::{Read as _, Write as _};
    struct Probe(std::process::Child);
    impl Drop for Probe {
        fn drop(&mut self) {
            let _ = self.0.wait();
        }
    }
    let start = || -> io::Result<_> {
        let mut nonce = [0u8; 16];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut nonce)?;
        let tree = StepTree::new(&format!("{:032x}", u128::from_ne_bytes(nonce)))?;
        let profile = probe_profile(&tree);
        let mut child = Probe(
            Command::new("/usr/bin/sandbox-exec")
                .args([
                    "-p",
                    &profile,
                    "/bin/sh",
                    "-c",
                    "exec 3<&0; /bin/cat <&3 & wait $!",
                ])
                .env_clear()
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()?,
        );
        child.0.stdin.as_mut().unwrap().write_all(b"x")?;
        let mut echo = [0];
        child.0.stdout.as_mut().unwrap().read_exact(&mut echo)?;
        if echo != *b"x" {
            return Err(io::Error::other("step probe did not echo its input"));
        }
        Ok((tree, child))
    };
    let a = start()?;
    let b = start()?;
    for (tree, child) in [&a, &b] {
        let sample = tree.sample(0);
        let leader = child.0.id();
        if !sample.complete
            || sample.members.len() != 2
            || !sample.members.iter().any(|p| p.pid() == leader)
        {
            return Err(io::Error::other("cannot distinguish builder step trees"));
        }
        for p in sample.members {
            let info = get(p.pid()).filter(|i| i.rss > 0 && (i.pid == leader || i.ppid == leader));
            if info.is_none() {
                return Err(io::Error::other("cannot measure a builder step worker"));
            }
            p.signal(0)?;
        }
    }
    Ok(())
}

#[cfg(all(test, feature = "integration-tests"))]
mod integration {
    use super::*;
    use crate::{CapChild, CapCommand, CapSpec, Method};
    use std::io::BufRead as _;

    // The intermediate parent exits before the leader announces readiness.
    // The orphan ignores TERM and blocks on the same pipe as the leader.
    // An unconfined builder account exercises real profile membership.
    fn start(cap: u64) -> (CapChild, u32) {
        let mut nonce = [0u8; 16];
        std::io::Read::read_exact(
            &mut std::fs::File::open("/dev/urandom").unwrap(),
            &mut nonce,
        )
        .unwrap();
        let mut tree = StepTree::new(&format!("{:032x}", u128::from_ne_bytes(nonce))).unwrap();
        // SAFETY: null operation checks sandbox membership for this process.
        let confined = unsafe { sandbox_check(libc::getpid(), std::ptr::null(), 0) };
        let mut cmd = match confined {
            0 => {
                let mut cmd = Command::new("/usr/bin/sandbox-exec");
                cmd.args(["-p", &probe_profile(&tree), "/bin/sh"]);
                cmd
            }
            1 => Command::new("/bin/sh"),
            _ => panic!("cannot check Seatbelt membership"),
        };
        cmd.args([
            "-c",
            r#"exec 3<&0
            ( /usr/bin/env -i /bin/sh -c 'trap "" TERM; echo $$; read line; exit 0' <&3 & )
            echo ready
            read line
            exit 0"#,
        ]);
        let spec = CapSpec::new(cap)
            .with_address_limit(false)
            .with_kill_after(Duration::ZERO);
        let mut child = CapCommand::new(spec, &cmd)
            .method(Method::Rlimit)
            .container_session()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = std::io::BufReader::new(child.take_stdout().unwrap()).lines();
        let mut ready = [
            lines.next().unwrap().unwrap(),
            lines.next().unwrap().unwrap(),
        ];
        ready.sort();
        assert_eq!(ready[1], "ready");
        let pid = ready[0].parse().unwrap();
        assert_ne!(get(pid).unwrap().ppid, child.id());
        if confined == 1 {
            tree.fixture = Some((pid, Process::open(pid).unwrap().start_token().unwrap()));
        }
        let snapshot = tree.sample(child.id());
        assert_eq!(snapshot.members.len(), 1);
        assert_eq!(snapshot.members[0].pid(), pid);
        assert!(snapshot.rss > 0);
        child.track_step(tree);
        (child, pid)
    }

    #[test]
    fn the_over_limit_tree_alone_dies_and_its_peer_passes() {
        let (mut peer, worker) = start(1 << 30);
        let release = peer.take_stdin().unwrap();
        let (large, victim) = start(1);
        let outcome = large.wait().unwrap();
        assert!(outcome.memory_limit && outcome.peak_bytes.unwrap() > 1);
        assert_eq!(outcome.oom_kills, 2);
        assert!(get(victim).is_none_or(|p| p.zombie));
        assert!(get(worker).is_some_and(|p| !p.zombie));
        drop(release);
        let outcome = peer.wait().unwrap();
        assert_eq!(outcome.status, 0);
        assert!(!outcome.memory_limit);
    }

    #[test]
    fn a_sibling_stop_drains_the_worker_before_returning() {
        let (busy, worker) = start(1 << 30);
        let (failed, _) = start(1);
        assert!(failed.wait().unwrap().memory_limit);
        busy.stopper().stop();
        let outcome = busy.wait().unwrap();
        assert!(outcome.stopped && !outcome.memory_limit);
        assert!(get(worker).is_none_or(|p| p.zombie));
    }
}
