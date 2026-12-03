//! `hgl-ai forge install` and `forge upgrade`: from a bare Linux host to a running forge
//! with no public address, from a forge that already runs to one the profile describes, and
//! from one release of its LTS line to the next. Run as root on the forge's host; `--dry-run`
//! shows every step and changes nothing.
//!
//! - Nothing downloaded is run from where it was downloaded: a release is fetched into its own
//!   empty directory, its SHA-256 compared with the one published beside it, and only then
//!   installed under `bin_dir` with the hash recorded beside it. `bin_dir` is root's and apart
//!   from `data_dir`, which the service owns: a directory entry can be replaced by whoever owns
//!   its parent, so no parent of anything the service runs belongs to the service.
//! - An existing `app.ini` is never rewritten. It is checked against the configuration
//!   (`adopt`), and the install stops before it writes anything when they differ.
//! - Every step looks first, so a run stopped anywhere is finished by the next.

use std::path::{Path, PathBuf};
use std::time::Duration;

use hgl_ai_config::{ForgeInstall, ForgeServer, parse_version};
use sha2::{Digest as _, Sha256};

use super::render::{self, SECRET_KEYS, Secrets};
use super::{adopt, product_cmd, token_from_output, version_text};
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

fn bin_dir(f: &ForgeInstall, s: &ForgeServer) -> PathBuf {
    PathBuf::from(s.bin_dir(&f.product))
}

fn release_path(f: &ForgeInstall, s: &ForgeServer, version: &str) -> PathBuf {
    bin_dir(f, s).join(format!("{}-{version}", f.product))
}

fn sidecar(release: &Path) -> PathBuf {
    let mut name = release.as_os_str().to_os_string();
    name.push(".sha256");
    PathBuf::from(name)
}

/// The hash a `.sha256` file holds: its first word, 64 hex digits.
fn published_hash(text: &str) -> Option<String> {
    let w = text.split_whitespace().next()?.to_ascii_lowercase();
    (w.len() == 64 && w.bytes().all(|b| b.is_ascii_hexdigit())).then_some(w)
}

fn hash_of(sys: &dyn System, p: &Path) -> Result<String> {
    Ok(hex::encode(Sha256::digest(sys.read(p).map_err(io_at(p))?)))
}

/// The service user's numeric id, when it exists.
fn service_uid(sys: &dyn System, s: &ForgeServer) -> Option<u32> {
    sys.query(&Cmd::new("id").args(["-u", &s.run_user]))
        .ok()
        .filter(|o| o.ok())
        .and_then(|o| o.stdout.trim().parse().ok())
}

/// Nothing the service runs may sit under a directory the service owns or can write: neither
/// `bin_dir` nor the directory that holds the binary's link, nor any existing parent of
/// either, belongs to the service user, and those two are not group- or world-writable.
fn executables_are_roots(sys: &dyn System, f: &ForgeInstall, s: &ForgeServer) -> Result<()> {
    let uid = service_uid(sys, s);
    let bin = bin_dir(f, s);
    let link_dir = Path::new(&f.binary)
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    for dir in [&bin, &link_dir] {
        for p in dir.ancestors().filter(|p| sys.exists(p)) {
            if uid.is_some_and(|u| sys.owner_uid(p).is_ok_and(|o| o == u)) {
                return Err(other(format!(
                    "{} belongs to {}: the service could replace what it runs; \
                     move bin_dir and binary under root-owned directories",
                    p.display(),
                    s.run_user
                )));
            }
        }
        if sys.exists(dir) && sys.mode(dir).map_err(io_at(dir))? & 0o022 != 0 {
            return Err(other(format!(
                "{} is group- or world-writable; `chmod go-w` it",
                dir.display()
            )));
        }
    }
    Ok(())
}

/// Download `version` into its own empty directory, check it against the published hash and
/// install it as `<bin_dir>/<product>-<version>` (mode 0755) with its hash beside it. A release
/// already there is used only when it still has the hash recorded for it.
pub fn fetch_release(
    sys: &dyn System,
    f: &ForgeInstall,
    s: &ForgeServer,
    version: &str,
) -> Result<PathBuf> {
    let dest = release_path(f, s, version);
    let side = sidecar(&dest);
    if sys.exists(&dest) {
        let recorded = sys
            .read_to_string(&side)
            .ok()
            .and_then(|t| published_hash(&t));
        return match recorded {
            Some(h) if sys.dry_run() || hash_of(sys, &dest)? == h => Ok(dest),
            _ => Err(other(format!(
                "{} is not the release recorded for it ({}); remove both and run again",
                dest.display(),
                side.display()
            ))),
        };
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
    let stage = bin_dir(f, s).join(format!("staging-{version}"));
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
    // The hash first: a release with no record is refused later, one with a record is whole.
    sys.write(&side, format!("{want}\n").as_bytes(), 0o644)
        .map_err(io_at(&side))?;
    sys.write(&dest, &bytes, 0o755).map_err(io_at(&dest))?;
    sys.remove_dir_all(&stage).map_err(io_at(&stage))?;
    done(
        sys,
        &format!("forge: {asset} verified, installed as {}", dest.display()),
    );
    Ok(dest)
}

/// Where `f.binary` points now, or `f.binary` itself when it is a file; `None` when absent.
fn current_binary(sys: &dyn System, f: &ForgeInstall) -> Option<PathBuf> {
    if !sys.exists(Path::new(&f.binary)) {
        return None;
    }
    sys.query(&Cmd::new("readlink").args(["-f", &f.binary]))
        .ok()
        .map(|o| PathBuf::from(o.stdout.trim()))
        .filter(|p| !p.as_os_str().is_empty())
}

/// Keep what runs now where a rollback can find it: a binary that is not one of ours (a regular
/// file the owner installed) is copied into `bin_dir` once, and that copy is the rollback target.
fn preserve_current(
    sys: &dyn System,
    f: &ForgeInstall,
    s: &ForgeServer,
) -> Result<Option<PathBuf>> {
    let Some(cur) = current_binary(sys, f) else {
        return Ok(None);
    };
    if cur.starts_with(bin_dir(f, s)) {
        return Ok(Some(cur));
    }
    let keep = bin_dir(f, s).join(format!("{}-previous", f.product));
    if !sys.exists(&keep) {
        run_ok(
            sys,
            &Cmd::new("install").args([
                "-m",
                "0755",
                "-o",
                "root",
                "-g",
                "root",
                &cur.display().to_string(),
                &keep.display().to_string(),
            ]),
        )?;
    }
    Ok(Some(keep))
}

/// Point `f.binary` at `target`, atomically.
fn link_binary(sys: &dyn System, f: &ForgeInstall, target: &Path) -> Result<()> {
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

fn secret(sys: &dyn System, f: &ForgeInstall, s: &ForgeServer, kind: &str) -> Result<String> {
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

fn new_secrets(sys: &dyn System, f: &ForgeInstall, s: &ForgeServer) -> Result<Secrets> {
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

/// `cmd` as the service user.
fn as_user(s: &ForgeServer, cmd: Cmd) -> Cmd {
    Cmd::new("runuser")
        .args(["-u", &s.run_user, "--"])
        .arg(cmd.program)
        .args(cmd.args)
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

/// Install the forge, or adopt the one that runs. Returns the lines to report.
pub fn install(sys: &dyn System, f: &ForgeInstall) -> Result<Vec<String>> {
    let s = f
        .server
        .as_ref()
        .ok_or_else(|| other("no [forge_install.server] in the configuration"))?;
    if sys.env().os != Os::Linux && !sys.dry_run() {
        return Err(other(
            "the forge installs on a Linux host (a systemd service)",
        ));
    }
    root_required(sys)?;
    // Everything that can refuse does so before the first write.
    let ini = PathBuf::from(render::ini_path(s));
    let adopting = sys.exists(&ini);
    if adopting {
        let text = sys.read_to_string(&ini).map_err(io_at(&ini))?;
        let differs = adopt::problems(&text, f, s);
        if !differs.is_empty() {
            return Err(other(format!(
                "{} exists and is not what [forge_install] describes; the install never rewrites it. \
                 Change the configuration or the file: {}",
                ini.display(),
                differs.join("; ")
            )));
        }
    }
    executables_are_roots(sys, f, s)?;
    let mut out = Vec::new();
    let data = Path::new(&s.data_dir);
    // The service account: no login, its home is the data directory.
    if service_uid(sys, s).is_none() {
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
    let tokens = PathBuf::from(render::tokens_dir(s));
    if adopting {
        // The layout is the owner's (a custom database or repository root stays where it is).
        sys.mkdir(&tokens).map_err(io_at(&tokens))?;
        chown(sys, s, &tokens, true)?;
        out.push(format!("{}: adopted, not rewritten", ini.display()));
    } else {
        for d in ["data", "repos", "tokens", "custom/conf", "log"] {
            sys.mkdir(&data.join(d)).map_err(io_at(&data.join(d)))?;
        }
        chown(sys, s, data, false)?;
        for d in ["data", "repos", "tokens", "custom", "log"] {
            chown(sys, s, &data.join(d), true)?;
        }
        sys.chmod(data, 0o750).map_err(io_at(data))?;
    }
    // The releases are root's, apart from the service's data.
    let bin = bin_dir(f, s);
    sys.mkdir(&bin).map_err(io_at(&bin))?;
    run_ok(
        sys,
        &Cmd::new("chown").args(["root:root", &bin.display().to_string()]),
    )?;
    sys.chmod(&bin, 0o755).map_err(io_at(&bin))?;
    let release = fetch_release(sys, f, s, &f.version)?;
    let before = preserve_current(sys, f, s)?;
    let relinked = before.as_deref() != Some(release.as_path());
    if relinked {
        link_binary(sys, f, &release)?;
    }
    if !adopting {
        let text = render::app_ini(f, s, &new_secrets(sys, f, s)?)
            .ok_or_else(|| other("[forge_install.server] listen is not host:port"))?;
        sys.write(&ini, text.as_bytes(), 0o640)
            .map_err(io_at(&ini))?;
        chown(sys, s, &ini, false)?;
    }
    let unit = render::unit_path(f, s);
    let also = if adopting {
        adopt::writable_paths(&sys.read_to_string(&ini).map_err(io_at(&ini))?, s)
    } else {
        Vec::new()
    };
    let unit_text = render::systemd_unit(f, s, &also);
    let unit_changed = sys.read_to_string(&unit).ok().as_deref() != Some(unit_text.as_str());
    if unit_changed {
        sys.write(&unit, unit_text.as_bytes(), 0o644)
            .map_err(io_at(&unit))?;
    }
    // Create or migrate the database before the first start, as the service user.
    run_ok(sys, &as_user(s, product_cmd(f, s, &["migrate"])))?;
    run_ok(sys, &Cmd::new("systemctl").arg("daemon-reload"))?;
    let name = render::unit_name(f);
    run_ok(sys, &Cmd::new("systemctl").args(["enable", "--now", &name]))?;
    if adopting && (relinked || unit_changed) {
        // A running service keeps the binary and the unit it started with.
        run_ok(sys, &Cmd::new("systemctl").args(["restart", &name]))?;
    }
    wait_listening(sys, s)?;
    out.push(format!("{} is running on {}", f.product, s.listen));
    out.extend(owner_account(sys, f, s)?);
    out.push(format!(
        "next: as {}, `hgl-ai forge provision`; then `hgl-ai doctor`",
        s.run_user
    ));
    Ok(out)
}

/// A name for a token that no earlier attempt used: a run stopped between the forge making
/// a token and the file holding it leaves one nobody can read, and the next run makes another.
fn nonce() -> String {
    crate::token::generate()
        .map(|t| t.chars().take(8).collect())
        .unwrap_or_else(|_| "00000000".into())
}

/// The owner's administrator account and its token, made once.
fn owner_account(sys: &dyn System, f: &ForgeInstall, s: &ForgeServer) -> Result<Vec<String>> {
    let file = PathBuf::from(&s.admin_token_file);
    if sys.exists(&file) {
        return Ok(vec![format!("owner token: {} present", file.display())]);
    }
    if sys.dry_run() {
        return Ok(vec![format!(
            "owner {}: the administrator account and its token would be made",
            f.owner()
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
        .any(|l| l.split_whitespace().any(|w| w == f.owner()));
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
                        f.owner(),
                        "--email",
                        &format!("{}@users.invalid", f.owner()),
                        "--random-password",
                        "--must-change-password=false",
                    ],
                ),
            ),
        )?;
    }
    let token_name = format!("hgl-ai-admin-{}", nonce());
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
                    f.owner(),
                    "--token-name",
                    &token_name,
                    "--scopes",
                    "all",
                    "--raw",
                ],
            ),
        ),
    )?;
    let token = token_from_output(&made.stdout)
        .ok_or_else(|| other("the owner's token: the forge's output was not a token"))?;
    sys.write(&file, format!("{token}\n").as_bytes(), 0o600)
        .map_err(io_at(&file))?;
    chown(sys, s, &file, false)?;
    Ok(vec![format!(
        "owner {} is the administrator; its token is in {} (mode 0600)",
        f.owner(),
        file.display()
    )])
}

/// What an upgrade to `to` needs to hold: the same LTS line (a new line is the owner's
/// decision) and a version newer than the installed one.
pub fn upgrade_allowed(f: &ForgeInstall, to: &str) -> Result<()> {
    let new = parse_version(to).ok_or_else(|| other(format!("`{to}` is not MAJOR.MINOR.PATCH")))?;
    let old =
        parse_version(&f.version).ok_or_else(|| other("[forge_install] version is invalid"))?;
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

/// Switch to `release` and start the service; `Ok` only when it answers.
fn switch_and_start(
    sys: &dyn System,
    f: &ForgeInstall,
    s: &ForgeServer,
    release: &Path,
    unit: &str,
) -> Result<()> {
    link_binary(sys, f, release)?;
    run_ok(sys, &Cmd::new("systemctl").args(["start", unit]))?;
    wait_listening(sys, s)
}

/// Upgrade to `to`: fetch and verify it, keep what runs now where a rollback can find it, dump
/// the forge, stop it, switch the binary, start it. Any failure after the stop puts the previous
/// binary back, starts it and checks that it answers; the error says whether that worked. The
/// caller records the new version in `[forge_install]` when the upgrade succeeded.
pub fn upgrade(sys: &dyn System, f: &ForgeInstall, to: &str) -> Result<Vec<String>> {
    let s = f
        .server
        .as_ref()
        .ok_or_else(|| other("no [forge_install.server] in the configuration"))?;
    upgrade_allowed(f, to)?;
    root_required(sys)?;
    executables_are_roots(sys, f, s)?;
    let mut out = Vec::new();
    let release = fetch_release(sys, f, s, to)?;
    // The rollback target exists before the service stops, or nothing stops.
    let previous = preserve_current(sys, f, s)?;
    if !sys.dry_run() && !previous.as_deref().is_some_and(|p| sys.exists(p)) {
        return Err(other(format!(
            "no installed {} to go back to; run `hgl-ai forge install` first",
            f.product
        )));
    }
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
    let unit = render::unit_name(f);
    run_ok(sys, &Cmd::new("systemctl").args(["stop", &unit]))?;
    if let Err(e) = switch_and_start(sys, f, s, &release, &unit) {
        let back = previous
            .as_deref()
            .map(|prev| switch_and_start(sys, f, s, prev, &unit));
        return Err(other(match back {
            Some(Ok(())) => format!(
                "{e}; the previous binary is back and answers (the dump {} holds the data before the upgrade)",
                dump.display()
            ),
            Some(Err(r)) => format!(
                "{e}; ROLLBACK FAILED ({r}): the service may be stopped; the previous binary is {}, \
                 the dump {} holds the data",
                previous
                    .as_deref()
                    .map_or_else(String::new, |p| p.display().to_string()),
                dump.display()
            ),
            None => format!("{e}; there was no previous binary to go back to"),
        }));
    }
    out.push(format!(
        "{} {} is running; record it with [forge_install] version = \"{to}\"",
        f.product,
        version_text(parse_version(to).unwrap_or_default())
    ));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::Output;
    use crate::sys::fake::Fake;

    /// `data` and `bin` under `dir`; the binary's link in `dir/links`.
    fn forge(dir: &Path) -> ForgeInstall {
        toml::from_str(&format!(
            r#"
product = "forgejo"
lts_line = "15"
version = "15.0.12"
url = "https://forge.example"
owner = "fleet"
repos = ["one"]
binary = "{d}/links/forgejo"
[server]
listen = "127.0.0.1:3000"
run_user = "forgejo"
data_dir = "{d}/data"
bin_dir = "{d}/bin"
download_base = "https://dl.example/dl"
releases_url = "https://dl.example/releases"
admin_token_file = "{d}/data/admin.token"
unit_dir = "{d}/units"
"#,
            d = dir.display()
        ))
        .unwrap()
    }

    /// A host that answers `id -u` as root, has no service user yet unless `service_uid` says
    /// which it is, and downloads `body` whose hash is published as `hash`.
    fn host_with(dir: &Path, body: &'static [u8], hash: String, service_uid: Option<u32>) -> Fake {
        let sys = Fake::new(dir, Os::Linux);
        std::fs::create_dir_all(dir.join("links")).unwrap();
        let root = dir.to_path_buf();
        sys.on(move |c| {
            let line = c.line();
            if line == "id -u" {
                return Output::success("0\n");
            }
            if line.starts_with("id -u forgejo") {
                return match service_uid {
                    Some(u) => Output::success(format!("{u}\n")),
                    None => Output::failure(1, "no such user"),
                };
            }
            if line == "uname -m" {
                return Output::success("x86_64\n");
            }
            if line.starts_with("readlink") {
                return match std::fs::canonicalize(c.args.last().unwrap()) {
                    Ok(p) => Output::success(format!("{}\n", p.display())),
                    Err(_) => Output::success(""),
                };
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

    fn host(dir: &Path, body: &'static [u8], hash: String) -> Fake {
        host_with(dir, body, hash, None)
    }

    fn sha(body: &[u8], version: &str) -> String {
        format!(
            "{}  forgejo-{version}-linux-amd64\n",
            hex::encode(Sha256::digest(body))
        )
    }

    fn ini_path(dir: &Path) -> PathBuf {
        dir.join("data/custom/conf/app.ini")
    }

    #[test]
    fn a_fresh_host_gets_a_user_a_verified_binary_secrets_ini_unit_and_a_start() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let sys = host(dir.path(), b"binary", sha(b"binary", "15.0.12"));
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
        let bin = dir.path().join("bin/forgejo-15.0.12");
        assert_eq!(sys.read(&bin).unwrap(), b"binary");
        assert_eq!(sys.mode(&bin).unwrap(), 0o755);
        let bin_dir_text = format!("{}/bin", dir.path().display());
        assert!(
            runs.iter()
                .filter(|r| r.contains("forgejo:forgejo"))
                .all(|r| !r.contains(&bin_dir_text)),
            "the releases are not the service's: {runs:#?}"
        );
        assert!(
            runs.iter()
                .any(|r| r == &format!("chown root:root {bin_dir_text}")),
            "{runs:#?}"
        );
        let ini = sys.read_to_string(&ini_path(dir.path())).unwrap();
        assert!(ini.contains("SECRET_KEY = generatedsecret"));
        assert_eq!(sys.mode(&ini_path(dir.path())).unwrap(), 0o640);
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
        let sys = host(dir.path(), b"tampered", sha(b"binary", "15.0.12"));
        let e = install(&sys, &f).unwrap_err().to_string();
        assert!(e.contains("is not the published"), "{e}");
        assert!(!dir.path().join("bin/forgejo-15.0.12").exists());
        assert!(!dir.path().join("bin/staging-15.0.12").exists());
        assert!(sys.runs().iter().all(|r| !r.contains("enable --now")));
    }

    #[test]
    fn a_release_that_changed_after_it_was_installed_is_refused_not_trusted() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let sys = host(dir.path(), b"binary", sha(b"binary", "15.0.12"));
        install(&sys, &f).unwrap();
        let bin = dir.path().join("bin/forgejo-15.0.12");
        std::fs::write(&bin, b"replaced").unwrap();
        let e = install(&sys, &f).unwrap_err().to_string();
        assert!(e.contains("not the release recorded"), "{e}");
        // And a release with no record at all is not taken on trust either.
        std::fs::remove_file(sidecar(&bin)).unwrap();
        let e = install(&sys, &f).unwrap_err().to_string();
        assert!(e.contains("not the release recorded"), "{e}");
    }

    #[test]
    fn a_second_install_keeps_the_secrets_and_the_owner_token() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let sys = host(dir.path(), b"binary", sha(b"binary", "15.0.12"));
        install(&sys, &f).unwrap();
        let ini_before = std::fs::read(ini_path(dir.path())).unwrap();
        let before = sys.runs().len();
        install(&sys, &f).unwrap();
        let after: Vec<_> = sys.runs()[before..].to_vec();
        assert!(
            after.iter().all(|r| !r.contains("generate secret")
                && !r.contains("generate-access-token")
                && !r.contains("curl")),
            "{after:#?}"
        );
        assert_eq!(std::fs::read(ini_path(dir.path())).unwrap(), ini_before);
    }

    /// A running forge: its own app.ini with a custom database and repository root and a secret
    /// held in a file, a regular-file binary, and an admin token.
    fn populated(dir: &Path) -> (ForgeInstall, Fake, Vec<u8>) {
        let f = forge(dir);
        let s = f.server.as_ref().unwrap();
        let sys = host(dir, b"binary", sha(b"binary", "15.0.12"));
        let ini = render::app_ini(
            &f,
            s,
            &Secrets {
                secret_key: "k".into(),
                internal_token: "t".into(),
                jwt_secret: "j".into(),
                lfs_jwt_secret: "l".into(),
            },
        )
        .unwrap()
        .replace(
            &format!("PATH = {}/data/data/forge.db", dir.display()),
            "PATH = /srv/db/forge.db",
        )
        .replace(
            &format!("ROOT = {}/data/repos", dir.display()),
            "ROOT = /srv/git",
        )
        .replace(
            "SECRET_KEY = k",
            "SECRET_KEY_URI = file:/etc/forgejo/secret",
        );
        assert!(ini.contains("/srv/db/forge.db") && ini.contains("/srv/git"));
        std::fs::create_dir_all(dir.join("data/custom/conf")).unwrap();
        std::fs::write(ini_path(dir), &ini).unwrap();
        std::fs::write(dir.join("data/admin.token"), "owner\n").unwrap();
        std::fs::write(dir.join("links/forgejo"), b"the owner's own build").unwrap();
        (f, sys, ini.into_bytes())
    }

    #[test]
    fn a_running_forge_is_adopted_with_its_ini_untouched_and_its_binary_kept_for_rollback() {
        let dir = tempfile::tempdir().unwrap();
        let (f, sys, ini) = populated(dir.path());
        let out = install(&sys, &f).unwrap();
        assert_eq!(
            std::fs::read(ini_path(dir.path())).unwrap(),
            ini,
            "app.ini is not rewritten"
        );
        assert!(
            out.iter().any(|l| l.contains("adopted, not rewritten")),
            "{out:?}"
        );
        let runs = sys.runs();
        assert!(
            runs.iter().all(|r| !r.contains("generate secret")),
            "{runs:#?}"
        );
        assert!(
            runs.iter()
                .filter(|r| r.contains("forgejo:forgejo"))
                .all(|r| r.ends_with("/data/tokens")),
            "only tokens is the service's to take over: {runs:#?}"
        );
        assert!(
            runs.iter()
                .any(|r| r.starts_with("install -m 0755 -o root -g root ")
                    && r.ends_with("bin/forgejo-previous")),
            "the owner's binary is kept: {runs:#?}"
        );
        // The unit lets the service write the paths the file names outside its data directory.
        let unit = std::fs::read_to_string(dir.path().join("units/forgejo.service")).unwrap();
        assert!(unit.contains("/srv/db /srv/git\n"), "{unit}");
        // The restart picks up the binary and the unit.
        assert!(
            runs.iter()
                .any(|r| r == "systemctl restart forgejo.service"),
            "{runs:#?}"
        );
    }

    #[test]
    fn an_ini_the_configuration_does_not_describe_stops_the_install_before_any_write() {
        let dir = tempfile::tempdir().unwrap();
        let (f, sys, ini) = populated(dir.path());
        let changed = String::from_utf8(ini)
            .unwrap()
            .replace("HTTP_PORT = 3000", "HTTP_PORT = 8080");
        std::fs::write(ini_path(dir.path()), &changed).unwrap();
        let e = install(&sys, &f).unwrap_err().to_string();
        assert!(
            e.contains("HTTP_PORT") && e.contains("never rewrites"),
            "{e}"
        );
        assert!(sys.runs().is_empty(), "{:?}", sys.runs());
        assert!(!dir.path().join("bin").exists());
        assert_eq!(
            std::fs::read_to_string(ini_path(dir.path())).unwrap(),
            changed
        );
    }

    #[test]
    fn a_service_owned_parent_of_what_it_runs_is_refused_before_any_write() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        // The service user is whoever owns the directories the test made.
        let me = Fake::new(dir.path(), Os::Linux)
            .owner_uid(dir.path())
            .unwrap();
        let sys = host_with(dir.path(), b"binary", sha(b"binary", "15.0.12"), Some(me));
        let e = install(&sys, &f).unwrap_err().to_string();
        assert!(e.contains("belongs to forgejo"), "{e}");
        assert!(sys.runs().is_empty(), "{:?}", sys.runs());
    }

    #[test]
    fn a_world_writable_release_directory_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let sys = host_with(dir.path(), b"binary", sha(b"binary", "15.0.12"), Some(4242));
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::set_permissions(&bin, std::os::unix::fs::PermissionsExt::from_mode(0o777))
            .unwrap();
        let e = install(&sys, &f).unwrap_err().to_string();
        assert!(e.contains("group- or world-writable"), "{e}");
        assert!(sys.runs().is_empty());
    }

    #[test]
    fn the_owner_token_is_issued_again_under_a_new_name_after_an_interrupted_issuance() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let sys = host(dir.path(), b"binary", sha(b"binary", "15.0.12"));
        install(&sys, &f).unwrap();
        // The forge made the token and the file never got it.
        std::fs::remove_file(dir.path().join("data/admin.token")).unwrap();
        install(&sys, &f).unwrap();
        let names: Vec<String> = sys
            .runs()
            .iter()
            .filter(|r| r.contains("generate-access-token"))
            .map(|r| {
                let w: Vec<&str> = r.split_whitespace().collect();
                w[w.iter().position(|x| *x == "--token-name").unwrap() + 1].to_string()
            })
            .collect();
        assert_eq!(names.len(), 2, "{names:?}");
        assert_ne!(
            names[0], names[1],
            "a repeated name is refused by the forge"
        );
        assert!(dir.path().join("data/admin.token").exists());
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

    /// An installed 15.0.12 that an upgrade to 15.0.13 starts from; commands whose line contains
    /// `fail` fail (only the first one with `fail_once`).
    fn upgradable(dir: &Path, fail: &'static str, fail_once: bool) -> (ForgeInstall, Fake) {
        let f = forge(dir);
        let body: &'static [u8] = b"newer";
        let old = dir.join("bin/forgejo-15.0.12");
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::write(&old, b"old").unwrap();
        let sys = Fake::new(dir, Os::Linux);
        std::fs::create_dir_all(dir.join("links")).unwrap();
        std::fs::write(dir.join("links/forgejo"), b"link").unwrap();
        let root = dir.to_path_buf();
        let hash = sha(body, "15.0.13");
        let tripped = std::cell::Cell::new(false);
        let old_s = std::fs::canonicalize(&old).unwrap().display().to_string();
        sys.on(move |c| {
            let line = c.line();
            if !fail.is_empty() && line.contains(fail) && !(fail_once && tripped.replace(true)) {
                return Output::failure(1, "boom");
            }
            if line == "id -u" {
                return Output::success("0\n");
            }
            if line.starts_with("id -u forgejo") {
                return Output::success("4242\n");
            }
            if line == "uname -m" {
                return Output::success("x86_64\n");
            }
            if line.starts_with("readlink") {
                return Output::success(format!("{old_s}\n"));
            }
            if line.starts_with("curl") {
                let to = c.args[c.args.iter().position(|a| a == "--output").unwrap() + 1].clone();
                let data: &[u8] = if c.args.last().unwrap().ends_with(".sha256") {
                    hash.as_bytes()
                } else {
                    body
                };
                assert!(Path::new(&to).starts_with(&root));
                std::fs::write(&to, data).unwrap();
            }
            Output::success("")
        });
        (f, sys)
    }

    #[test]
    fn an_upgrade_dumps_stops_switches_and_starts_in_that_order() {
        let dir = tempfile::tempdir().unwrap();
        let (f, sys) = upgradable(dir.path(), "", false);
        let out = upgrade(&sys, &f, "15.0.13").unwrap();
        let runs = sys.runs();
        let at = |needle: &str| runs.iter().position(|r| r.contains(needle)).unwrap();
        assert!(at("curl") < at(" dump "));
        assert!(at(" dump ") < at("systemctl stop forgejo.service"));
        assert!(at("systemctl stop") < at("mv -T"));
        assert!(at("mv -T") < at("systemctl start forgejo.service"));
        assert!(
            out.iter()
                .any(|l| l.contains("[forge_install] version = \"15.0.13\""))
        );
        assert!(dir.path().join("bin/forgejo-15.0.13").exists());
    }

    #[test]
    fn a_failure_after_the_stop_goes_back_and_says_it_was_verified() {
        let dir = tempfile::tempdir().unwrap();
        // The first switch to the new binary fails; the rollback's succeeds.
        let (f, sys) = upgradable(dir.path(), "mv -T", true);
        let e = upgrade(&sys, &f, "15.0.13").unwrap_err().to_string();
        assert!(e.contains("previous binary is back and answers"), "{e}");
        let runs = sys.runs();
        let stop = runs
            .iter()
            .position(|r| r.contains("systemctl stop"))
            .unwrap();
        assert!(
            runs[stop..]
                .iter()
                .any(|r| r.starts_with("ln -sfn") && r.contains("bin/forgejo-15.0.12 ")),
            "the old binary is linked back: {runs:#?}"
        );
        assert!(
            runs.last().unwrap().contains("systemctl start"),
            "{runs:#?}"
        );
    }

    #[test]
    fn a_rollback_that_fails_is_reported_as_failed_not_as_done() {
        let dir = tempfile::tempdir().unwrap();
        // Every start fails: the new service does not come up and neither does the old.
        let (f, sys) = upgradable(dir.path(), "systemctl start", false);
        let e = upgrade(&sys, &f, "15.0.13").unwrap_err().to_string();
        assert!(e.contains("ROLLBACK FAILED"), "{e}");
        assert!(!e.contains("is back and answers"), "{e}");
    }

    #[test]
    fn an_upgrade_with_nothing_to_go_back_to_stops_before_stopping_the_service() {
        let dir = tempfile::tempdir().unwrap();
        let (f, sys) = upgradable(dir.path(), "", false);
        std::fs::remove_file(dir.path().join("links/forgejo")).unwrap();
        let e = upgrade(&sys, &f, "15.0.13").unwrap_err().to_string();
        assert!(e.contains("no installed forgejo to go back to"), "{e}");
        assert!(sys.runs().iter().all(|r| !r.contains("systemctl stop")));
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
