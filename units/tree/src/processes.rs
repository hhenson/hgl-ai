//! Whether a process runs in a tree: one whose working directory or an open file is below
//! the tree's directory. Each `Err` says why tree could not look, which never counts as none.
use std::path::Path;

type Found = std::result::Result<Option<u32>, String>;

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
        io::{Error, ErrorKind},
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
        let me = std::process::id();
        let (mut listed, mut closed) = (false, 0);
        for entry in std::fs::read_dir("/proc").map_err(|e| format!("/proc: {e}"))? {
            let entry = entry.map_err(|e| format!("/proc: {e}"))?;
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<u32>().ok())
            else {
                continue;
            };
            if pid == me {
                listed = true;
                continue;
            }
            match uses(&entry.path(), root) {
                Ok(true) => return Ok(Some(pid)),
                Ok(false) => {}
                Err(e) if e.kind() == ErrorKind::PermissionDenied => closed += 1,
                Err(e) => return Err(format!("process {pid}: {e}")),
            }
        }
        if !listed {
            return Err("/proc does not list this command".into());
        }
        // Those of other accounts, and such as an agent that holds keys. Every host has some.
        tracing::debug!("{closed} processes do not show their files to this account");
        Ok(None)
    }

    fn uses(process: &Path, root: &Path) -> std::io::Result<bool> {
        let below = |link: &Path| match std::fs::read_link(link) {
            Ok(path) => Ok(path.starts_with(root)),
            Err(e) if ended(&e) => Ok(false),
            Err(e) => Err(e),
        };
        if below(&process.join("cwd"))? {
            return Ok(true);
        }
        let files = match std::fs::read_dir(process.join("fd")) {
            Ok(files) => files,
            Err(e) if ended(&e) => return Ok(false),
            Err(e) => return Err(e),
        };
        for file in files {
            match file {
                Ok(file) if below(&file.path())? => return Ok(true),
                Ok(_) => {}
                Err(e) if ended(&e) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(false)
    }

    /// The process ended, or closed the file, since it was listed.
    fn ended(e: &Error) -> bool {
        e.kind() == ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH)
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use super::{Found, Listing};
    use std::{
        path::Path,
        process::{Command, Stdio},
    };

    pub fn running_in(root: &Path) -> Found {
        let start = |program: &str| {
            Command::new(program)
                .args(["-n", "-P", "-w", "-R", "-F", "pRfn"])
                // The proof that the listing shows who is in the tree: lsof itself.
                .current_dir(root)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
        };
        let child = start("/usr/sbin/lsof")
            .or_else(|_| start("lsof"))
            .map_err(|e| format!("lsof: {e}"))?;
        let lsof = child.id();
        let out = child.wait_with_output().map_err(|e| format!("lsof: {e}"))?;
        // It exits 1 also where it could not read one of many files.
        if !matches!(out.status.code(), Some(0 | 1)) {
            return Err(format!("lsof: {}", out.status));
        }
        let own = std::process::id();
        Listing { root, own, lsof }.read(&String::from_utf8_lossy(&out.stdout))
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
        let (mut proved, mut found) = (false, None);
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
                'f' => file = value,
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
                _ => {}
            }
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
}
