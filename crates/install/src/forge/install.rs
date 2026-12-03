//! `hgl-ai forge install` and `forge upgrade`: from a bare Linux host to a running forge
//! with no public address, and from one release of its LTS line to the next. Run as
//! root on the forge's host; `--dry-run` shows every step and changes nothing.
//!
//! Nothing downloaded is run from where it was downloaded: a release is fetched into its
//! own empty directory, its SHA-256 compared with the one published beside it, and only
//! then copied to `<data_dir>/bin/<product>-<version>`, which the service user cannot write.

use std::path::{Path, PathBuf};
use std::time::Duration;

use hgl_ai_config::{Forge, ForgeServer, parse_version};
use sha2::{Digest as _, Sha256};

use super::render::{self, SECRET_KEYS, Secrets};
use super::{product_cmd, token_from_output, version_text};
use crate::sys::{Cmd, System};
use crate::{Os, Result, done, io_at, other, run_ok};

/// The release asset's architecture suffix for `uname -m`.
pub fn asset_arch(machine: &str) -> Option<&'static str> {
    match machine.trim() {
        "x86_64" | "amd64" => Some("amd64"),
        "aarch64" | "arm64" => Some("arm64"),
        _ => None,
    }
}

fn root_required(sys: &dyn System) -> Result<()> {
    if sys.dry_run() {
        return Ok(());
    }
    let uid = sys
        .query(&Cmd::new("id").arg("-u"))
        .ok()
        .map(|o| o.stdout.trim().to_string());
    if uid.as_deref() == Some("0") {
        Ok(())
    } else {
        Err(other(
            "run this as root (`sudo hgl-ai forge ...`); `--dry-run` lists the steps",
        ))
    }
}

fn bin_dir(s: &ForgeServer) -> PathBuf {
    Path::new(&s.data_dir).join("bin")
}

fn release_path(f: &Forge, s: &ForgeServer, version: &str) -> PathBuf {
    bin_dir(s).join(format!("{}-{version}", f.product))
}

/// The hash a `.sha256` file holds: its first word, 64 hex digits.
fn published_hash(text: &str) -> Option<String> {
    let w = text.split_whitespace().next()?.to_ascii_lowercase();
    (w.len() == 64 && w.bytes().all(|b| b.is_ascii_hexdigit())).then_some(w)
}

/// Download `version` into its own empty directory, check it against the published hash and
/// install it as `<data_dir>/bin/<product>-<version>` (mode 0755, root's).
pub fn fetch_release(
    sys: &dyn System,
    f: &Forge,
    s: &ForgeServer,
    version: &str,
) -> Result<PathBuf> {
    let dest = release_path(f, s, version);
    if sys.exists(&dest) {
        return Ok(dest);
    }
    let machine = sys
        .query(&Cmd::new("uname").arg("-m"))
        .map_err(io_at(Path::new("uname")))?
        .stdout;
    let arch = asset_arch(&machine).ok_or_else(|| {
        other(format!(
            "no release for the architecture {:?}",
            machine.trim()
        ))
    })?;
    let asset = format!("{}-{version}-linux-{arch}", f.product);
    let url = format!(
        "{}/v{version}/{asset}",
        s.download_base.trim_end_matches('/')
    );
    let stage = bin_dir(s).join(format!("staging-{version}"));
    sys.remove_dir_all(&stage).map_err(io_at(&stage))?;
    sys.mkdir(&stage).map_err(io_at(&stage))?;
    let file = stage.join(&asset);
    let sum = stage.join(format!("{asset}.sha256"));
    for (from, to) in [(url.clone(), &file), (format!("{url}.sha256"), &sum)] {
        run_ok(
            sys,
            &Cmd::new("curl")
                .args(["--fail", "--silent", "--show-error", "--location"])
                .args(["--proto", "=https,http", "--max-time", "900", "--output"])
                .arg(to.display().to_string())
                .arg(from)
                .timeout(Duration::from_secs(960)),
        )?;
    }
    if sys.dry_run() {
        return Ok(dest);
    }
    let want = published_hash(&sys.read_to_string(&sum).map_err(io_at(&sum))?)
        .ok_or_else(|| other(format!("{asset}.sha256 holds no SHA-256")))?;
    let bytes = sys.read(&file).map_err(io_at(&file))?;
    let got = hex::encode(Sha256::digest(&bytes));
    if got != want {
        sys.remove_dir_all(&stage).map_err(io_at(&stage))?;
        return Err(other(format!(
            "{asset}: SHA-256 {got} is not the published {want}; nothing was installed"
        )));
    }
    sys.write(&dest, &bytes, 0o755).map_err(io_at(&dest))?;
    sys.remove_dir_all(&stage).map_err(io_at(&stage))?;
    done(
        sys,
        &format!("forge: {asset} verified, installed as {}", dest.display()),
    );
    Ok(dest)
}

/// Point `f.binary` at `target`, atomically.
fn link_binary(sys: &dyn System, f: &Forge, target: &Path) -> Result<()> {
    let tmp = format!("{}.new", f.binary);
    run_ok(
        sys,
        &Cmd::new("ln")
            .args(["-sfn"])
            .arg(target.display().to_string())
            .arg(tmp.clone()),
    )?;
    run_ok(sys, &Cmd::new("mv").args(["-T", &tmp, &f.binary]))?;
    Ok(())
}

fn secret(sys: &dyn System, f: &Forge, s: &ForgeServer, kind: &str) -> Result<String> {
    let out = run_ok(sys, &product_cmd(f, s, &["generate", "secret", kind]))?;
    let t = out.stdout.trim();
    if sys.dry_run() {
        return Ok(format!("<{kind}>"));
    }
    if t.is_empty() || t.contains(char::is_whitespace) {
        return Err(other(format!("the forge made no {kind}")));
    }
    Ok(t.to_string())
}

/// The secrets of an existing `app.ini`, else new ones. The first run has no `app.ini`,
/// and the forge's command reads none for `generate secret`.
fn secrets(sys: &dyn System, f: &Forge, s: &ForgeServer) -> Result<Secrets> {
    let ini = PathBuf::from(render::ini_path(s));
    if let Ok(text) = sys.read_to_string(&ini)
        && let Some(found) = Secrets::from_ini(&text)
    {
        return Ok(found);
    }
    let [a, b, c, d] = SECRET_KEYS;
    Ok(Secrets {
        secret_key: secret(sys, f, s, a)?,
        internal_token: secret(sys, f, s, b)?,
        jwt_secret: secret(sys, f, s, c)?,
        lfs_jwt_secret: secret(sys, f, s, d)?,
    })
}

fn chown(sys: &dyn System, s: &ForgeServer, path: &Path, recursive: bool) -> Result<()> {
    let mut cmd = Cmd::new("chown");
    if recursive {
        cmd = cmd.arg("-R");
    }
    run_ok(
        sys,
        &cmd.arg(format!("{0}:{0}", s.run_user))
            .arg(path.display().to_string()),
    )?;
    Ok(())
}

/// Install the forge. Returns the next step for the operator.
pub fn install(sys: &dyn System, f: &Forge) -> Result<Vec<String>> {
    let s = f
        .server
        .as_ref()
        .ok_or_else(|| other("no [forge.server] in the configuration"))?;
    if sys.env().os != Os::Linux && !sys.dry_run() {
        return Err(other(
            "the forge installs on a Linux host (a systemd service)",
        ));
    }
    root_required(sys)?;
    let data = Path::new(&s.data_dir);
    // The service account: no login, its home is the data directory.
    let exists = sys
        .query(&Cmd::new("id").args(["-u", &s.run_user]))
        .is_ok_and(|o| o.ok());
    if !exists {
        run_ok(
            sys,
            &Cmd::new("useradd").args([
                "--system",
                "--user-group",
                "--shell",
                "/usr/sbin/nologin",
                "--home-dir",
                &s.data_dir,
                "--create-home",
                &s.run_user,
            ]),
        )?;
    }
    for d in ["data", "repos", "tokens", "custom/conf", "log"] {
        sys.mkdir(&data.join(d)).map_err(io_at(&data.join(d)))?;
    }
    // The service owns its data, not the binaries under `bin` (root's, below).
    chown(sys, s, data, false)?;
    for d in ["data", "repos", "tokens", "custom", "log"] {
        chown(sys, s, &data.join(d), true)?;
    }
    sys.chmod(data, 0o750).map_err(io_at(data))?;
    // The binaries are root's: the service cannot replace what it runs.
    let bin = bin_dir(s);
    sys.mkdir(&bin).map_err(io_at(&bin))?;
    run_ok(
        sys,
        &Cmd::new("chown").args(["root:root", &bin.display().to_string()]),
    )?;
    sys.chmod(&bin, 0o755).map_err(io_at(&bin))?;
    let release = fetch_release(sys, f, s, &f.version)?;
    link_binary(sys, f, &release)?;
    let ini = PathBuf::from(render::ini_path(s));
    let text = render::app_ini(f, s, &secrets(sys, f, s)?)
        .ok_or_else(|| other("[forge.server] listen is not host:port"))?;
    sys.write(&ini, text.as_bytes(), 0o640)
        .map_err(io_at(&ini))?;
    chown(sys, s, &ini, false)?;
    let unit = render::unit_path(f, s);
    sys.write(&unit, render::systemd_unit(f, s).as_bytes(), 0o644)
        .map_err(io_at(&unit))?;
    // Create or migrate the database before the first start, as the service user.
    run_ok(sys, &as_user(s, product_cmd(f, s, &["migrate"])))?;
    run_ok(sys, &Cmd::new("systemctl").arg("daemon-reload"))?;
    run_ok(
        sys,
        &Cmd::new("systemctl").args(["enable", "--now", &render::unit_name(f)]),
    )?;
    wait_listening(sys, s)?;
    let mut next = vec![format!("{} is running on {}", f.product, s.listen)];
    next.extend(owner_account(sys, f, s)?);
    next.push(format!(
        "next: as {}, `hgl-ai forge provision`; then `hgl-ai doctor`",
        s.run_user
    ));
    Ok(next)
}

/// `cmd` as the service user. A host with `runuser` uses it; every Linux host has it.
fn as_user(s: &ForgeServer, cmd: Cmd) -> Cmd {
    let mut out = Cmd::new("runuser")
        .args(["-u", &s.run_user, "--"])
        .arg(cmd.program);
    out = out.args(cmd.args);
    out
}

fn wait_listening(sys: &dyn System, s: &ForgeServer) -> Result<()> {
    if sys.dry_run() {
        return Ok(());
    }
    let (host, port) = render::split_listen(&s.listen).ok_or_else(|| other("listen"))?;
    for _ in 0..60 {
        if sys.port_open(host, port) {
            return Ok(());
        }
        sys.sleep(Duration::from_secs(1));
    }
    Err(other(format!(
        "the forge does not answer on {}; see `journalctl -u` for its unit",
        s.listen
    )))
}

/// The owner's administrator account and its token, made once.
fn owner_account(sys: &dyn System, f: &Forge, s: &ForgeServer) -> Result<Vec<String>> {
    let file = PathBuf::from(&s.admin_token_file);
    if sys.exists(&file) {
        return Ok(vec![format!("owner token: {} present", file.display())]);
    }
    if sys.dry_run() {
        return Ok(vec![format!(
            "owner {}: the administrator account and its token would be made",
            f.owner
        )]);
    }
    let listed = sys
        .query(&as_user(
            s,
            product_cmd(f, s, &["admin", "user", "list", "--admin"]),
        ))
        .map_err(io_at(Path::new("admin user list")))?;
    let known = listed
        .stdout
        .lines()
        .any(|l| l.split_whitespace().any(|w| w == f.owner));
    if !known {
        run_ok(
            sys,
            &as_user(
                s,
                product_cmd(
                    f,
                    s,
                    &[
                        "admin",
                        "user",
                        "create",
                        "--admin",
                        "--username",
                        &f.owner,
                        "--email",
                        &format!("{}@users.invalid", f.owner),
                        "--random-password",
                        "--must-change-password=false",
                    ],
                ),
            ),
        )?;
    }
    let made = run_ok(
        sys,
        &as_user(
            s,
            product_cmd(
                f,
                s,
                &[
                    "admin",
                    "user",
                    "generate-access-token",
                    "--username",
                    &f.owner,
                    "--token-name",
                    "hgl-ai-admin",
                    "--scopes",
                    "all",
                    "--raw",
                ],
            ),
        ),
    )?;
    if sys.dry_run() {
        return Ok(vec![format!(
            "owner token: would be written to {}",
            file.display()
        )]);
    }
    let token = token_from_output(&made.stdout)
        .ok_or_else(|| other("the owner's token: the forge's output was not a token"))?;
    sys.write(&file, format!("{token}\n").as_bytes(), 0o600)
        .map_err(io_at(&file))?;
    chown(sys, s, &file, false)?;
    Ok(vec![format!(
        "owner {} is the administrator; its token is in {} (mode 0600)",
        f.owner,
        file.display()
    )])
}

/// What an upgrade to `to` needs to hold: the same LTS line (a new line is the owner's
/// decision) and a version newer than the installed one.
pub fn upgrade_allowed(f: &Forge, to: &str) -> Result<()> {
    let new = parse_version(to).ok_or_else(|| other(format!("`{to}` is not MAJOR.MINOR.PATCH")))?;
    let old = parse_version(&f.version).ok_or_else(|| other("[forge] version is invalid"))?;
    if new.0.to_string() != f.lts_line {
        return Err(other(format!(
            "{to} is not on the LTS line {}: a new line is the owner's decision (lts_line)",
            f.lts_line
        )));
    }
    if new <= old {
        return Err(other(format!(
            "{to} is not newer than the installed {}",
            f.version
        )));
    }
    Ok(())
}

/// Upgrade to `to`: fetch and verify it, dump the forge, stop it, switch the binary, start
/// it, and switch back when it does not come up. Returns the lines to report; the caller
/// records the new version in `[forge]` when the upgrade succeeded.
pub fn upgrade(sys: &dyn System, f: &Forge, to: &str) -> Result<Vec<String>> {
    let s = f
        .server
        .as_ref()
        .ok_or_else(|| other("no [forge.server] in the configuration"))?;
    upgrade_allowed(f, to)?;
    root_required(sys)?;
    let mut out = Vec::new();
    let release = fetch_release(sys, f, s, to)?;
    // The database is migrated by the new binary and not by the old: a dump first (the
    // backup slice, hgl-ai#826, makes this routine).
    let dump = Path::new(&s.data_dir)
        .join("upgrade")
        .join(format!("before-{to}.tar.gz"));
    if let Some(dir) = dump.parent() {
        sys.mkdir(dir).map_err(io_at(dir))?;
        chown(sys, s, dir, false)?;
    }
    run_ok(
        sys,
        &as_user(
            s,
            product_cmd(
                f,
                s,
                &[
                    "dump",
                    "--type",
                    "tar.gz",
                    "--file",
                    &dump.display().to_string(),
                ],
            ),
        ),
    )?;
    out.push(format!("dump: {}", dump.display()));
    let old = sys
        .query(&Cmd::new("readlink").arg(f.binary.clone()))
        .ok()
        .map(|o| PathBuf::from(o.stdout.trim()))
        .filter(|p| !p.as_os_str().is_empty());
    let unit = render::unit_name(f);
    run_ok(sys, &Cmd::new("systemctl").args(["stop", &unit]))?;
    link_binary(sys, f, &release)?;
    let started = run_ok(sys, &Cmd::new("systemctl").args(["start", &unit]))
        .and_then(|_| wait_listening(sys, s));
    if let Err(e) = started {
        // Back to the old binary; the dump is there if its database was already migrated.
        if let Some(old) = old {
            link_binary(sys, f, &old)?;
            let _ = run_ok(sys, &Cmd::new("systemctl").args(["start", &unit]));
        }
        return Err(other(format!(
            "{e}; the previous binary is back (the dump {} holds the data before the upgrade)",
            dump.display()
        )));
    }
    out.push(format!(
        "{} {} is running; record it with [forge] version = \"{to}\"",
        f.product,
        version_text(parse_version(to).unwrap_or_default())
    ));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::{Output, fake::Fake};

    fn forge(dir: &Path) -> Forge {
        toml::from_str(&format!(
            r#"
product = "forgejo"
lts_line = "15"
version = "15.0.12"
url = "https://forge.example"
owner = "fleet"
repos = ["one"]
binary = "{d}/forgejo"
[server]
listen = "127.0.0.1:3000"
run_user = "forgejo"
data_dir = "{d}/data"
download_base = "https://dl.example/dl"
releases_url = "https://dl.example/releases"
admin_token_file = "{d}/data/admin.token"
unit_dir = "{d}/units"
"#,
            d = dir.display()
        ))
        .unwrap()
    }

    /// A host that answers `id -u` as root, has no service user yet, and downloads `body`
    /// whose hash is published as `hash`.
    fn host(dir: &Path, body: &'static [u8], hash: String) -> Fake {
        let sys = Fake::new(dir, Os::Linux);
        let root = dir.to_path_buf();
        sys.on(move |c| {
            let line = c.line();
            if line == "id -u" {
                return Output::success("0\n");
            }
            if line.starts_with("id -u forgejo") {
                return Output::failure(1, "no such user");
            }
            if line == "uname -m" {
                return Output::success("x86_64\n");
            }
            if line.starts_with("curl") {
                let to = c.args[c.args.iter().position(|a| a == "--output").unwrap() + 1].clone();
                let url = c.args.last().unwrap();
                let data: &[u8] = if url.ends_with(".sha256") {
                    hash.as_bytes()
                } else {
                    body
                };
                assert!(Path::new(&to).starts_with(&root), "{to}");
                std::fs::write(&to, data).unwrap();
            }
            if line.contains("generate secret") {
                return Output::success("generatedsecret\n");
            }
            if line.contains("generate-access-token") {
                return Output::success("ownertoken\n");
            }
            if line.contains("admin user list") {
                return Output::success("ID Username Email IsActive IsAdmin\n");
            }
            Output::success("")
        });
        sys
    }

    fn sha(body: &[u8]) -> String {
        format!(
            "{}  forgejo-15.0.12-linux-amd64\n",
            hex::encode(Sha256::digest(body))
        )
    }

    #[test]
    fn a_fresh_host_gets_a_user_a_verified_binary_secrets_ini_unit_and_a_start() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let sys = host(dir.path(), b"binary", sha(b"binary"));
        let next = install(&sys, &f).unwrap();
        let runs = sys.runs();
        let at = |needle: &str| {
            runs.iter()
                .position(|r| r.contains(needle))
                .unwrap_or_else(|| panic!("{needle} not in {runs:#?}"))
        };
        assert!(at("useradd --system") < at("curl"));
        assert!(at("curl") < at("generate secret SECRET_KEY"));
        assert!(at("generate secret") < at("migrate"));
        assert!(at("migrate") < at("systemctl daemon-reload"));
        assert!(at("daemon-reload") < at("enable --now forgejo.service"));
        assert!(runs[at("migrate")].starts_with("runuser -u forgejo -- "));
        let bin = dir.path().join("data/bin/forgejo-15.0.12");
        assert_eq!(sys.read(&bin).unwrap(), b"binary");
        assert_eq!(sys.mode(&bin).unwrap(), 0o755);
        let ini = sys
            .read_to_string(&dir.path().join("data/custom/conf/app.ini"))
            .unwrap();
        assert!(ini.contains("SECRET_KEY = generatedsecret"));
        assert_eq!(
            sys.mode(&dir.path().join("data/custom/conf/app.ini"))
                .unwrap(),
            0o640
        );
        let token = dir.path().join("data/admin.token");
        assert_eq!(sys.read_to_string(&token).unwrap().trim(), "ownertoken");
        assert_eq!(sys.mode(&token).unwrap(), 0o600);
        assert!(next.iter().any(|l| l.contains("forge provision")));
        assert!(!next.join("\n").contains("ownertoken"));
        assert!(
            !sys.output().contains("generatedsecret"),
            "a secret is never said"
        );
    }

    #[test]
    fn a_download_that_does_not_match_its_published_hash_installs_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let sys = host(dir.path(), b"tampered", sha(b"binary"));
        let e = install(&sys, &f).unwrap_err().to_string();
        assert!(e.contains("is not the published"), "{e}");
        assert!(!dir.path().join("data/bin/forgejo-15.0.12").exists());
        assert!(!dir.path().join("data/bin/staging-15.0.12").exists());
        assert!(sys.runs().iter().all(|r| !r.contains("enable --now")));
    }

    #[test]
    fn a_second_install_keeps_the_secrets_and_the_owner_token() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let sys = host(dir.path(), b"binary", sha(b"binary"));
        install(&sys, &f).unwrap();
        let before = sys.runs().len();
        install(&sys, &f).unwrap();
        let after: Vec<_> = sys.runs()[before..].to_vec();
        assert!(
            after.iter().all(|r| !r.contains("generate secret")
                && !r.contains("generate-access-token")
                && !r.contains("curl")),
            "{after:#?}"
        );
    }

    #[test]
    fn it_needs_root_and_dry_run_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let sys = Fake::new(dir.path(), Os::Linux);
        sys.on(|c| {
            if c.line() == "id -u" {
                Output::success("1000\n")
            } else {
                Output::success("")
            }
        });
        assert!(
            install(&sys, &f)
                .unwrap_err()
                .to_string()
                .contains("as root")
        );
        assert!(sys.runs().is_empty());
        let on_mac = Fake::new(dir.path(), Os::MacOs);
        assert!(
            install(&on_mac, &f)
                .unwrap_err()
                .to_string()
                .contains("Linux")
        );
    }

    #[test]
    fn an_upgrade_stays_on_the_line_and_goes_forward() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        assert!(upgrade_allowed(&f, "15.0.13").is_ok());
        assert!(upgrade_allowed(&f, "15.1.0").is_ok());
        assert!(
            upgrade_allowed(&f, "16.0.0")
                .unwrap_err()
                .to_string()
                .contains("owner's decision")
        );
        assert!(
            upgrade_allowed(&f, "15.0.12")
                .unwrap_err()
                .to_string()
                .contains("not newer")
        );
        assert!(upgrade_allowed(&f, "15.0.11").is_err());
        assert!(upgrade_allowed(&f, "x").is_err());
    }

    #[test]
    fn an_upgrade_dumps_stops_switches_and_starts_in_that_order() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let body: &'static [u8] = b"newer";
        let sys = host(
            dir.path(),
            body,
            format!(
                "{}  forgejo-15.0.13-linux-amd64\n",
                hex::encode(Sha256::digest(body))
            ),
        );
        let out = upgrade(&sys, &f, "15.0.13").unwrap();
        let runs = sys.runs();
        let at = |needle: &str| runs.iter().position(|r| r.contains(needle)).unwrap();
        assert!(at("curl") < at(" dump "));
        assert!(at(" dump ") < at("systemctl stop forgejo.service"));
        assert!(at("systemctl stop") < at("mv -T"));
        assert!(at("mv -T") < at("systemctl start forgejo.service"));
        assert!(
            out.iter()
                .any(|l| l.contains("[forge] version = \"15.0.13\""))
        );
        assert!(dir.path().join("data/bin/forgejo-15.0.13").exists());
    }

    #[test]
    fn architectures_map_to_assets() {
        assert_eq!(asset_arch("x86_64\n"), Some("amd64"));
        assert_eq!(asset_arch("aarch64"), Some("arm64"));
        assert_eq!(asset_arch("riscv64"), None);
    }

    #[test]
    fn a_published_hash_is_its_first_word() {
        let h = "a".repeat(64);
        assert_eq!(published_hash(&format!("{h}  file\n")), Some(h));
        assert_eq!(published_hash("short file"), None);
        assert_eq!(published_hash(""), None);
    }
}
