//! Whether a process runs in a tree: one whose working directory or an open file is below
//! the tree's directory. Each `Err` says why tree could not look, which never counts as none.
use std::path::Path;

pub(crate) type Found = std::result::Result<Option<u32>, String>;

/// A process that runs in the tree `dir`, never this one.
pub(crate) fn running_in(dir: &Path) -> Found {
    // Both listings name resolved paths.
    let root = dir.canonicalize().map_err(|e| e.to_string())?;
    imp::running_in(&root)
}

#[cfg(target_os = "linux")]
mod imp {
    use super::Found;
    use std::{
        io::{Error, ErrorKind, Result},
        path::Path,
    };

    /// The inode of the host's own PID namespace, which the kernel fixes
    /// (`PROC_PID_INIT_INO`).
    const HOST_PIDS: &str = "pid:[4026531836]";

    pub fn running_in(root: &Path) -> Found {
        // In a namespace of its own a command sees no process of the host.
        let own = std::fs::read_link("/proc/self/ns/pid").map_err(|e| format!("/proc: {e}"))?;
        if own.as_os_str() != HOST_PIDS {
            return Err("this command runs in a PID namespace of its own".into());
        }
        // SAFETY: geteuid has no preconditions.
        let account = unsafe { libc::geteuid() };
        scan(Path::new("/proc"), std::process::id(), account, root)
    }

    pub(super) fn scan(proc: &Path, own: u32, account: u32, root: &Path) -> Found {
        let (mut listed, mut closed) = (false, None);
        for entry in std::fs::read_dir(proc).map_err(|e| format!("/proc: {e}"))? {
            let entry = entry.map_err(|e| format!("/proc: {e}"))?;
            let name = entry.file_name();
            let Some(pid) = name.to_str().and_then(|n| n.parse::<u32>().ok()) else {
                continue;
            };
            if pid == own {
                listed = true;
                continue;
            }
            let failed = |e: Error| format!("process {pid}: {e}");
            match uses(&entry.path(), root).map_err(failed)? {
                Some(true) => return Ok(Some(pid)),
                Some(false) => {}
                // One further on may be seen in the tree, which says more.
                None if closed.is_some() => {}
                None => {
                    let worker = hidden_worker(proc, pid, account).map_err(failed)?;
                    closed = worker.map(|name| (pid, name));
                }
            }
        }
        if let Some((pid, name)) = closed {
            return Err(format!(
                "process {pid} ({name}) of this account does not show its files"
            ));
        }
        if !listed {
            return Err("/proc does not list this command".into());
        }
        Ok(None)
    }

    /// Whether the process is in the tree. `None` where it hides something, and what it shows
    /// is not in the tree.
    fn uses(process: &Path, root: &Path) -> Result<Option<bool>> {
        let mut shown = true;
        let mut below = |link: &Path| match std::fs::read_link(link) {
            Ok(path) => Ok(path.starts_with(root)),
            Err(e) if ended(&e) => Ok(false),
            Err(e) if e.kind() == ErrorKind::PermissionDenied => {
                shown = false;
                Ok(false)
            }
            Err(e) => Err(e),
        };
        if below(&process.join("cwd"))? {
            return Ok(Some(true));
        }
        match std::fs::read_dir(process.join("fd")) {
            Ok(files) => {
                for file in files {
                    match file {
                        Ok(file) if below(&file.path())? => return Ok(Some(true)),
                        Ok(_) => {}
                        Err(e) if ended(&e) => {}
                        Err(e) => return Err(e),
                    }
                }
            }
            Err(e) if ended(&e) => return Ok(Some(false)),
            Err(e) if e.kind() == ErrorKind::PermissionDenied => shown = false,
            Err(e) => return Err(e),
        }
        Ok(shown.then_some(false))
    }

    /// The name of a process that hides its files, if it may be a worker: one of this account.
    /// Two kinds that each login has are none: the helper of the account's service manager,
    /// and the SSH server's process of a session.
    fn hidden_worker(proc: &Path, pid: u32, account: u32) -> Result<Option<String>> {
        let Some(status) = Status::read(proc, pid)? else {
            return Ok(None);
        };
        if !status.accounts.contains(&account) {
            return Ok(None);
        }
        let group = std::fs::read_to_string(proc.join(format!("{pid}/cgroup")));
        // The manager keeps this scope for itself. What it starts has another.
        if group.is_ok_and(|group| group.lines().any(|line| line.ends_with("/init.scope"))) {
            return Ok(None);
        }
        if let Some(parent) = Status::read(proc, status.parent)?
            && parent.name.starts_with("sshd")
            && parent.accounts.iter().all(|id| *id == 0)
        {
            return Ok(None);
        }
        Ok(Some(status.name))
    }

    /// What every account can read of a process.
    struct Status {
        name: String,
        parent: u32,
        /// Real, effective, saved and of the file system.
        accounts: Vec<u32>,
    }

    impl Status {
        /// `None` of a process that ended.
        fn read(proc: &Path, pid: u32) -> Result<Option<Self>> {
            let bytes = match std::fs::read(proc.join(format!("{pid}/status"))) {
                Ok(bytes) => bytes,
                Err(e) if ended(&e) => return Ok(None),
                Err(e) => return Err(e),
            };
            let text = String::from_utf8_lossy(&bytes);
            let field = |name: &str| {
                let mut lines = text.lines();
                lines.find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))
            };
            let read = || {
                let ids = field("Uid")?.split_whitespace().map(|id| id.parse().ok());
                Some(Self {
                    name: field("Name")?.trim().to_owned(),
                    parent: field("PPid")?.trim().parse().ok()?,
                    accounts: ids.collect::<Option<_>>()?,
                })
            };
            read()
                .map(Some)
                .ok_or_else(|| Error::other("its status cannot be read"))
        }
    }

    /// The process ended, or closed the file, since it was listed.
    fn ended(e: &Error) -> bool {
        e.kind() == ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH)
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use super::{Found, Listing, whole};
    use std::{
        path::Path,
        process::{Command, Stdio},
    };

    pub fn running_in(root: &Path) -> Found {
        // SAFETY: geteuid has no preconditions.
        let account = unsafe { libc::geteuid() };
        let start = |program: &str| {
            let mut lsof = Command::new(program);
            if account != 0 {
                // Of others it can read no files, which would leave each listing unproved.
                lsof.args(["-u", &account.to_string()]);
            }
            lsof.args(["-n", "-P", "+w", "-R", "-F", "pRfn"])
                // The proof that the listing shows who is in the tree: lsof itself.
                .current_dir(root)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
        };
        let child = start("/usr/sbin/lsof")
            .or_else(|_| start("lsof"))
            .map_err(|e| format!("lsof: {e}"))?;
        let lsof = child.id();
        let out = child.wait_with_output().map_err(|e| format!("lsof: {e}"))?;
        let own = std::process::id();
        let found = Listing { root, own, lsof }.read(&String::from_utf8_lossy(&out.stdout));
        whole(
            found,
            out.status.success(),
            &String::from_utf8_lossy(&out.stderr),
        )
    }
}

/// A listing proves that nobody is in the tree only if lsof had nothing to report. Who it
/// shows in the tree is there in any case.
#[cfg(any(test, not(target_os = "linux")))]
fn whole(found: Found, success: bool, diagnostics: &str) -> Found {
    match (found, diagnostics.trim().lines().next()) {
        (Ok(None), Some(first)) => Err(format!("lsof: {first}")),
        (Ok(None), None) if !success => Err("lsof failed".into()),
        (found, _) => found,
    }
}

/// What `lsof -F pRfn` printed, run in `root` itself.
#[cfg(any(test, not(target_os = "linux")))]
struct Listing<'a> {
    root: &'a Path,
    own: u32,
    lsof: u32,
}

#[cfg(any(test, not(target_os = "linux")))]
impl Listing<'_> {
    fn read(&self, text: &str) -> Found {
        let (mut pid, mut parent, mut file) = (0u32, 0u32, "");
        let (mut proved, mut found, mut unread) = (false, None, None);
        for line in text.lines() {
            let Some(kind) = line.chars().next() else {
                continue;
            };
            let value = &line[kind.len_utf8()..];
            match kind {
                'p' => {
                    pid = value
                        .parse()
                        .map_err(|_| "lsof: a process without a number")?;
                    (parent, file) = (0, "");
                }
                'R' => parent = value.parse().unwrap_or(0),
                'f' => {
                    file = value;
                    // Lsof could not read the process's files.
                    if matches!(file, "err" | "NOFD") {
                        unread = Some(pid);
                    }
                }
                // The working directory and open files, not a mapped program.
                'n' if (file == "cwd" || file.starts_with(|c: char| c.is_ascii_digit()))
                    && Path::new(value).starts_with(self.root) =>
                {
                    if pid == self.lsof {
                        proved = true;
                    } else if pid != self.own && parent != self.lsof {
                        // Lsof has a child that looks for it.
                        found = found.or(Some(pid));
                    }
                }
                'n' if value.ends_with("denied)") => unread = Some(pid),
                _ => {}
            }
        }
        if let (None, Some(pid)) = (found, unread) {
            return Err(format!("lsof could not read the files of process {pid}"));
        }
        if found.is_none() && !proved {
            return Err("lsof does not list itself in the tree".into());
        }
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Found {
        let root = Path::new("/work/demo#12");
        let (own, lsof) = (7, 8);
        Listing { root, own, lsof }.read(text)
    }
    const OWN: &str = "p7\nR1\nfcwd\nn/work/demo#12\np8\nR7\nfcwd\nn/work/demo#12\n\
                       p9\nR8\nfcwd\nn/work/demo#12\n";

    #[test]
    fn a_listing_names_who_is_in_the_tree() {
        assert_eq!(read(OWN), Ok(None));
        for (file, name, runs) in [
            ("cwd", "/work/demo#12/src", true),
            ("3", "/work/demo#12/build/log", true),
            ("cwd", "/work/demo#12-test/src", false),
            ("txt", "/work/demo#12/build/tool", false),
            ("cwd", "/", false),
        ] {
            let text = format!("{OWN}p20\nR1\nf{file}\nn{name}\n");
            assert_eq!(read(&text), Ok(runs.then_some(20)), "{file} {name}");
        }
    }

    #[test]
    fn a_listing_that_does_not_show_its_own_process_proves_nothing() {
        assert!(read("").is_err());
        assert!(read("p20\nR1\nfcwd\nn/\n").is_err());
        assert!(read("px\n").is_err());
    }

    #[test]
    fn a_listing_with_a_gap_proves_nothing() {
        for gap in ["fNOFD\n", "ferr\n", "fcwd\nn/x (stat: Permission denied)\n"] {
            let text = format!("{OWN}p20\nR1\n{gap}");
            assert!(read(&text).is_err(), "{gap}");
            // Another one is in the tree all the same.
            let text = format!("{text}p21\nR1\nfcwd\nn/work/demo#12\n");
            assert_eq!(read(&text), Ok(Some(21)), "{gap}");
        }
        assert_eq!(whole(Ok(None), true, ""), Ok(None));
        assert!(whole(Ok(None), false, "").is_err());
        assert!(whole(Ok(None), true, "lsof: WARNING: no\n").is_err());
        assert_eq!(whole(Ok(Some(21)), false, "lsof: no"), Ok(Some(21)));
    }

    /// A `/proc` of files, in which this command is process 7 of account 5.
    #[cfg(target_os = "linux")]
    struct Processes(tempfile::TempDir);

    #[cfg(target_os = "linux")]
    impl Processes {
        fn new() -> Self {
            let all = Self(tempfile::tempdir().unwrap());
            all.add(7, "tree", 1, 5, "/work/demo#12");
            all
        }
        fn add(&self, pid: u32, name: &str, parent: u32, account: u32, cwd: &str) {
            let dir = self.0.path().join(pid.to_string());
            std::fs::create_dir_all(dir.join("fd")).unwrap();
            std::os::unix::fs::symlink(cwd, dir.join("cwd")).unwrap();
            let ids = format!("{account}\t{account}\t{account}\t{account}");
            let status = format!("Name:\t{name}\nPPid:\t{parent}\nUid:\t{ids}\n");
            std::fs::write(dir.join("status"), status).unwrap();
        }
        fn hide(&self, pid: u32, hidden: bool) {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = if hidden { 0 } else { 0o700 };
            let mode = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(self.0.path().join(format!("{pid}/fd")), mode).unwrap();
        }
        fn scan(&self) -> Found {
            imp::scan(self.0.path(), 7, 5, Path::new("/work/demo#12"))
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_worker_that_hides_its_files_leaves_the_tree_unproved() {
        let all = Processes::new();
        all.add(20, "agent", 1, 5, "/");
        assert_eq!(all.scan(), Ok(None));
        all.hide(20, true);
        let why = all.scan().unwrap_err();
        assert!(why.contains("process 20 (agent)"), "{why}");
        // Who is seen in the tree goes first, in whatever order they are listed.
        all.add(21, "sh", 1, 5, "/work/demo#12/src");
        all.add(19, "sh", 1, 5, "/");
        assert_eq!(all.scan(), Ok(Some(21)));
        all.hide(20, false);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_hidden_process_that_is_no_worker_is_passed_over() {
        let all = Processes::new();
        all.add(20, "other", 1, 6, "/");
        all.add(30, "sshd", 1, 0, "/");
        all.add(31, "sshd", 30, 5, "/");
        all.add(40, "(sd-pam)", 1, 5, "/");
        let group = "0::/user.slice/user@5.service/init.scope\n";
        std::fs::write(all.0.path().join("40/cgroup"), group).unwrap();
        // The name alone proves nothing.
        all.add(50, "sshd", 1, 5, "/");
        for pid in [20, 31, 40] {
            all.hide(pid, true);
        }
        assert_eq!(all.scan(), Ok(None));
        all.hide(50, true);
        assert!(all.scan().unwrap_err().contains("process 50"));
        for pid in [20, 31, 40, 50] {
            all.hide(pid, false);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_open_file_counts_and_a_listing_without_this_command_does_not() {
        let all = Processes::new();
        all.add(20, "cat", 1, 6, "/");
        let file = all.0.path().join("20/fd/3");
        std::os::unix::fs::symlink("/work/demo#12/build/log", file).unwrap();
        assert_eq!(all.scan(), Ok(Some(20)));
        std::fs::remove_dir_all(all.0.path().join("20")).unwrap();
        std::fs::remove_dir_all(all.0.path().join("7")).unwrap();
        assert!(all.scan().is_err());
    }
}
