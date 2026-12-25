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
        path::{Path, PathBuf},
    };

    /// How a process's files are looked up. A test can deny one.
    pub(super) struct Lookup {
        pub link: fn(&Path) -> Result<PathBuf>,
        pub files: fn(&Path) -> Result<Vec<PathBuf>>,
    }

    pub(super) const KERNEL: Lookup = Lookup { link, files };

    fn link(path: &Path) -> Result<PathBuf> {
        std::fs::read_link(path)
    }

    /// The entries of a process's `fd`, but for those closed meanwhile.
    fn files(dir: &Path) -> Result<Vec<PathBuf>> {
        let mut found = Vec::new();
        for file in std::fs::read_dir(dir)? {
            match file {
                Ok(file) => found.push(file.path()),
                Err(e) if ended(&e) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(found)
    }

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
        let own = std::process::id();
        scan(&KERNEL, Path::new("/proc"), own, account, root)
    }

    pub(super) fn scan(lookup: &Lookup, proc: &Path, own: u32, account: u32, root: &Path) -> Found {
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
            match uses(lookup, &entry.path(), root).map_err(failed)? {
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
    fn uses(lookup: &Lookup, process: &Path, root: &Path) -> Result<Option<bool>> {
        let mut shown = true;
        let mut below = |link: &Path| match (lookup.link)(link) {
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
        match (lookup.files)(&process.join("fd")) {
            Ok(files) => {
                for file in files {
                    if below(&file)? {
                        return Ok(Some(true));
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
    /// Two that each login has are none, each known by itself and by the parent that it alone
    /// has: the helper of the account's service manager, and the SSH server's of a session.
    fn hidden_worker(proc: &Path, pid: u32, account: u32) -> Result<Option<String>> {
        let Some(status) = Status::read(proc, pid)? else {
            return Ok(None);
        };
        if !status.accounts.contains(&account) {
            return Ok(None);
        }
        let Some(parent) = Status::read(proc, status.parent)? else {
            return Ok(Some(status.name));
        };
        let known = match status.name.as_str() {
            "(sd-pam)" => {
                // The manager keeps this scope for itself. What it starts has another.
                let own = format!("/user@{account}.service/init.scope");
                let group = std::fs::read_to_string(proc.join(format!("{pid}/cgroup")));
                parent.name == "systemd"
                    && group.is_ok_and(|group| group.lines().any(|line| line.ends_with(&own)))
            }
            // Only the server itself starts one of its name. A session's command has its own.
            "sshd" | "sshd-session" => {
                parent.name == status.name && parent.accounts.iter().all(|id| *id == 0)
            }
            _ => false,
        };
        Ok((!known).then_some(status.name))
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
    use super::{Found, Listing, Seen};
    use std::{
        path::Path,
        process::{Command, Output, Stdio},
    };

    pub fn running_in(root: &Path) -> Found {
        // SAFETY: geteuid has no preconditions.
        let account = unsafe { libc::geteuid() };
        let (seen, out) = list(root, None)?;
        if account != 0 {
            // Lsof shows some of other accounts' files and cannot read the rest, so only a
            // second list, of this account alone, can be without a gap.
            if !matches!(out.status.code(), Some(0 | 1)) {
                return Err(format!("lsof: {}", out.status));
            }
            if let Some(pid) = seen.visible()? {
                return Ok(Some(pid));
            }
            return judge(list(root, Some(account))?);
        }
        judge((seen, out))
    }

    fn judge((seen, out): (Seen, Output)) -> Found {
        let diagnostics = String::from_utf8_lossy(&out.stderr);
        seen.whole(out.status.success(), &diagnostics)
    }

    fn list(root: &Path, account: Option<u32>) -> Result<(Seen, Output), String> {
        let start = |program: &str| {
            let mut lsof = Command::new(program);
            if let Some(account) = account {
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
        let seen = Listing { root, own, lsof }.read(&String::from_utf8_lossy(&out.stdout))?;
        Ok((seen, out))
    }
}

/// What a listing shows of the tree.
#[cfg(any(test, not(target_os = "linux")))]
#[derive(Debug, PartialEq)]
struct Seen {
    /// One that is in the tree.
    found: Option<u32>,
    /// One whose files lsof could not read.
    unread: Option<u32>,
    /// Whether it shows lsof itself in the tree.
    proved: bool,
}

#[cfg(any(test, not(target_os = "linux")))]
impl Seen {
    /// Who is seen in the tree, where a gap is no matter.
    fn visible(&self) -> Found {
        if self.found.is_none() && !self.proved {
            return Err("lsof does not list itself in the tree".into());
        }
        Ok(self.found)
    }

    /// A listing proves that nobody is in the tree only without a gap, and if lsof had
    /// nothing to report. Who it shows in the tree is there in any case.
    fn whole(&self, success: bool, diagnostics: &str) -> Found {
        if self.visible()?.is_some() {
            return Ok(self.found);
        }
        if let Some(pid) = self.unread {
            return Err(format!("lsof could not read the files of process {pid}"));
        }
        if let Some(first) = diagnostics.trim().lines().next() {
            return Err(format!("lsof: {first}"));
        }
        if !success {
            return Err("lsof failed".into());
        }
        Ok(None)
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
    fn read(&self, text: &str) -> Result<Seen, String> {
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
        Ok(Seen {
            found,
            unread,
            proved,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Found {
        let root = Path::new("/work/demo#12");
        let (own, lsof) = (7, 8);
        Listing { root, own, lsof }.read(text)?.whole(true, "")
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
        let seen = |found, unread| Seen {
            found,
            unread,
            proved: true,
        };
        assert_eq!(seen(None, None).whole(true, ""), Ok(None));
        assert!(seen(None, None).whole(false, "").is_err());
        let warning = "lsof: WARNING: no\n";
        assert!(seen(None, None).whole(true, warning).is_err());
        assert_eq!(seen(Some(21), None).whole(false, warning), Ok(Some(21)));
        // The list of every account has gaps, and still names who it shows.
        assert_eq!(seen(None, Some(20)).visible(), Ok(None));
        assert_eq!(seen(Some(21), Some(20)).visible(), Ok(Some(21)));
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
        fn open(&self, pid: u32, file: &str) {
            let link = self.0.path().join(format!("{pid}/fd/3"));
            std::os::unix::fs::symlink(file, link).unwrap();
        }
        /// Deny the lookup of `what`, `cwd` or `fd`, as the kernel does.
        fn hide(&self, pid: u32, what: &str) {
            let mark = self.0.path().join(format!("{pid}/{what}.denied"));
            std::fs::write(mark, "").unwrap();
        }
        fn group(&self, pid: u32, group: &str) {
            let path = self.0.path().join(format!("{pid}/cgroup"));
            std::fs::write(path, format!("0::{group}\n")).unwrap();
        }
        fn scan(&self) -> Found {
            fn denied(path: &Path) -> std::io::Result<()> {
                if path.with_extension("denied").exists() {
                    return Err(std::io::ErrorKind::PermissionDenied.into());
                }
                Ok(())
            }
            let lookup = imp::Lookup {
                link: |path| denied(path).and_then(|()| (imp::KERNEL.link)(path)),
                files: |path| denied(path).and_then(|()| (imp::KERNEL.files)(path)),
            };
            let root = Path::new("/work/demo#12");
            imp::scan(&lookup, self.0.path(), 7, 5, root)
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_worker_that_hides_its_files_leaves_the_tree_unproved() {
        for what in ["cwd", "fd"] {
            let all = Processes::new();
            all.add(20, "agent", 1, 5, "/");
            assert_eq!(all.scan(), Ok(None));
            all.hide(20, what);
            let why = all.scan().unwrap_err();
            assert!(why.contains("process 20 (agent)"), "{why}");
            // Who is seen in the tree goes first, in whatever order they are listed.
            all.add(21, "sh", 1, 5, "/work/demo#12/src");
            all.add(19, "sh", 1, 5, "/");
            assert_eq!(all.scan(), Ok(Some(21)));
        }
        // What it does show counts.
        let all = Processes::new();
        all.add(20, "agent", 1, 5, "/");
        all.open(20, "/work/demo#12/build/log");
        all.hide(20, "cwd");
        assert_eq!(all.scan(), Ok(Some(20)));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_hidden_process_that_is_no_worker_is_passed_over() {
        const MANAGER: &str = "/user.slice/user@5.service/init.scope";
        let all = Processes::new();
        all.add(20, "other", 1, 6, "/");
        all.add(30, "sshd", 1, 0, "/");
        all.add(31, "sshd", 30, 5, "/");
        all.add(39, "systemd", 1, 5, "/");
        all.add(40, "(sd-pam)", 39, 5, "/");
        all.group(40, MANAGER);
        for pid in [20, 31, 40] {
            all.hide(pid, "fd");
        }
        assert_eq!(all.scan(), Ok(None));

        // Neither the name, the parent nor the group alone tells that it is no worker.
        for (name, parent, group) in [
            ("worker", 30, "/"),
            ("sshd", 39, "/"),
            ("worker", 39, MANAGER),
            ("(sd-pam)", 39, "/app.slice/init.scope"),
            ("(sd-pam)", 30, MANAGER),
        ] {
            let all = Processes::new();
            all.add(30, "sshd", 1, 0, "/");
            all.add(39, "systemd", 1, 5, "/");
            all.add(50, name, parent, 5, "/");
            all.group(50, group);
            all.hide(50, "fd");
            let why = all.scan().unwrap_err();
            assert!(why.contains("process 50"), "{name} {parent} {group}: {why}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_open_file_counts_and_a_listing_without_this_command_does_not() {
        let all = Processes::new();
        all.add(20, "cat", 1, 6, "/");
        all.open(20, "/work/demo#12/build/log");
        assert_eq!(all.scan(), Ok(Some(20)));
        std::fs::remove_dir_all(all.0.path().join("20")).unwrap();
        std::fs::remove_dir_all(all.0.path().join("7")).unwrap();
        assert!(all.scan().is_err());
    }
}
