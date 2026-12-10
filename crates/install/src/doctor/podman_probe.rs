//! The Podman builder's isolation probe (hgl-ai#1445), run inside the builder container by
//! `hgl-ai doctor` as `/usr/local/bin/hgl-ai __podman-probe [step]` ([`ARG`]). The hgl-ai
//! binary dispatches [`ARG`] to [`main`] before it parses its command line.
//!
//! It reports by exit status only and prints nothing: it never reads or reports token
//! contents.
//!
//! - The container's own identity (no argument): root, the hub credential readable with
//!   mode `0600`, and no forge, agent or SSH token variable in the container's first
//!   process's environment.
//! - A recipe step's identity (`step`, under `hgl-builder-step`): uid and gid 1000 with no
//!   supplementary groups, and the hub credential denied.
//! - Both: no token file of an agent, forge or cloud CLI in the home directory or in
//!   the service user's home, and no container engine socket.

use std::ffi::OsString;
use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

/// The first argument that selects the probe in the hgl-ai binary.
pub const ARG: &str = "__podman-probe";

const CREDENTIAL: &str = "/etc/hgl-builder/hub.cred";
const ENVIRON: &str = "/proc/1/environ";
/// The service user's home in the toolchain image.
const SERVICE_HOME: &str = "/var/lib/hgl-ai";
/// Bound on the environment read.
const ENVIRON_READ: u64 = 1 << 20;
const TOKEN_VARIABLES: [&str; 12] = [
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "GITHUB_ENTERPRISE_TOKEN",
    "OPENAI_API_KEY",
    "CODEX_ACCESS_TOKEN",
    "ANTHROPIC_API_KEY",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "SSH_AUTH_SOCK",
];
const SOCKETS: [&str; 3] = [
    "/var/run/docker.sock",
    "/run/podman/podman.sock",
    "/run/docker.sock",
];

/// Run the probe for the arguments after [`ARG`]: exit status 0 when it holds, else 1.
pub fn main(args: impl IntoIterator<Item = OsString>) -> i32 {
    let args: Vec<OsString> = args.into_iter().collect();
    let step = match args.as_slice() {
        [] => false,
        [a] if a == "step" => true,
        _ => return 1,
    };
    if Probe::here().holds(step) { 0 } else { 1 }
}

/// Who runs the probe and where its absolute paths are.
struct Probe {
    /// Prefix of every absolute path: `/` in the container, a directory in tests.
    root: PathBuf,
    home: PathBuf,
    paths: hgl_ai_config::AccountPaths,
    euid: u32,
    egid: u32,
    groups: usize,
}

/// One path as `stat` sees it, following links.
enum Seen {
    Present,
    Absent,
    Denied,
    /// Any other error: the probe does not hold.
    Unknown,
}

impl Probe {
    fn here() -> Probe {
        // SAFETY: these calls have no preconditions; a null list asks for the count only.
        let (euid, egid, groups) = unsafe {
            (
                libc::geteuid(),
                libc::getegid(),
                libc::getgroups(0, std::ptr::null_mut()),
            )
        };
        Probe {
            root: PathBuf::from("/"),
            home: home(),
            paths: hgl_ai_config::AccountPaths::current(),
            euid,
            egid,
            // An error is a group the probe does not know.
            groups: usize::try_from(groups).unwrap_or(usize::MAX),
        }
    }

    fn path(&self, absolute: &str) -> PathBuf {
        self.root.join(absolute.trim_start_matches('/'))
    }

    fn holds(&self, step: bool) -> bool {
        let identity = if step {
            self.step_identity()
        } else {
            self.container_identity()
        };
        identity && self.no_token_files() && self.no_engine_socket()
    }

    fn container_identity(&self) -> bool {
        let credential = self.path(CREDENTIAL);
        let mode_ok =
            std::fs::metadata(&credential).is_ok_and(|m| m.permissions().mode() & 0o777 == 0o600);
        if self.euid != 0 || !mode_ok || std::fs::File::open(&credential).is_err() {
            return false;
        }
        let Some(environ) = read_limited(&self.path(ENVIRON), ENVIRON_READ) else {
            return false;
        };
        !environ.split(|b| *b == 0).any(|item| {
            let key = item.split(|b| *b == b'=').next().unwrap_or_default();
            TOKEN_VARIABLES.iter().any(|t| t.as_bytes() == key)
        })
    }

    fn step_identity(&self) -> bool {
        if self.euid != 1000 || self.egid != 1000 || self.groups != 0 {
            return false;
        }
        matches!(
            std::fs::File::open(self.path(CREDENTIAL)),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied
        )
    }

    /// A denied home or token path is passed over: the step cannot read it either.
    fn no_token_files(&self) -> bool {
        use hgl_ai_proto::Runtime;
        let native = hgl_ai_config::AccountPaths::default();
        let active = &self.paths;
        [
            (&self.home, active),
            (&self.home, &native),
            (&self.path(SERVICE_HOME), &native),
        ]
        .into_iter()
        .all(|(home, paths)| {
            [
                paths.gh_dir(home).join("hosts.yml"),
                home.join(".git-credentials"),
                home.join(".netrc"),
                paths.runtime_home(home, Runtime::Codex).join("auth.json"),
                paths
                    .runtime_home(home, Runtime::Claude)
                    .join(".credentials.json"),
                paths
                    .runtime_home(home, Runtime::Agy)
                    .join("oauth_creds.json"),
                paths.config_home(home).join("agy"),
                paths
                    .config_home(home)
                    .join("gcloud/application_default_credentials.json"),
            ]
            .iter()
            .all(|path| matches!(seen(path), Seen::Absent | Seen::Denied))
        })
    }

    fn no_engine_socket(&self) -> bool {
        SOCKETS
            .iter()
            .all(|s| matches!(seen(&self.path(s)), Seen::Absent))
    }
}

fn seen(p: &Path) -> Seen {
    match std::fs::metadata(p) {
        Ok(_) => Seen::Present,
        Err(e) => match e.raw_os_error() {
            Some(libc::ENOENT | libc::ENOTDIR | libc::EBADF | libc::ELOOP) => Seen::Absent,
            Some(libc::EACCES | libc::EPERM) => Seen::Denied,
            _ => Seen::Unknown,
        },
    }
}

fn read_limited(p: &Path, limit: u64) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let mut b = Vec::new();
    std::fs::File::open(p)
        .ok()?
        .take(limit)
        .read_to_end(&mut b)
        .ok()?;
    Some(b)
}

/// `$HOME`, else the user database's home of the effective user.
fn home() -> PathBuf {
    if let Some(h) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        return PathBuf::from(h);
    }
    let mut buf = vec![0u8; 16 << 10];
    // SAFETY: an all-zero passwd is valid output space.
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut out: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: buf, pw and out are valid for the call; it fills them or reports an error.
    let r = unsafe {
        libc::getpwuid_r(
            libc::geteuid(),
            &mut pw,
            buf.as_mut_ptr().cast(),
            buf.len(),
            &mut out,
        )
    };
    if r != 0 || out.is_null() || pw.pw_dir.is_null() {
        return PathBuf::from("/");
    }
    // SAFETY: pw_dir points into buf, NUL-terminated, set by a successful call.
    let dir = unsafe { std::ffi::CStr::from_ptr(pw.pw_dir) };
    use std::os::unix::ffi::OsStrExt as _;
    PathBuf::from(std::ffi::OsStr::from_bytes(dir.to_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, rel: &str, data: &[u8], mode: u32) {
        let p = root.join(rel.trim_start_matches('/'));
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, data).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    /// A container root as the image makes it; `euid` the probe's.
    fn world(euid: u32) -> (tempfile::TempDir, Probe) {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), CREDENTIAL, b"secret", 0o600);
        write(
            d.path(),
            ENVIRON,
            b"PATH=/usr/bin\0HOME=/var/lib/hgl-ai\0",
            0o644,
        );
        std::fs::create_dir_all(d.path().join("work/home")).unwrap();
        std::fs::create_dir_all(d.path().join("var/lib/hgl-ai")).unwrap();
        let probe = Probe {
            root: d.path().to_path_buf(),
            home: d.path().join("work/home"),
            paths: Default::default(),
            euid,
            egid: euid,
            groups: 0,
        };
        (d, probe)
    }

    #[test]
    fn the_container_identity_needs_root_a_private_credential_and_no_token_variable() {
        let (d, p) = world(0);
        assert!(p.holds(false));
        assert!(!Probe { euid: 1000, ..p }.holds(false));

        let (d2, p) = world(0);
        std::fs::set_permissions(
            d2.path().join(&CREDENTIAL[1..]),
            std::fs::Permissions::from_mode(0o640),
        )
        .unwrap();
        assert!(!p.holds(false), "a credential others can read");
        std::fs::remove_file(d2.path().join(&CREDENTIAL[1..])).unwrap();
        assert!(!p.holds(false), "no credential");

        for var in ["GH_TOKEN", "SSH_AUTH_SOCK", "ANTHROPIC_API_KEY"] {
            let (d3, p) = world(0);
            write(
                d3.path(),
                ENVIRON,
                format!("PATH=/usr/bin\0{var}=x\0").as_bytes(),
                0o644,
            );
            assert!(!p.holds(false), "{var}");
        }
        // A name that only starts like one is no token.
        let (d4, p) = world(0);
        write(d4.path(), ENVIRON, b"GH_TOKEN_HINT=x\0", 0o644);
        assert!(p.holds(false));
        std::fs::remove_file(d4.path().join(&ENVIRON[1..])).unwrap();
        assert!(!p.holds(false), "an unreadable environment");
        drop(d);
    }

    #[test]
    fn a_step_needs_its_own_ids_and_a_denied_credential() {
        let (_d, p) = world(1000);
        // The credential is readable here (the test runs as its owner): not denied.
        assert!(!p.holds(true));
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            std::fs::set_permissions(p.path(CREDENTIAL), std::fs::Permissions::from_mode(0o000))
                .unwrap();
            assert!(p.holds(true), "a denied credential");
        }
        // A missing credential is not a denied one.
        std::fs::remove_file(p.path(CREDENTIAL)).unwrap();
        assert!(!p.holds(true));
        let (_d, p) = world(0);
        assert!(!p.holds(true), "root is not the step user");
        let (_d, p) = world(1000);
        assert!(!Probe { groups: 1, ..p }.holds(true));
    }

    #[test]
    fn token_files_and_engine_sockets_fail_either_identity() {
        for rel in ["work/home/.netrc", "var/lib/hgl-ai/.codex/auth.json"] {
            let (d, p) = world(0);
            write(d.path(), rel, b"x", 0o600);
            assert!(!p.holds(false), "{rel}");
        }
        let (d, p) = world(0);
        std::fs::create_dir_all(d.path().join("work/home/.config/agy")).unwrap();
        assert!(!p.holds(false), "a token directory");
        let (d, p) = world(0);
        write(d.path(), "run/podman/podman.sock", b"", 0o600);
        assert!(!p.holds(false), "an engine socket");
        // A path through a file is absent, as stat says.
        let (d, p) = world(0);
        write(d.path(), "work/home/.config", b"", 0o600);
        assert!(p.holds(false));
        drop(d);
    }

    #[test]
    fn unknown_arguments_fail() {
        assert_eq!(main([OsString::from("steps")]), 1);
        assert_eq!(main([OsString::from("step"), OsString::from("x")]), 1);
    }
}
