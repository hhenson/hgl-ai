//! The environment of every dependency fetch child (hgl-ai#559, #611): one builder for
//! the fetch and the fetch probe's canaries, so the probe runs the tools as the fetch
//! does. Nothing of the builder's environment reaches a child but `PATH`, the locale
//! and the developer directory.
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Homebrew's CA bundle, else the system's: fetch-base.sb grants both read only.
const CA_BUNDLES: [&str; 2] = [
    "/opt/homebrew/etc/ca-certificates/cert.pem",
    "/private/etc/ssl/cert.pem",
];

/// `SSL_CERT_FILE` and `NODE_EXTRA_CA_CERTS` for every fetch child: a bundle the
/// profile grants, not OpenSSL's own default, a versioned path (`openssl@4/cert.pem`)
/// that is a link outside the grants; npm failed with `UNABLE_TO_GET_ISSUER_CERT_LOCALLY`
/// on mac192 (hgl-ai#611).
pub fn ca_bundle() -> &'static Path {
    CA_BUNDLES
        .iter()
        .map(Path::new)
        .find(|p| p.is_file())
        .unwrap_or(Path::new(CA_BUNDLES[1]))
}

/// Every fetch child's variables but its fetcher's: its run directory's `home/` and
/// scratch, no OpenSSL configuration and [`ca_bundle`], for OpenSSL's default store and
/// node's, whichever store node uses. OpenSSL's own configuration is a versioned path
/// under `/opt/homebrew/etc` the profile denies, and node exits when it cannot read it
/// (hgl-ai#611); host configuration does not steer the fetch.
pub fn base(run: &Path) -> Vec<(&'static str, OsString)> {
    vec![
        ("HOME", run.join("home").into_os_string()),
        ("TMPDIR", run.as_os_str().to_owned()),
        ("OPENSSL_CONF", "/dev/null".into()),
        ("SSL_CERT_FILE", ca_bundle().as_os_str().to_owned()),
        ("NODE_EXTRA_CA_CERTS", ca_bundle().as_os_str().to_owned()),
    ]
}

/// `node -e` script: node under [`base`] has the CA bundle `NODE_EXTRA_CA_CERTS` names
/// (node only warns when it cannot load one: hgl-ai#611). Where node lists its extra
/// certificates (`tls.getCACertificates`), at least one. Elsewhere (hgl-ai#617), the
/// bundle as node reads it: every BEGIN line closed by its END line in the file itself
/// (node loads nothing from an unterminated block), each complete block a parsed
/// certificate, and at least one of them a CA. A node with neither API fails: the
/// check never passes unchecked.
pub const NODE_CA_CHECK: &str = "const t=require('tls'),c=require('crypto');\
if(typeof t.getCACertificates==='function'){if(t.getCACertificates('extra').length===0)process.exit(3)}\
else{const f=require('fs').readFileSync(process.env.NODE_EXTRA_CA_CERTS,'latin1'),\
b=f.match(/-----BEGIN CERTIFICATE-----[^-]*-----END CERTIFICATE-----/g)||[],\
n=(f.match(/-----BEGIN CERTIFICATE-----/g)||[]).length;\
if(b.length===0||b.length!==n)process.exit(3);\
if(!b.map(s=>new c.X509Certificate(s)).some(x=>x.ca))process.exit(3)}";

/// What a fetch child's Cargo runs, resolved once by the supervisor.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rust {
    /// The rustup home, canonical: the path the fetch profile grants.
    pub rustup_home: Option<PathBuf>,
    /// The default toolchain, where `cargo` is a rustup proxy. Inside the profile the
    /// proxy cannot read a fallback settings file under `/opt/homebrew/etc` (Homebrew's
    /// wrapper names one), ignores it, and finds no default (hgl-ai#611).
    pub toolchain: Option<String>,
}

/// Cargo's variables in a fetch child.
pub fn cargo(cargo_home: &Path, rust: &Rust) -> Vec<(&'static str, OsString)> {
    let mut vars = vec![("CARGO_HOME", cargo_home.as_os_str().to_owned())];
    if let Some(h) = &rust.rustup_home {
        vars.push(("RUSTUP_HOME", h.as_os_str().to_owned()));
    }
    if let Some(t) = &rust.toolchain {
        vars.push(("RUSTUP_TOOLCHAIN", t.into()));
    }
    vars
}

/// npm's variables in a fetch child (hgl-ai#559 A5), `cache` its cache: no user
/// configuration, the supervisor's empty `globalconfig`, no scripts.
pub fn npm(cache: &Path, globalconfig: &Path) -> Vec<(&'static str, OsString)> {
    vec![
        ("npm_config_cache", cache.as_os_str().to_owned()),
        ("npm_config_userconfig", "/dev/null".into()),
        (
            "npm_config_globalconfig",
            globalconfig.as_os_str().to_owned(),
        ),
        ("npm_config_ignore_scripts", "true".into()),
        ("npm_config_audit", "false".into()),
        ("npm_config_fund", "false".into()),
        ("npm_config_update_notifier", "false".into()),
        ("COREPACK_ENABLE_STRICT", "0".into()),
    ]
}

/// npm's arguments in a fetch child, before `--offline` where the run is offline.
pub const NPM_CI: [&str; 4] = ["ci", "--ignore-scripts", "--no-audit", "--no-fund"];

/// `/usr/bin/env -i NAME=VALUE ... PROGRAM` in `cwd`: nothing of the builder's
/// environment reaches the child but `PATH`, the locale and the developer directory,
/// each unless `vars` names it.
pub fn command(program: &Path, cwd: &Path, vars: &[(&str, OsString)]) -> Command {
    let mut cmd = Command::new("/usr/bin/env");
    cmd.arg("-i");
    for name in ["PATH", "LANG", "LC_ALL", "DEVELOPER_DIR"] {
        if vars.iter().any(|(n, _)| *n == name) {
            continue;
        }
        if let Some(v) = std::env::var_os(name) {
            let mut pair = OsString::from(format!("{name}="));
            pair.push(v);
            cmd.arg(pair);
        }
    }
    for (name, v) in vars {
        let mut pair = OsString::from(format!("{name}="));
        pair.push(v);
        cmd.arg(pair);
    }
    cmd.arg(program).current_dir(cwd);
    cmd
}

/// The first `name` on `path` that is a file, as the builder finds its fetchers.
pub fn find_on_path(path: &OsStr, name: &str) -> Option<PathBuf> {
    std::env::split_paths(path)
        .filter(|d| d.is_absolute())
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

/// The rustup home: `RUSTUP_HOME`, else `home/.rustup`, canonical. The fetch and step
/// profiles grant it, and the fetch passes it, as this one path.
pub fn rustup_home(home: &Path) -> Option<PathBuf> {
    let rustup = std::env::var_os("RUSTUP_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".rustup"));
    rustup.canonicalize().ok().filter(|p| p.is_dir())
}

/// Whether `cargo` is `rustup`'s proxy: both resolve to one executable, through links
/// (rustup's hard links or symlinks) and wrapper scripts (Homebrew's `exec ".../cargo"`
/// beside its `rustup`, into `libexec/bin/cargo -> rustup`). A cargo that is its own
/// executable is not, even beside rustup (hgl-ai#617: a standalone Cargo).
pub fn is_rustup_proxy(cargo: &Path, rustup: &Path) -> bool {
    match (executable_identity(cargo), executable_identity(rustup)) {
        (Some(c), Some(r)) => c == r,
        _ => false,
    }
}

/// The `rustup` on `path` that `cargo` is the proxy of, if `cargo` is a rustup proxy.
pub fn rustup_proxy(cargo: &Path, path: &OsStr) -> Option<PathBuf> {
    find_on_path(path, "rustup").filter(|r| is_rustup_proxy(cargo, r))
}

/// The device and inode of what `path` runs: links resolved, then a wrapper script's
/// one `exec` target followed, four levels at most.
fn executable_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let mut path = path.canonicalize().ok()?;
    for _ in 0..4 {
        // A regular file only: opening a FIFO would block.
        let m = std::fs::metadata(&path).ok().filter(|m| m.is_file())?;
        match wrapper_target(&path) {
            Some(next) => path = next.canonicalize().ok()?,
            None => return Some((m.dev(), m.ino())),
        }
    }
    None
}

/// A wrapper script's target, where the script only forwards to it, as Homebrew's do: a
/// `#!` text file of at most 4 KiB whose one command is
/// `[NAME=VALUE ...] exec "ABSOLUTE" "$@"`, other lines blank or comments. Anything
/// else (a binary, a launcher such as `exec "/usr/bin/env" cargo "$@"` that picks its
/// tool by argument, any other script) is its own executable (hgl-ai#617).
fn wrapper_target(path: &Path) -> Option<PathBuf> {
    use std::io::Read as _;
    let mut head = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(4097)
        .read_to_end(&mut head)
        .ok()?;
    if head.len() > 4096 || !head.starts_with(b"#!") {
        return None;
    }
    let text = std::str::from_utf8(&head).ok()?;
    let mut commands = text
        .lines()
        .skip(1)
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'));
    let line = commands.next()?;
    if commands.next().is_some() {
        return None;
    }
    let (assignments, rest) = line.split_once("exec \"")?;
    let (target, args) = rest.split_once('"')?;
    let forwards = args.trim() == "\"$@\""
        && assignments.split_whitespace().all(|a| {
            a.split_once('=').is_some_and(|(name, _)| {
                name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                    && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            })
        });
    Some(PathBuf::from(target)).filter(|p| forwards && p.is_absolute())
}

/// The toolchain name `rustup show active-toolchain` prints first: a bounded run of
/// name characters, else none.
pub fn parse_active_toolchain(out: &[u8]) -> Option<String> {
    let first = std::str::from_utf8(out).ok()?.split_whitespace().next()?;
    let ok = first.len() <= 128
        && first
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b));
    ok.then(|| first.to_string())
}

/// How long the builder's planning lets [`resolve_rust`] run rustup.
pub const RESOLVE_LIMIT: Duration = Duration::from_secs(30);

/// Why [`resolve_rust`] stopped planning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveError {
    /// `rustup show active-toolchain` did not finish within its limit, or had none
    /// left to start in.
    TimedOut,
    /// Anything else, named.
    Other(String),
}

impl std::fmt::Display for ResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TimedOut => f.write_str("rustup show active-toolchain timed out"),
            Self::Other(e) => f.write_str(e),
        }
    }
}

/// What a fetch child's Cargo runs (see [`Rust`]), resolved outside any profile from
/// `neutral`, a directory with no toolchain file. `rustup_home` is [`rustup_home`]'s,
/// `path` the builder's `PATH`. rustup runs at most `limit`, and not at all when it is
/// zero (hgl-ai#617).
/// An error where `cargo` is a rustup proxy without a home or a default toolchain:
/// the build stops at planning, naming it, not inside the fetch.
pub fn resolve_rust(
    home: &Path,
    rustup_home: Option<PathBuf>,
    cargo: &Path,
    path: &OsStr,
    neutral: &Path,
    limit: Duration,
) -> Result<Rust, ResolveError> {
    let Some(rustup) = rustup_proxy(cargo, path) else {
        return Ok(Rust {
            rustup_home,
            toolchain: None,
        });
    };
    let Some(rh) = &rustup_home else {
        return Err(ResolveError::Other(
            "cargo is a rustup proxy, and no rustup home resolves (RUSTUP_HOME, else ~/.rustup)"
                .into(),
        ));
    };
    if limit.is_zero() {
        return Err(ResolveError::TimedOut);
    }
    let mut cmd = command(
        &rustup,
        neutral,
        &[
            ("HOME", home.as_os_str().to_owned()),
            ("RUSTUP_HOME", rh.as_os_str().to_owned()),
            ("RUSTUP_AUTO_INSTALL", "0".into()),
        ],
    );
    cmd.args(["show", "active-toolchain"])
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    let (outcome, stdout) = bounded_output(&mut cmd, limit)
        .map_err(|e| ResolveError::Other(format!("rustup show active-toolchain: {e}")))?;
    let toolchain = match outcome {
        Outcome::TimedOut => return Err(ResolveError::TimedOut),
        Outcome::Failed => None,
        Outcome::Passed => parse_active_toolchain(&stdout),
    }
    .ok_or_else(|| {
        ResolveError::Other(format!(
            "cargo is a rustup proxy, and rustup has no default toolchain (RUSTUP_HOME {})",
            rh.display()
        ))
    })?;
    Ok(Rust {
        rustup_home,
        toolchain: Some(toolchain),
    })
}

/// How a bounded child ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Passed,
    Failed,
    TimedOut,
}

/// Wait for `child` at most `limit`; a child still running then is killed.
pub(crate) fn wait_bounded(
    child: &mut std::process::Child,
    limit: Duration,
) -> io::Result<Outcome> {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(if status.success() {
                Outcome::Passed
            } else {
                Outcome::Failed
            });
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(Outcome::TimedOut);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Run `cmd` at most `limit`, with its stdout (at most 1 MiB).
pub(crate) fn bounded_output(cmd: &mut Command, limit: Duration) -> io::Result<(Outcome, Vec<u8>)> {
    use std::io::Read as _;
    let mut child = cmd.stdout(Stdio::piped()).spawn()?;
    let stdout = child.stdout.take();
    let reader = std::thread::spawn(move || {
        let mut out = Vec::new();
        if let Some(s) = stdout {
            let _ = s.take(1 << 20).read_to_end(&mut out);
        }
        out
    });
    let outcome = wait_bounded(&mut child, limit)?;
    Ok((outcome, reader.join().unwrap_or_default()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_active_toolchain_is_a_bounded_name() {
        for (out, want) in [
            (
                &b"stable-aarch64-apple-darwin (default)\n"[..],
                Some("stable-aarch64-apple-darwin"),
            ),
            (
                b"1.98.1-x86_64-unknown-linux-gnu\n",
                Some("1.98.1-x86_64-unknown-linux-gnu"),
            ),
            (b"", None),
            (b"stable;rm -rf / (default)", None),
            (b"/abs/path/toolchain (default)", None),
            (b"\xff\xfe", None),
        ] {
            assert_eq!(parse_active_toolchain(out).as_deref(), want, "{out:?}");
        }
        assert!(parse_active_toolchain("a".repeat(129).as_bytes()).is_none());
    }

    /// Homebrew: `bin/cargo` and `bin/rustup` link to Cellar wrapper scripts, which exec
    /// `libexec/bin/cargo -> rustup` and `libexec/bin/rustup`. rustup-init: `cargo` a
    /// hard link or symlink to `rustup`. A cargo elsewhere is not the proxy.
    #[test]
    fn a_rustup_proxy_resolves_to_rustup() {
        use std::os::unix::fs::symlink;
        let d = tempfile::tempdir().unwrap();
        let cellar = d.path().join("Cellar/rustup/1/bin");
        let libexec = d.path().join("Cellar/rustup/1/libexec/bin");
        let bin = d.path().join("bin");
        let other = d.path().join("other");
        let init = d.path().join("cargo-home/bin");
        for dir in [&cellar, &libexec, &bin, &other, &init] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(libexec.join("rustup"), b"\x7fELF rustup").unwrap();
        symlink("rustup", libexec.join("cargo")).unwrap();
        for name in ["cargo", "rustup"] {
            let wrapper = format!(
                "#!/bin/bash\nRUSTUP_OVERRIDE_UNIX_FALLBACK_SETTINGS=\"/x/settings.toml\" exec \"{}\"  \"$@\"\n",
                libexec.join(name).display()
            );
            std::fs::write(cellar.join(name), wrapper).unwrap();
            symlink(cellar.join(name), bin.join(name)).unwrap();
        }
        std::fs::write(other.join("cargo"), "").unwrap();
        assert!(is_rustup_proxy(&bin.join("cargo"), &bin.join("rustup")));
        assert!(is_rustup_proxy(&cellar.join("cargo"), &bin.join("rustup")));
        assert!(!is_rustup_proxy(&other.join("cargo"), &bin.join("rustup")));
        assert!(!is_rustup_proxy(&bin.join("absent"), &bin.join("rustup")));
        // rustup-init's links.
        std::fs::write(init.join("rustup"), b"\x7fELF rustup").unwrap();
        std::fs::hard_link(init.join("rustup"), init.join("cargo")).unwrap();
        symlink("rustup", init.join("rustc")).unwrap();
        assert!(is_rustup_proxy(&init.join("cargo"), &init.join("rustup")));
        assert!(is_rustup_proxy(&init.join("rustc"), &init.join("rustup")));
    }

    /// hgl-ai#617: a standalone Cargo beside rustup is its own executable, as is a
    /// wrapper that execs one; neither is the proxy.
    #[test]
    fn a_standalone_cargo_beside_rustup_is_not_the_proxy() {
        let d = tempfile::tempdir().unwrap();
        let bin = d.path();
        std::fs::write(bin.join("rustup"), b"\x7fELF rustup").unwrap();
        std::fs::write(bin.join("cargo"), b"\x7fELF cargo 1.98.1").unwrap();
        assert!(!is_rustup_proxy(&bin.join("cargo"), &bin.join("rustup")));
        let wrapper = format!(
            "#!/bin/sh\nexec \"{}\" \"$@\"\n",
            bin.join("cargo").display()
        );
        std::fs::write(bin.join("cargo-wrapper"), wrapper).unwrap();
        assert!(!is_rustup_proxy(
            &bin.join("cargo-wrapper"),
            &bin.join("rustup")
        ));
        // A script with two execs is not a wrapper this follows.
        let two = format!(
            "#!/bin/sh\nexec \"{0}\"\nexec \"{0}\"\n",
            bin.join("rustup").display()
        );
        std::fs::write(bin.join("cargo-two"), two).unwrap();
        assert!(!is_rustup_proxy(
            &bin.join("cargo-two"),
            &bin.join("rustup")
        ));
        // A launcher picking its tool by argument is not followed: these two wrappers
        // run different tools through one `env` (r6, #618).
        let env = bin.join("env");
        std::fs::write(&env, b"\x7fELF env").unwrap();
        for tool in ["cargo", "rustup"] {
            let body = format!("#!/bin/sh\nexec \"{}\" {tool} \"$@\"\n", env.display());
            std::fs::write(bin.join(format!("env-{tool}")), body).unwrap();
        }
        assert!(!is_rustup_proxy(
            &bin.join("env-cargo"),
            &bin.join("env-rustup")
        ));
        assert_eq!(wrapper_target(&bin.join("env-cargo")), None);
        // Homebrew's form, with a comment, is followed; extra commands are not.
        let target = bin.join("rustup");
        let wrapper = |body: &str| {
            let p = bin.join("w");
            std::fs::write(&p, body).unwrap();
            wrapper_target(&p)
        };
        let t = target.display();
        assert_eq!(
            wrapper(&format!(
                "#!/bin/bash\n# brew\nA_B=\"/x\" exec \"{t}\"  \"$@\"\n"
            )),
            Some(target.clone())
        );
        assert_eq!(
            wrapper(&format!("#!/bin/sh\nset -e\nexec \"{t}\" \"$@\"\n")),
            None
        );
        assert_eq!(
            wrapper(&format!("#!/bin/sh\ncd /; exec \"{t}\" \"$@\"\n")),
            None
        );
        assert_eq!(wrapper(&format!("#!/bin/sh\nexec \"{t}\"\n")), None);
    }

    /// hgl-ai#611: no child reads a host OpenSSL configuration, and every child gets a
    /// CA bundle the fetch profile grants.
    #[test]
    fn every_child_has_no_openssl_configuration_and_a_granted_bundle() {
        let run = Path::new("/fetch/runs/run-x");
        let vars = base(run);
        let get = |k: &str| vars.iter().find(|(n, _)| *n == k).map(|(_, v)| v.clone());
        assert_eq!(get("OPENSSL_CONF").unwrap(), "/dev/null");
        for key in ["SSL_CERT_FILE", "NODE_EXTRA_CA_CERTS"] {
            assert!(CA_BUNDLES.iter().any(|b| get(key).unwrap() == *b), "{key}");
        }
        assert_eq!(get("HOME").unwrap(), run.join("home").as_os_str());
        let profile = include_str!("profiles/fetch-base.sb");
        for bundle in CA_BUNDLES {
            let granted = bundle.strip_prefix("/private/etc/ssl").map_or_else(
                || profile.contains(&format!("(literal \"{bundle}\")")),
                |_| profile.contains("(subpath \"/private/etc/ssl\")"),
            );
            assert!(granted, "{bundle}");
        }
        assert!(!profile.contains("openssl@"), "a versioned OpenSSL path");
    }

    #[test]
    fn cargo_gets_the_resolved_toolchain() {
        let rust = Rust {
            rustup_home: Some("/r".into()),
            toolchain: Some("stable-x".into()),
        };
        let vars = cargo(Path::new("/c"), &rust);
        assert_eq!(
            vars,
            vec![
                ("CARGO_HOME", "/c".into()),
                ("RUSTUP_HOME", "/r".into()),
                ("RUSTUP_TOOLCHAIN", "stable-x".into())
            ]
        );
        assert_eq!(cargo(Path::new("/c"), &Rust::default()).len(), 1);
    }
}
