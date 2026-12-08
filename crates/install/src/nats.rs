//! `nats-server`: find or install it, and write its configuration.

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::env::Os;
use crate::sys::{Cmd, System};
use crate::{Result, io_at, other, run_ok};

mod artifact;
pub use artifact::Artifacts;
use artifact::Release;

/// Largest message the hub accepts. Notes and state values are small; this
/// leaves room for long review evidence without nearing the 8 MB ceiling.
pub const MAX_PAYLOAD: &str = "4MB";

/// Quote a value for `nats.conf`.
fn conf_str(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', r"\\").replace('"', "\\\""))
}

/// How clients authenticate: one shared token (the single-token mode of older installs),
/// a hub user per client (OWN-5) in one account, or the same users in one account per
/// role (hgl-ai#141; not installed yet).
#[derive(Debug, Clone, Copy)]
pub enum Auth<'a> {
    Token(&'a str),
    Users(&'a crate::users::Registry),
    Accounts(&'a crate::users::Registry),
}

/// The hub's WebSocket listener, for the console's page (docs/owner.md §3): loopback,
/// plain (the TLS proxy serves it at the configured console route), and
/// only for pages of the console's origin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Websocket {
    pub port: u16,
    pub origins: Vec<String>,
}

/// The listener `cfg` asks for: a websocket port, a console, and hub users (a shared
/// token would give the page every right).
pub fn websocket_of(cfg: &hgl_ai_config::Config) -> Option<Websocket> {
    let srv = cfg.server.as_ref()?;
    let console = cfg.console.as_ref()?;
    let port = srv.websocket_port?;
    if srv.auth != hgl_ai_config::HubAuth::Users {
        return None;
    }
    Some(Websocket {
        port,
        origins: vec![console.public_origin().ok()?.origin().ascii_serialization()],
    })
}

/// `<data_dir>/nats.conf`: listen address, JetStream store, authorization.
pub fn render_conf(listen: &str, port: u16, store_dir: &Path, auth: &Auth) -> String {
    render_conf_ws(listen, port, store_dir, auth, None)
}

/// [`render_conf`] with the WebSocket listener, if any.
pub fn render_conf_ws(
    listen: &str,
    port: u16,
    store_dir: &Path,
    auth: &Auth,
    ws: Option<&Websocket>,
) -> String {
    let authorization = match auth {
        Auth::Token(t) => format!("authorization {{\n  token: {}\n}}\n", conf_str(t)),
        Auth::Users(reg) => crate::users::render_authorization(reg),
        Auth::Accounts(reg) => crate::users::render_accounts(reg),
    };
    format!(
        "# hgl-ai hub, written by `hgl-ai server install`; reinstalling rewrites it.\n\
         host: {host}\n\
         port: {port}\n\
         max_payload: {MAX_PAYLOAD}\n\
         pid_file: {pid}\n\
         \n\
         jetstream {{\n  store_dir: {store}\n}}\n\
         \n\
         {websocket}{authorization}",
        websocket = ws.map(render_websocket).unwrap_or_default(),
        host = conf_str(listen),
        pid = conf_str(&pid_path(store_dir).display().to_string()),
        store = conf_str(&store_dir.display().to_string()),
    )
}

/// The cleartext backend is reachable only through loopback.
pub(crate) fn websocket_listen(port: u16) -> std::net::SocketAddr {
    (std::net::Ipv4Addr::LOCALHOST, port).into()
}

fn render_websocket(w: &Websocket) -> String {
    let origins: Vec<String> = w.origins.iter().map(|o| conf_str(o)).collect();
    format!(
        "# The console's page, through the local TLS proxy.\n\
         websocket {{\n  host: \"{}\"\n  port: {}\n  no_tls: true\n  \
         allowed_origins: [{}]\n}}\n\n",
        websocket_listen(w.port).ip(),
        w.port,
        origins.join(", ")
    )
}

/// `<store_dir>/nats.pid`: where the hub writes its process id, for a reload.
pub fn pid_path(store_dir: &Path) -> std::path::PathBuf {
    store_dir.join("nats.pid")
}

/// The release archive for this OS and architecture.
fn release_platform(os: Os, arch: &str) -> Result<String> {
    let os_s = match os {
        Os::Linux => "linux",
        Os::MacOs => "darwin",
    };
    let arch_s = match arch {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        a => {
            return Err(other(format!(
                "no nats-server release for architecture {a}"
            )));
        }
    };
    Ok(format!("{os_s}-{arch_s}"))
}

/// Where `nats-server` came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NatsSource {
    Path,
    Brew,
    Release(String, String),
}

/// Use `nats-server` from `PATH`; else `brew install nats-server`; else the
/// pinned release, checksum verified, into `<data_dir>/bin`.
pub fn ensure_server_with(
    sys: &dyn System,
    data_dir: &Path,
    version: &str,
    artifacts: &Artifacts,
    brew: bool,
) -> Result<(PathBuf, NatsSource)> {
    if let Some(p) = sys.which("nats-server") {
        return ensure_chosen(sys, data_dir, version, artifacts, &p);
    }
    if let Some(brew) = sys.which("brew").filter(|_| brew)
        && !artifacts
            .release(version, sys.env().os, &sys.env().arch)
            .is_ok_and(|release| pinned_release(sys, data_dir, &release))
    {
        let brew = brew.display().to_string();
        run_ok(sys, &Cmd::new(&brew).args(["install", "nats-server"]))?;
        if let Some(p) = sys.which("nats-server") {
            return Ok((p, NatsSource::Brew));
        }
        let prefix = sys
            .query(&Cmd::new(&brew).arg("--prefix"))
            .ok()
            .filter(|o| o.ok())
            .map(|o| PathBuf::from(o.stdout.trim()))
            .ok_or_else(|| other("`brew --prefix` failed after installing nats-server"))?;
        return Ok((prefix.join("bin/nats-server"), NatsSource::Brew));
    }
    ensure_chosen(sys, data_dir, version, artifacts, &release_path(data_dir))
}

/// The `nats-server` a system install chose (`chosen`): the pinned release when it is
/// `<data_dir>/bin/nats-server`, else that program as it is.
pub fn ensure_chosen(
    sys: &dyn System,
    data_dir: &Path,
    version: &str,
    artifacts: &Artifacts,
    chosen: &Path,
) -> Result<(PathBuf, NatsSource)> {
    if chosen == release_path(data_dir) {
        let release = artifacts.release(version, sys.env().os, &sys.env().arch)?;
        sys.mkdir(data_dir).map_err(io_at(data_dir))?;
        let _guard = sys.lock_exclusive(data_dir).map_err(io_at(data_dir))?;
        if !pinned_release(sys, data_dir, &release) {
            install_release(sys, data_dir, &release)?;
        }
        Ok((
            chosen.to_owned(),
            NatsSource::Release(release.url, release.sha256),
        ))
    } else {
        Ok((chosen.to_path_buf(), NatsSource::Path))
    }
}

/// Where the pinned release goes.
pub fn release_path(data_dir: &Path) -> PathBuf {
    data_dir.join("bin/nats-server")
}

// The receipt ties the installed executable to verified archive bytes. An older
// install without a receipt, or an interrupted write, is verified on reinstall.
fn pinned_release(sys: &dyn System, data_dir: &Path, release: &Release) -> bool {
    let bin = release_path(data_dir);
    let Ok(receipt) = sys.read_to_string(&bin.with_extension("sha256")) else {
        return false;
    };
    let Ok(bytes) = sys.read(&bin) else {
        return false;
    };
    receipt == release.receipt(&bytes)
}

impl Release {
    fn receipt(&self, binary: &[u8]) -> String {
        format!(
            "{} {} {}\n",
            self.url,
            self.sha256,
            hex::encode(Sha256::digest(binary))
        )
    }
}

fn install_release(sys: &dyn System, data_dir: &Path, release: &Release) -> Result<()> {
    let asset = format!("{}.tar.gz", release.name);
    let work = data_dir.join("tmp/nats-release");
    let dest = release_path(data_dir);
    sys.remove_dir_all(&work).map_err(io_at(&work))?;
    sys.mkdir(&work).map_err(io_at(&work))?;
    let archive = work.join(&asset);
    let res = (|| {
        run_ok(
            sys,
            &Cmd::new("curl")
                .args(["-fsSL", "--retry", "3", "-o"])
                .arg(archive.display().to_string())
                .args(["--proto", "=https", "--", &release.url]),
        )?;
        if sys.dry_run() {
            sys.say(&format!(
                "would verify {asset} against SHA-256 {} and install {}",
                release.sha256,
                dest.display()
            ));
            return Ok(());
        }
        let data = sys.read(&archive).map_err(io_at(&archive))?;
        let got = hex::encode(Sha256::digest(&data));
        if got != release.sha256 {
            return Err(other(format!(
                "checksum mismatch for {asset}: expected {}, got {got}",
                release.sha256
            )));
        }
        run_ok(
            sys,
            &Cmd::new("tar")
                .args(["-xzf"])
                .arg(archive.display().to_string())
                .arg("-C")
                .arg(work.display().to_string()),
        )?;
        let unpacked = work.join(&release.name).join("nats-server");
        let bin = sys.read(&unpacked).map_err(io_at(&unpacked))?;
        sys.write(&dest, &bin, 0o755).map_err(io_at(&dest))?;
        let receipt = dest.with_extension("sha256");
        sys.write(&receipt, release.receipt(&bin).as_bytes(), 0o644)
            .map_err(io_at(&receipt))
    })();
    sys.remove_dir_all(&work).map_err(io_at(&work))?;
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::fake::Fake;

    #[test]
    fn conf_golden() {
        let c = render_conf(
            "192.0.2.10",
            4222,
            Path::new("/srv/hgl-ai/nats"),
            &Auth::Token("abc123"),
        );
        assert_eq!(
            c,
            r#"# hgl-ai hub, written by `hgl-ai server install`; reinstalling rewrites it.
host: "192.0.2.10"
port: 4222
max_payload: 4MB
pid_file: "/srv/hgl-ai/nats/nats.pid"

jetstream {
  store_dir: "/srv/hgl-ai/nats"
}

authorization {
  token: "abc123"
}
"#
        );
        assert!(
            render_conf("::", 1, Path::new(r#"/a"b"#), &Auth::Token("t"))
                .contains(r#"store_dir: "/a\"b""#)
        );
        let ws = Websocket {
            port: 4223,
            origins: vec!["https://console.example.com".into()],
        };
        let c = render_conf_ws(
            "127.0.0.1",
            4222,
            Path::new("/s"),
            &Auth::Token("t"),
            Some(&ws),
        );
        assert!(
            c.contains(
                "websocket {\n  host: \"127.0.0.1\"\n  port: 4223\n  no_tls: true\n  \
                 allowed_origins: [\"https://console.example.com\"]\n}\n\nauthorization {"
            ),
            "{c}"
        );
    }

    #[test]
    fn websocket_needs_a_console_and_hub_users() {
        let mut cfg = hgl_ai_config::Config::new("hub");
        let mut srv = hgl_ai_config::Server {
            websocket_port: Some(4223),
            ..Default::default()
        };
        cfg.server = Some(srv.clone());
        assert_eq!(websocket_of(&cfg), None, "no console");
        cfg.console = Some(hgl_ai_config::Console {
            url: "https://c.example.com/".into(),
            ..Default::default()
        });
        assert_eq!(
            websocket_of(&cfg),
            Some(Websocket {
                port: 4223,
                origins: vec!["https://c.example.com".into()]
            })
        );
        srv.auth = hgl_ai_config::HubAuth::Token;
        cfg.server = Some(srv.clone());
        assert_eq!(websocket_of(&cfg), None, "a shared token");
        srv.auth = hgl_ai_config::HubAuth::Users;
        srv.websocket_port = None;
        cfg.server = Some(srv);
        assert_eq!(websocket_of(&cfg), None, "not asked for");
    }

    /// The rendered file is a valid `nats-server` configuration (integration tier; a
    /// missing `nats-server` fails).
    #[cfg(feature = "integration-tests")]
    #[test]
    fn conf_parses_with_nats_server() {
        let bin = crate::sys::which_in(&std::env::var("PATH").unwrap_or_default(), "nats-server")
            .expect("nats-server is required on PATH in the integration tier");
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("nats.conf");
        std::fs::write(
            &p,
            render_conf(
                "127.0.0.1",
                4222,
                &d.path().join("store"),
                &Auth::Token(&"ab".repeat(32)),
            ),
        )
        .unwrap();
        let o = std::process::Command::new(bin)
            .arg("-t")
            .arg("-c")
            .arg(&p)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    }

    #[test]
    fn prefers_path_then_brew() {
        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), Os::Linux);
        let data = f.env.home.join(".local/share/hgl-ai");
        let p = f.tool("nats-server");
        assert_eq!(
            ensure_server_with(
                &f,
                &data,
                "2.15.3",
                &Artifacts::load(&f, None).unwrap(),
                true
            )
            .unwrap(),
            (p, NatsSource::Path)
        );
        assert!(f.runs().is_empty());

        let f = Fake::new(d.path(), Os::MacOs);
        f.tool("brew");
        f.on(|c| {
            if c.args == ["--prefix"] {
                crate::Output::success("/opt/homebrew\n")
            } else {
                crate::Output::success("")
            }
        });
        let (p, src) = ensure_server_with(
            &f,
            &data,
            "2.15.3",
            &Artifacts::load(&f, None).unwrap(),
            true,
        )
        .unwrap();
        assert_eq!(
            (p, src),
            (
                PathBuf::from("/opt/homebrew/bin/nats-server"),
                NatsSource::Brew
            )
        );
        assert_eq!(f.runs(), ["/usr/bin/brew install nats-server"]);
    }

    #[test]
    fn alternate_lock_verifies_before_unpack_and_rechecks_cached_binary() {
        let d = tempfile::tempdir().unwrap();
        let mut f = Fake::new(d.path(), Os::Linux);
        f.env.arch = "x86_64".into();
        let sum = hex::encode(Sha256::digest(b"archive"));
        let lock = d.path().join("versions.toml");
        std::fs::write(&lock, format!("artifact_sources = 'mirrors.toml'\nnats = '9.9.9'\n[nats_sha256]\nlinux-amd64 = '{sum}'")).unwrap();
        let url = "https://mirror.example/other-owner/custom-archive";
        std::fs::write(d.path().join("mirrors.toml"), format!("nats_url = '{url}'")).unwrap();
        let artifacts = Artifacts::load(&f, Some(&lock)).unwrap();
        let data = f.env.home.join("data");
        let chosen = release_path(&data);
        let ensure = || ensure_chosen(&f, &data, "9.9.9", &artifacts, &chosen);
        let configure_download = |bytes: &'static [u8]| {
            f.on(move |cmd| {
                match cmd.program.as_str() {
                    "curl" => {
                        assert_eq!(cmd.args.last().unwrap(), url);
                        std::fs::write(&cmd.args[4], bytes).unwrap();
                    }
                    "tar" => {
                        let dir = Path::new(&cmd.args[3]).join("nats-server-v9.9.9-linux-amd64");
                        std::fs::create_dir(&dir).unwrap();
                        std::fs::write(dir.join("nats-server"), b"executable").unwrap();
                    }
                    other => panic!("unexpected command {other}"),
                }
                crate::Output::success("")
            });
        };
        configure_download(b"corrupt");
        assert!(
            ensure()
                .unwrap_err()
                .to_string()
                .contains("checksum mismatch")
        );
        assert_eq!(f.runs().len(), 1);
        assert!(!chosen.exists());
        configure_download(b"archive");
        assert_eq!(
            ensure().unwrap(),
            (chosen.clone(), NatsSource::Release(url.into(), sum))
        );
        assert_eq!(std::fs::read(&chosen).unwrap(), b"executable");
        ensure().unwrap();
        assert_eq!(f.runs().len(), 3);
        std::fs::write(&chosen, b"changed").unwrap();
        ensure().unwrap();
        assert_eq!(f.runs().len(), 5);
        assert!(ensure_chosen(&f, &data, "8", &artifacts, &chosen).is_err());
        assert!(artifacts.release("9.9.9", Os::MacOs, "aarch64").is_err());
    }
}
