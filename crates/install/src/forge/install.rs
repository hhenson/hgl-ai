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

/// Who may own the directories above what the service runs, and where the walk stops.
#[derive(Clone)]
struct Trust {
    uid: u32,
    floor: Option<PathBuf>,
}

#[cfg(test)]
thread_local! {
    /// A test's stand-in for root: the user that made its directories, and the directory
    /// above which nothing is looked at.
    static TEST_TRUST: std::cell::RefCell<Option<Trust>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn set_test_trust(uid: u32, floor: &Path) {
    TEST_TRUST.with(|t| {
        *t.borrow_mut() = Some(Trust {
            uid,
            floor: Some(floor.to_path_buf()),
        });
    });
}

fn trust() -> Trust {
    #[cfg(test)]
    if let Some(t) = TEST_TRUST.with(|t| t.borrow().clone()) {
        return t;
    }
    Trust {
        uid: 0,
        floor: None,
    }
}

/// `p` with its links resolved: the nearest existing parent through `readlink -f`, the rest
/// as written. A parent that exists and cannot be resolved is an error.
fn resolved(sys: &dyn System, p: &Path) -> Result<PathBuf> {
    let mut rest = Vec::new();
    let mut cur = p;
    loop {
        if sys.exists(cur) {
            let real = sys
                .canonicalize(cur)
                .map_err(|e| other(format!("cannot resolve {}: {}", cur.display(), e.kind())))?;
            if !real.is_absolute() {
                return Err(other(format!("cannot resolve {}", cur.display())));
            }
            return Ok(rest.iter().rev().fold(real, |acc, c| acc.join(c)));
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                cur = parent;
            }
            _ => return Ok(p.to_path_buf()),
        }
    }
}

/// Whether the entry `p` is there, without following it (a link counts, a dangling one too):
/// absence is `Ok(false)`, and metadata that cannot be read is an error, not an absence.
fn exists_checked(sys: &dyn System, p: &Path) -> Result<bool> {
    sys.entry_exists(p).map_err(|e| {
        other(format!(
            "cannot read the metadata of {}: {}",
            p.display(),
            e.kind()
        ))
    })
}

/// What `p` links to, byte for byte as the kernel would follow it, when it is a link; `None` when
/// it is not one. A link that cannot be read is an error.
fn link_target(sys: &dyn System, p: &Path) -> Result<Option<PathBuf>> {
    match sys.read_link(p) {
        Ok(t) if t.as_os_str().is_empty() => {
            Err(other(format!("{} is an empty link", p.display())))
        }
        Ok(t) => Ok(Some(t)),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => Ok(None),
        Err(e) => Err(other(format!(
            "cannot read the link {}: {}",
            p.display(),
            e.kind()
        ))),
    }
}

/// `dir` is root's and cannot be written by group or others: whoever can write a directory can
/// replace what it holds (a link in it changes where a path leads), and its owner can replace
/// the directory itself. Directories outside a test's floor are not looked at.
fn directory_is_root_controlled(
    sys: &dyn System,
    dir: &Path,
    s: &ForgeServer,
    trust: &Trust,
    service: Option<u32>,
) -> Result<()> {
    if trust.floor.as_deref().is_some_and(|f| !dir.starts_with(f)) {
        return Ok(());
    }
    let owner = sys.owner_uid(dir).map_err(|e| {
        other(format!(
            "cannot read the owner of {}: {}",
            dir.display(),
            e.kind()
        ))
    })?;
    if service == Some(owner) {
        return Err(other(format!(
            "{} belongs to {}: the service could replace what it runs; \
             move bin_dir and binary under root-owned directories",
            dir.display(),
            s.run_user
        )));
    }
    if owner != trust.uid {
        return Err(other(format!(
            "{} belongs to uid {owner}, not root: its owner could replace what it holds",
            dir.display()
        )));
    }
    let mode = sys.mode(dir).map_err(|e| {
        other(format!(
            "cannot read the mode of {}: {}",
            dir.display(),
            e.kind()
        ))
    })?;
    if mode & 0o022 != 0 {
        return Err(other(format!(
            "{} is group- or world-writable; `chmod go-w` it",
            dir.display()
        )));
    }
    Ok(())
}

/// Walk `path` from the root one component at a time, as the kernel does. Every directory
/// passed through is checked, including each one that holds a link and each one a link leads
/// through, however long the chain; a link's target is walked in turn. The first component
/// that does not exist ends the walk (what is missing is made by the install, as root). Returns
/// where the path leads.
fn walk_checked(
    sys: &dyn System,
    path: &Path,
    s: &ForgeServer,
    trust: &Trust,
    service: Option<u32>,
    depth: u32,
) -> Result<PathBuf> {
    if depth > 16 {
        return Err(other(format!(
            "too many links in {}: refusing to follow them",
            path.display()
        )));
    }
    let mut cur = PathBuf::from("/");
    directory_is_root_controlled(sys, &cur, s, trust, service)?;
    let mut parts = path.components().peekable();
    while let Some(c) = parts.next() {
        match c {
            std::path::Component::RootDir | std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                cur.pop();
            }
            std::path::Component::Prefix(_) => return Err(other("unsupported path")),
            std::path::Component::Normal(name) => {
                let next = cur.join(name);
                if !exists_checked(sys, &next)? {
                    let mut rest = next;
                    for c in parts {
                        rest.push(c.as_os_str());
                    }
                    return Ok(rest);
                }
                if let Some(target) = link_target(sys, &next)? {
                    let t = if target.is_absolute() {
                        target
                    } else {
                        cur.join(target)
                    };
                    cur = walk_checked(sys, &t, s, trust, service, depth + 1)?;
                    // A link that leads nowhere is not a path the install can trust.
                    if !exists_checked(sys, &cur)? {
                        return Err(other(format!(
                            "{} is a link to {}, which does not exist",
                            next.display(),
                            cur.display()
                        )));
                    }
                } else {
                    directory_is_root_controlled(sys, &next, s, trust, service)?;
                    cur = next;
                }
            }
        }
    }
    Ok(cur)
}

/// Everything from the root down to `dir`, however its links lead, is root's and not writable by
/// group or others; a path that cannot be walked fails.
fn chain_is_root_controlled(sys: &dyn System, dir: &Path, s: &ForgeServer) -> Result<()> {
    // Where the path leads must be establishable too (later steps compare against it).
    resolved(sys, dir)?;
    walk_checked(sys, dir, s, &trust(), service_uid(sys, s), 0).map(|_| ())
}

/// Nothing the service runs may sit under a directory anyone but root controls: `bin_dir` (the
/// releases and their recorded hashes) and the directory that holds the binary's link, with
/// every parent of either.
fn executables_are_roots(sys: &dyn System, f: &ForgeInstall, s: &ForgeServer) -> Result<()> {
    let link_dir = Path::new(&f.binary)
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    chain_is_root_controlled(sys, &bin_dir(f, s), s)?;
    chain_is_root_controlled(sys, &link_dir, s)?;
    chain_is_root_controlled(sys, Path::new(&s.unit_dir), s)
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

/// A path as a command argument. Commands take text, so a path that is not valid UTF-8 cannot be
/// handed to one without becoming another path (U+FFFD in its place): it is refused, and never
/// altered.
fn utf8_arg(p: &Path) -> Result<String> {
    p.to_str().map(str::to_string).ok_or_else(|| {
        other(format!(
            "{} is not valid UTF-8 and cannot be passed to a command without becoming another path; \
             rename it or move the binary",
            p.display()
        ))
    })
}

/// Where `f.binary` points now, or `f.binary` itself when it is a file; `None` when absent. The
/// path is exactly the one the system resolves, and one a command line cannot carry is an error.
fn current_binary(sys: &dyn System, f: &ForgeInstall) -> Result<Option<PathBuf>> {
    if !sys.exists(Path::new(&f.binary)) {
        return Ok(None);
    }
    match sys.canonicalize(Path::new(&f.binary)) {
        Ok(p) => {
            utf8_arg(&p)?;
            Ok(Some(p))
        }
        Err(_) => Ok(None),
    }
}

/// Keep what runs now where a rollback can find it: a binary that is not one of ours (a regular
/// file the owner installed) is copied into `bin_dir` once, and that copy is the rollback target.
fn preserve_current(
    sys: &dyn System,
    f: &ForgeInstall,
    s: &ForgeServer,
) -> Result<Option<PathBuf>> {
    let Some(cur) = current_binary(sys, f)? else {
        return Ok(None);
    };
    if cur.starts_with(resolved(sys, &bin_dir(f, s))?) {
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
                &utf8_arg(&cur)?,
                &utf8_arg(&keep)?,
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
            .arg(utf8_arg(target)?)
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

/// Where the installer locks are: a file next to the unit file, in `unit_dir` (root's, under
/// checked parents), for the unit; and `data_dir` itself, as a directory, for the INI (which lives
/// under it). The INI's lock does not depend on where a configuration keeps its unit files, so two
/// configurations that name the same INI share it whatever their unit or release directories.
fn installer_lock_paths(f: &ForgeInstall, s: &ForgeServer) -> [PathBuf; 2] {
    let mut paths = [
        Path::new(&s.unit_dir).join(format!(".hgl-ai-{}.lock", render::unit_name(f))),
        PathBuf::from(s.data_dir.trim_end_matches('/')),
    ];
    paths.sort();
    paths
}

/// One install or upgrade at a time per unit and per INI on a host, kept until the guards drop.
/// Two overlapping runs would each decide from what they read and the later could discard what the
/// earlier published; neither `bin_dir` nor `unit_dir` is part of the INI's identity, so two
/// configurations that differ only in them cannot both decide that the same INI is fresh.
fn installer_lock(
    sys: &dyn System,
    f: &ForgeInstall,
    s: &ForgeServer,
) -> Result<Vec<Box<dyn std::any::Any>>> {
    let mut guards = Vec::new();
    for path in installer_lock_paths(f, s) {
        guards.push(sys.lock_exclusive(&path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::WouldBlock {
                other("another `forge install` or `forge upgrade` is running for this unit or this INI")
            } else {
                io_at(&path)(e)
            }
        })?);
    }
    Ok(guards)
}

/// A directory the install needs to exist before it can lock: made when absent (and given its
/// mode then, as there is nothing to preserve); an existing one is left exactly as it is.
fn ensure_new_dir(sys: &dyn System, dir: &Path) -> Result<()> {
    if sys.exists(dir) {
        return Ok(());
    }
    sys.mkdir(dir).map_err(io_at(dir))?;
    sys.chmod(dir, 0o755).map_err(io_at(dir))
}

/// The marker that says the running service has not been restarted onto the files on disk: it
/// is written before the binary link or the unit changes and removed once the restarted
/// service answers as the release, so a run stopped between the two is finished by the next.
fn restart_marker(f: &ForgeInstall, s: &ForgeServer) -> PathBuf {
    bin_dir(f, s).join(".restart-pending")
}

/// The words of a command line as systemd splits them: white space separates, single and double
/// quotes group, and a backslash escapes (inside quotes of either kind and outside): `\a \b \f \n
/// \r \t \v \s \\ \" \'`, `\xNN`, `\NNN` (octal), `\uNNNN` and `\UNNNNNNNN`. `None` when quoting is
/// unbalanced, an escape is not one of those, a word is not UTF-8 or holds a NUL, or a lone `;`
/// separates a second command: the command cannot be established.
fn exec_words(v: &str) -> Option<Vec<String>> {
    fn hex(chars: &mut std::str::Chars<'_>, n: usize) -> Option<u32> {
        let mut x = 0u32;
        for _ in 0..n {
            x = x.checked_mul(16)? + chars.next()?.to_digit(16)?;
        }
        Some(x)
    }
    let mut words: Vec<Vec<u8>> = Vec::new();
    let mut cur: Vec<u8> = Vec::new();
    let mut have = false;
    let mut quote: Option<char> = None;
    let mut chars = v.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (None, c) if c.is_whitespace() => {
                if have {
                    words.push(std::mem::take(&mut cur));
                    have = false;
                }
            }
            (None, '"' | '\'') => {
                quote = Some(c);
                have = true;
            }
            (Some(q), c) if c == q => quote = None,
            (_, '\\') => {
                have = true;
                let e = chars.next()?;
                match e {
                    'a' => cur.push(7),
                    'b' => cur.push(8),
                    'f' => cur.push(12),
                    'n' => cur.push(10),
                    'r' => cur.push(13),
                    't' => cur.push(9),
                    'v' => cur.push(11),
                    's' => cur.push(b' '),
                    '\\' | '"' | '\'' => cur.push(e as u8),
                    'x' => cur.push(u8::try_from(hex(&mut chars, 2)?).ok()?),
                    '0'..='7' => {
                        let mut n = e.to_digit(8)?;
                        for _ in 0..2 {
                            n = n * 8 + chars.next()?.to_digit(8)?;
                        }
                        cur.push(u8::try_from(n).ok()?);
                    }
                    'u' | 'U' => {
                        let ch = char::from_u32(hex(&mut chars, if e == 'u' { 4 } else { 8 })?)?;
                        let mut buf = [0u8; 4];
                        cur.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                    }
                    _ => return None,
                }
            }
            (_, c) => {
                let mut buf = [0u8; 4];
                cur.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                have = true;
            }
        }
    }
    if quote.is_some() {
        return None;
    }
    if have {
        words.push(cur);
    }
    let words = words
        .into_iter()
        .map(|w| String::from_utf8(w).ok().filter(|w| !w.contains('\0')))
        .collect::<Option<Vec<_>>>()?;
    (!words.iter().any(|w| w == ";")).then_some(words)
}

/// `--config <path>` among a command's words; the last one wins, as the forge reads its flags. A
/// path that holds a specifier (`%`) or a variable (`$`) is not a path the install can compare:
/// `None`, which every caller treats as "cannot be established".
fn config_from_words(words: &[String]) -> Option<String> {
    let mut found = None;
    let mut it = words.iter();
    while let Some(w) = it.next() {
        if matches!(w.as_str(), "--config" | "-c") {
            found = it.next().cloned();
        } else if let Some(v) = w.strip_prefix("--config=") {
            found = Some(v.to_string());
        }
    }
    found.filter(|p| !p.is_empty() && !p.contains(['%', '$']))
}

/// `--config <path>` among a command line's words, as split on white space.
fn config_arg(words: &[&str]) -> Option<String> {
    config_from_words(&words.iter().map(|w| w.to_string()).collect::<Vec<_>>())
}

/// `--config <path>` of the effective `ExecStart` of a unit's text, files and drop-ins in order,
/// read as systemd reads them: only `[Service]` counts, a key may have white space before and
/// after its `=`, a backslash at the end of a line continues it, `#` and `;` start comment
/// lines, an empty `ExecStart=` clears the commands before it, and a command's prefix
/// characters (`@-:+!`) are not part of it (`@` also names an argv[0] that is not the program).
/// `None` when any of that cannot be established.
fn unit_config_path(unit_text: &str) -> Option<String> {
    // Logical lines: a backslash that ends a line joins the next line (as one space, the next
    // line's own white space kept). A comment line that ends in a backslash, a comment line inside
    // a continuation, and a continuation that ends the text are read differently by different
    // systemd versions: refused.
    let mut logical: Vec<String> = Vec::new();
    let mut carry: Option<String> = None;
    for raw in unit_text.lines() {
        let comment = raw.trim_start().starts_with(['#', ';']);
        if comment && (raw.ends_with('\\') || carry.is_some()) {
            return None;
        }
        let (text, continues) = match raw.strip_suffix('\\') {
            Some(t) => (t, true),
            None => (raw, false),
        };
        let joined = match carry.take() {
            Some(mut c) => {
                c.push(' ');
                c.push_str(text);
                c
            }
            None => text.to_string(),
        };
        if continues {
            carry = Some(joined);
        } else {
            logical.push(joined);
        }
    }
    if carry.is_some() {
        return None;
    }
    let mut section = String::new();
    let mut commands: Vec<String> = Vec::new();
    for l in logical.iter().map(|l| l.trim()) {
        if l.is_empty() || l.starts_with(['#', ';']) {
            continue;
        }
        if let Some(name) = l.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
            section = name.trim().to_string();
            continue;
        }
        if section != "Service" {
            continue;
        }
        if let Some((key, value)) = l.split_once('=')
            && key.trim() == "ExecStart"
        {
            let v = value.trim();
            if v.is_empty() {
                commands.clear();
            } else {
                commands.push(v.to_string());
            }
        }
    }
    // A service runs one start command. A list of several (a repeated assignment with no reset
    // between) is a unit the manager would not load as a service, and which of them is the
    // forge cannot be established.
    let [command] = <[String; 1]>::try_from(commands).ok()?;
    let prefix_end = command
        .find(|c: char| !"@-:+!".contains(c))
        .unwrap_or(command.len());
    let (prefix, rest) = command.split_at(prefix_end);
    let mut words = exec_words(rest)?;
    if prefix.contains('@') && words.len() >= 2 {
        words.remove(1);
    }
    config_from_words(&words)
}

/// What the service manager has for the forge's unit.
#[derive(Debug, PartialEq, Eq)]
enum UnitState {
    /// Confirmed not loaded.
    Absent,
    /// Loaded: the `--config` of its command as loaded (drop-ins merged) and, when a process is
    /// running, the `--config` that process was started with.
    Loaded {
        config: Option<String>,
        running: Option<Option<String>>,
    },
}

/// Ask the service manager, not the files: `LoadState` says whether the unit is there (a manager
/// that cannot answer is not an absence), `ExecStart` is the command as loaded, and the main
/// process's command line says what it was actually started with.
fn unit_state(sys: &dyn System, f: &ForgeInstall, s: &ForgeServer) -> Result<UnitState> {
    let name = render::unit_name(f);
    let show = |what: &str| -> Result<String> {
        let o = sys
            .query(&Cmd::new(s.manager()).args(["show", "-p", what, "--value", &name]))
            .map_err(|e| {
                other(format!(
                    "cannot ask the service manager ({}) about {name}: {}",
                    s.manager(),
                    e.kind()
                ))
            })?;
        if !o.ok() {
            return Err(other(format!(
                "the service manager ({}) answered {} about {name}: the unit cannot be established",
                s.manager(),
                o.status_text()
            )));
        }
        Ok(o.stdout.trim().to_string())
    };
    match show("LoadState")?.as_str() {
        "not-found" => return Ok(UnitState::Absent),
        "loaded" => {}
        other_state => {
            return Err(other(format!(
                "{name} is {other_state:?} in the service manager: cannot establish what it runs"
            )));
        }
    }
    // `{ path=... ; argv[]=/x web --config /y ; ignore_errors=no ; ... }`
    let exec = show("ExecStart")?;
    // Every command of the list, not the first: more than one cannot be established.
    let mut argvs = exec
        .split("argv[]=")
        .skip(1)
        .map(|rest| rest.split(" ; ").next().unwrap_or_default().to_string());
    let config = match (argvs.next(), argvs.next()) {
        (Some(argv), None) => config_arg(&argv.split_whitespace().collect::<Vec<_>>()),
        _ => None,
    };
    let pid = show("MainPID")?.parse::<u32>().unwrap_or(0);
    let running = if pid > 0 {
        let o = sys
            .query(&Cmd::new("cat").arg(format!("/proc/{pid}/cmdline")))
            .map_err(|e| other(format!("cannot read the running {name}: {}", e.kind())))?;
        if !o.ok() {
            return Err(other(format!(
                "cannot read the command line of the running {name} (process {pid})"
            )));
        }
        let args: Vec<&str> = o.stdout.split('\0').filter(|a| !a.is_empty()).collect();
        Some(config_arg(&args))
    } else {
        None
    };
    Ok(UnitState::Loaded { config, running })
}

/// The unit as it stands on disk with its drop-ins, merged as the manager would (`systemctl cat`,
/// which reads the files, not what is loaded): the `--config` of its last `ExecStart`. `None`
/// when there are no files; an error when the manager cannot say.
fn staged_config(
    sys: &dyn System,
    f: &ForgeInstall,
    s: &ForgeServer,
) -> Result<Option<Option<String>>> {
    let name = render::unit_name(f);
    let o = sys
        .query(&Cmd::new(s.manager()).args(["cat", &name]))
        .map_err(|e| {
            other(format!(
                "cannot ask the service manager to show {name}: {}",
                e.kind()
            ))
        })?;
    if o.ok() {
        return Ok((!o.stdout.trim().is_empty()).then(|| unit_config_path(&o.stdout)));
    }
    if o.stderr.contains("No files found") {
        return Ok(None);
    }
    Err(other(format!(
        "the service manager answered {} when asked for the files of {name}: what is staged cannot be established",
        o.status_text()
    )))
}

/// What the install checks before its first write. Returns whether it adopts a forge that
/// already runs (its `app.ini` exists). It refuses when the service manager cannot say whether
/// the unit exists, when the unit as loaded runs from another configuration file or names none
/// (the forge would then choose one itself), when the running process was started with another,
/// when a unit is installed and its `app.ini` is missing, and when the file differs from the
/// configuration: a forge that exists is never taken for a fresh install.
pub fn adoption_check(sys: &dyn System, f: &ForgeInstall) -> Result<bool> {
    let s = f
        .server
        .as_ref()
        .ok_or_else(|| other("no [forge_install.server] in the configuration"))?;
    let ini = PathBuf::from(render::ini_path(s));
    let adopting = sys.exists(&ini);
    let ours = render::ini_path(s);
    let unit_name = render::unit_name(f);
    let state = match unit_state(sys, f, s) {
        Ok(st) => st,
        // No manager to ask (a dry run on another platform): the unit file is all there is.
        Err(_) if sys.dry_run() => UnitState::Absent,
        Err(e) => return Err(e),
    };
    // A unit file on disk that the manager has not loaded (awaiting a reload) still names a
    // forge. Whether it is there is kept apart from what it says: an unreadable file or one with
    // no `--config` is an installed unit that cannot be established, not an absent one.
    let unit_file = render::unit_path(f, s);
    let present = sys.entry_exists(&unit_file).map_err(|e| {
        other(format!(
            "cannot read the unit file entry {}: {}",
            unit_file.display(),
            e.kind()
        ))
    })?;
    // An entry that is there but cannot be read (a dangling link included) is an installed unit
    // that cannot be established, not an absent one.
    let on_disk: Option<Option<String>> = if present {
        match sys.read_to_string(&unit_file) {
            Ok(t) => Some(unit_config_path(&t)),
            Err(e) => {
                return Err(other(format!(
                    "cannot read the unit file {}: {}; the install will not go on without knowing what is installed",
                    unit_file.display(),
                    e.kind()
                )));
            }
        }
    } else {
        None
    };
    // What is staged: the files on disk with their drop-ins, which a reload would load. It must
    // say what this profile says, or the install stops and leaves it for its author.
    let staged = match staged_config(sys, f, s) {
        Ok(c) => c,
        Err(_) if sys.dry_run() => None,
        Err(e) => return Err(e),
    };
    // A file staged beside a loaded unit is a replacement the install would write over: it must
    // say what the loaded one says, or the install stops and leaves it for its author.
    if let (UnitState::Loaded { .. }, Some(staged)) = (&state, &on_disk) {
        match staged {
            Some(c) if *c == ours => {}
            Some(c) => {
                return Err(other(format!(
                    "the unit file {} staged for {unit_name} runs from {c}, not {ours}; the install will not write over it. \
                     Reload or remove it first",
                    unit_file.display()
                )));
            }
            None => {
                return Err(other(format!(
                    "the unit file {} staged for {unit_name} names no --config; the install will not write over it. \
                     Reload or remove it first",
                    unit_file.display()
                )));
            }
        }
    }
    let installed = match &state {
        UnitState::Absent => staged.clone().or(on_disk).map(|c| (c, None)),
        UnitState::Loaded { config, running } => Some((config.clone(), running.clone())),
    };
    if let Some((config, running)) = installed {
        let Some(runs_from) = config else {
            return Err(other(format!(
                "the installed {unit_name} names no --config in its ExecStart, so the file it runs from \
                 cannot be established; set it with `--config {ours}` or remove the unit"
            )));
        };
        if runs_from != ours {
            return Err(other(format!(
                "the installed {unit_name} runs from {runs_from}, not {ours}; the install will not start a second forge \
                 beside it. Point [forge_install.server] data_dir at that forge, or remove its unit"
            )));
        }
        if let Some(process) = running
            && process.as_deref() != Some(ours.as_str())
        {
            return Err(other(format!(
                "the running {unit_name} was started with {} , not {ours}: it is not the forge this configuration describes",
                process.as_deref().unwrap_or("no --config")
            )));
        }
        if !adopting {
            return Err(other(format!(
                "the installed {unit_name} names {ours} and that file is missing; this is not a fresh install"
            )));
        }
    }
    if let (UnitState::Loaded { .. }, Some(effective)) = (&state, &staged)
        && effective.as_deref() != Some(ours.as_str())
    {
        return Err(other(format!(
            "the unit files of {unit_name} with their drop-ins, as a reload would load them, run from {}, not {ours}; \
             the install will not write over what is pending. Reload or remove it first",
            effective.as_deref().unwrap_or("no --config")
        )));
    }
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
    Ok(adopting)
}

/// The service's main process runs `expected`: the identity of the executable, not whether a
/// port accepts.
fn verify_running(sys: &dyn System, s: &ForgeServer, unit: &str, expected: &Path) -> Result<()> {
    if sys.dry_run() {
        return Ok(());
    }
    let pid = sys
        .query(&Cmd::new(s.manager()).args(["show", "-p", "MainPID", "--value", unit]))
        .ok()
        .and_then(|o| o.stdout.trim().parse::<u32>().ok())
        .filter(|p| *p > 0)
        .ok_or_else(|| other(format!("{unit} has no running main process")))?;
    let running = sys
        .canonicalize(Path::new(&format!("/proc/{pid}/exe")))
        .ok();
    let want = sys.canonicalize(expected).ok();
    match (running, want) {
        (Some(r), Some(w)) if r == w => Ok(()),
        (r, w) => Err(other(format!(
            "{unit} runs {}, not {}",
            r.map_or_else(
                || "an unreadable executable".into(),
                |p| p.display().to_string()
            ),
            w.unwrap_or_else(|| expected.to_path_buf()).display()
        ))),
    }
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
    // Everything that can refuse does so before the first write. The only writes before the lock
    // are the unit and data directories the locks live in, and only when one is absent; an existing directory
    // is not touched until the lock is held and the preflight has passed.
    let ini = PathBuf::from(render::ini_path(s));
    executables_are_roots(sys, f, s)?;
    ensure_new_dir(sys, Path::new(&s.unit_dir))?;
    ensure_new_dir(sys, Path::new(&s.data_dir))?;
    // One installer at a time, and the decision whether this host is fresh or adopted is made
    // under the lock, not before it: an installer that waited must see what the first one made.
    let _lock = installer_lock(sys, f, s)?;
    let adopting = adoption_check(sys, f)?;
    // The binary that runs now must be representable as a command argument before anything
    // is changed.
    current_binary(sys, f)?;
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
    // The releases are root's, apart from the service's data. Only now, with the lock held and
    // the preflight passed, is the release directory made or its mode set.
    let bin = bin_dir(f, s);
    sys.mkdir(&bin).map_err(io_at(&bin))?;
    run_ok(
        sys,
        &Cmd::new("chown").args(["root:root", &bin.display().to_string()]),
    )?;
    sys.chmod(&bin, 0o755).map_err(io_at(&bin))?;
    let release = fetch_release(sys, f, s, &f.version)?;
    let before = preserve_current(sys, f, s)?;
    let relinked = before.as_deref() != Some(resolved(sys, &release)?.as_path());
    let unit = render::unit_path(f, s);
    let also = if adopting {
        adopt::writable_paths(&sys.read_to_string(&ini).map_err(io_at(&ini))?, s)
    } else {
        Vec::new()
    };
    let unit_text = render::systemd_unit(f, s, &also);
    let unit_changed = sys.read_to_string(&unit).ok().as_deref() != Some(unit_text.as_str());
    // A forge that runs keeps the binary and the unit it started with until it is restarted: the
    // marker is written first, so a run stopped after the files changed still restarts it.
    let marker = restart_marker(f, s);
    if adopting && (relinked || unit_changed) {
        sys.write(
            &marker,
            b"restart the service onto the installed files\n",
            0o644,
        )
        .map_err(io_at(&marker))?;
    }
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
    if unit_changed {
        sys.write(&unit, unit_text.as_bytes(), 0o644)
            .map_err(io_at(&unit))?;
    }
    // Create or migrate the database before the first start, as the service user.
    run_ok(sys, &as_user(s, product_cmd(f, s, &["migrate"])))?;
    run_ok(sys, &Cmd::new(s.manager()).arg("daemon-reload"))?;
    let name = render::unit_name(f);
    run_ok(sys, &Cmd::new(s.manager()).args(["enable", "--now", &name]))?;
    if sys.exists(&marker) {
        run_ok(sys, &Cmd::new(s.manager()).args(["restart", &name]))?;
    }
    wait_listening(sys, s)?;
    verify_running(sys, s, &name, &release)?;
    if sys.exists(&marker) {
        sys.remove_file(&marker).map_err(io_at(&marker))?;
    }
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

/// The service user's numeric group id.
fn service_gid(sys: &dyn System, s: &ForgeServer) -> Option<u32> {
    sys.query(&Cmd::new("id").args(["-g", &s.run_user]))
        .ok()
        .filter(|o| o.ok())
        .and_then(|o| o.stdout.trim().parse().ok())
}

/// The token file becomes the service user's, mode 0600, through its open descriptor: it must be
/// one regular file under `data_dir` that no link was followed to reach. The service user owns
/// that directory and can put anything at the name between two runs.
fn hand_over_token(sys: &dyn System, s: &ForgeServer, file: &Path) -> Result<()> {
    let data = Path::new(&s.data_dir);
    let rel = file.strip_prefix(data).map_err(|_| {
        other(format!(
            "{} is not under data_dir {}",
            file.display(),
            data.display()
        ))
    })?;
    let (Some(uid), Some(gid)) = (service_uid(sys, s), service_gid(sys, s)) else {
        if sys.dry_run() {
            return Ok(());
        }
        return Err(other(format!("cannot tell the ids of {}", s.run_user)));
    };
    sys.hand_over_file(data, rel, 0o600, uid, gid)
        .map_err(io_at(file))
}

/// The token file is created, filled, and handed to the service user on one open descriptor
/// (`O_CREAT|O_EXCL`, no link followed, beneath `data_dir`), never by pathname: the service user
/// owns the directory and could swap what a name means between two calls.
fn create_token_file(sys: &dyn System, s: &ForgeServer, file: &Path, token: &str) -> Result<()> {
    let data = Path::new(&s.data_dir);
    let rel = file.strip_prefix(data).map_err(|_| {
        other(format!(
            "{} is not under data_dir {}",
            file.display(),
            data.display()
        ))
    })?;
    let (Some(uid), Some(gid)) = (service_uid(sys, s), service_gid(sys, s)) else {
        return Err(other(format!("cannot tell the ids of {}", s.run_user)));
    };
    sys.create_secret_file(data, rel, format!("{token}\n").as_bytes(), 0o600, uid, gid)
        .map_err(io_at(file))
}

/// The owner's administrator account and its token, made once.
fn owner_account(sys: &dyn System, f: &ForgeInstall, s: &ForgeServer) -> Result<Vec<String>> {
    let file = PathBuf::from(&s.admin_token_file);
    let data = Path::new(&s.data_dir);
    let rel = file.strip_prefix(data).map_err(|_| {
        other(format!(
            "{} is not under data_dir {}",
            file.display(),
            data.display()
        ))
    })?;
    // What is at the name is looked at through a descriptor: opened without blocking and
    // without following a link beneath `data_dir`, checked to be one regular file, and read
    // within a bound. Anything else (a link, a FIFO, a directory, a second name) is refused as it
    // is: it is not ours to read, replace or remove by pathname.
    match sys.read_secret_file(data, rel, 512) {
        Ok(Some(bytes)) => {
            let whole = String::from_utf8(bytes)
                .ok()
                .and_then(|t| token_from_output(&t))
                .is_some();
            if whole {
                // A run stopped after the file was made and before it was handed to the
                // service user left it unreadable by provisioning: the hand-over is repeated
                // every time.
                hand_over_token(sys, s, &file)?;
                return Ok(vec![format!("owner token: {} present", file.display())]);
            }
            // Made and never filled (a run stopped between the two): not a token. It goes, by
            // its verified parent, and a new one is issued.
            sys.remove_secret_file(data, rel).map_err(io_at(&file))?;
        }
        Ok(None) => {}
        Err(e) => {
            return Err(other(format!(
                "{} is not a plain file the install can read ({}): remove or move it, then run again",
                file.display(),
                e
            )));
        }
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
    create_token_file(sys, s, &file, &token)?;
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

/// Switch to `release` and restart the service; `Ok` only when it answers and the process that
/// answers is that executable. A restart, not a start: a process the previous attempt left
/// running is replaced, not kept.
fn switch_and_start(
    sys: &dyn System,
    f: &ForgeInstall,
    s: &ForgeServer,
    release: &Path,
    unit: &str,
) -> Result<()> {
    link_binary(sys, f, release)?;
    run_ok(sys, &Cmd::new(s.manager()).args(["restart", unit]))?;
    wait_listening(sys, s)?;
    verify_running(sys, s, unit, release)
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
    ensure_new_dir(sys, Path::new(&s.unit_dir))?;
    ensure_new_dir(sys, Path::new(&s.data_dir))?;
    let _lock = installer_lock(sys, f, s)?;
    current_binary(sys, f)?;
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
    run_ok(sys, &Cmd::new(s.manager()).args(["stop", &unit]))?;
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
    /// A directory with the modes the install demands, whatever the caller's umask.
    fn mkdir755(p: &Path) {
        std::fs::create_dir_all(p).unwrap();
        std::fs::set_permissions(p, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    }

    /// Whoever made `dir` stands for root in a test: the install trusts the directories it owns.
    fn trust_the_test_user(dir: &Path) -> u32 {
        // The fixture root's mode is the test's to set, not the caller's umask's.
        std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let uid = std::os::unix::fs::MetadataExt::uid(&std::fs::metadata(dir).unwrap());
        set_test_trust(uid, dir);
        uid
    }

    #[derive(Default)]
    struct HostOpts {
        service_uid: Option<u32>,
        /// The first command whose line contains this fails.
        fail: Option<&'static str>,
        /// What the service manager's main process runs, whatever is linked.
        running: Option<PathBuf>,
        /// The service manager has the unit loaded, with this `ExecStart` command line (drop-ins
        /// merged); `None`: it is not loaded.
        unit_exec: Option<String>,
        /// The command line the running main process was started with (NUL-separated on the
        /// wire); default: the unit's.
        running_cmdline: Option<String>,
        /// What `systemctl cat` prints: the unit files with their drop-ins as they stand on disk.
        /// Default: the loaded unit's command; none (no files found) when nothing is loaded.
        staged_cat: Option<String>,
        /// The service manager answers with a failure to every question.
        manager_fails: bool,
        /// `readlink -f` fails for every path.
        unresolvable: bool,
    }

    fn host_with(dir: &Path, body: &'static [u8], hash: String, service_uid: Option<u32>) -> Fake {
        host_opts(
            dir,
            body,
            hash,
            HostOpts {
                service_uid,
                ..HostOpts::default()
            },
        )
    }

    /// [`host_with`], where the first command whose line contains `fail` fails.
    fn host_failing(
        dir: &Path,
        body: &'static [u8],
        hash: String,
        service_uid: Option<u32>,
        fail: Option<&'static str>,
    ) -> Fake {
        host_opts(
            dir,
            body,
            hash,
            HostOpts {
                service_uid,
                fail,
                ..HostOpts::default()
            },
        )
    }

    fn host_opts(dir: &Path, body: &'static [u8], hash: String, o: HostOpts) -> Fake {
        let HostOpts {
            service_uid,
            fail,
            running,
            unit_exec,
            running_cmdline,
            staged_cat,
            manager_fails,
            unresolvable,
        } = o;
        let sys = Fake::new(dir, Os::Linux);
        trust_the_test_user(dir);
        mkdir755(&dir.join("links"));
        let root = dir.to_path_buf();
        let tripped = std::cell::Cell::new(false);
        let made = std::cell::Cell::new(false);
        let linked = std::cell::RefCell::new(String::new());
        sys.on(move |c| {
            let line = c.line();
            if fail.is_some_and(|pat| line.contains(pat)) && !tripped.replace(true) {
                return Output::failure(1, "boom");
            }
            if line.starts_with("ln -sfn") {
                *linked.borrow_mut() = c.args[1].clone();
            }
            if line.starts_with("systemctl show") {
                if manager_fails {
                    return Output::failure(1, "Failed to connect to bus");
                }
                return match c.args[2].as_str() {
                    "LoadState" => Output::success(if unit_exec.is_some() {
                        "loaded\n"
                    } else {
                        "not-found\n"
                    }),
                    "ExecStart" => Output::success(format!(
                        "{{ path=/x ; argv[]={} ; ignore_errors=no ; }}\n",
                        unit_exec.clone().unwrap_or_default()
                    )),
                    _ => Output::success("777\n"),
                };
            }
            if line.starts_with("systemctl cat") {
                let text = staged_cat.clone().or_else(|| {
                    unit_exec
                        .as_ref()
                        .map(|e| format!("[Service]\nExecStart={e}\n"))
                });
                return match text {
                    Some(t) => Output::success(t),
                    None => {
                        let mut o = Output::failure(1, "No files found for forgejo.service.");
                        o.code = Some(1);
                        o
                    }
                };
            }
            if line == "cat /proc/777/cmdline" {
                let text = running_cmdline
                    .clone()
                    .or_else(|| unit_exec.clone())
                    .unwrap_or_default();
                return Output::success(text.split(' ').collect::<Vec<_>>().join("\0"));
            }
            if unresolvable && line.starts_with("readlink") && !line.contains("/proc/") {
                return Output::failure(1, "");
            }
            if line == "readlink -f /proc/777/exe" {
                let running = running
                    .as_ref()
                    .map_or_else(|| linked.borrow().clone(), |p| p.display().to_string());
                return match std::fs::canonicalize(running) {
                    Ok(p) => Output::success(format!("{}\n", p.display())),
                    Err(_) => Output::success(""),
                };
            }
            if line == "id -u" {
                return Output::success("0\n");
            }
            if line.starts_with("useradd") {
                made.set(true);
            }
            if line.starts_with("id -u forgejo") || line.starts_with("id -g forgejo") {
                return match service_uid {
                    Some(u) => Output::success(format!("{u}\n")),
                    None if made.get() => Output::success("4242\n"),
                    None => Output::failure(1, "no such user"),
                };
            }
            if line == "uname -m" {
                return Output::success("x86_64\n");
            }
            if line.starts_with("readlink") && c.args.len() == 1 {
                return match std::fs::read_link(&c.args[0]) {
                    Ok(t) => Output::success(format!("{}\n", t.display())),
                    Err(_) => Output::failure(1, ""),
                };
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
        assert!(
            !dir.path().join("bin").exists(),
            "a refused install makes no release directory"
        );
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
        mkdir755(&bin);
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
    /// `fail` fail (only the first one with `fail_once`). With `stuck`, the process the service
    /// manager reports runs the new binary whatever is linked: a new process that was left running.
    fn upgradable(
        dir: &Path,
        fail: &'static str,
        fail_once: bool,
        stuck: bool,
    ) -> (ForgeInstall, Fake) {
        let f = forge(dir);
        let body: &'static [u8] = b"newer";
        let old = dir.join("bin/forgejo-15.0.12");
        mkdir755(&dir.join("bin"));
        std::fs::write(&old, b"old").unwrap();
        let sys = Fake::new(dir, Os::Linux);
        trust_the_test_user(dir);
        mkdir755(&dir.join("links"));
        std::fs::write(dir.join("links/forgejo"), b"link").unwrap();
        let root = dir.to_path_buf();
        let hash = sha(body, "15.0.13");
        let tripped = std::cell::Cell::new(false);
        let new_s = dir.join("bin/forgejo-15.0.13").display().to_string();
        let linked =
            std::cell::RefCell::new(std::fs::canonicalize(&old).unwrap().display().to_string());
        let old_s = linked.borrow().clone();
        sys.on(move |c| {
            let line = c.line();
            if !fail.is_empty() && line.contains(fail) && !(fail_once && tripped.replace(true)) {
                return Output::failure(1, "boom");
            }
            if line.starts_with("ln -sfn") {
                *linked.borrow_mut() = c.args[1].clone();
            }
            if line.starts_with("systemctl show") {
                return Output::success("777\n");
            }
            if line == "readlink -f /proc/777/exe" {
                let running = if stuck {
                    new_s.clone()
                } else {
                    linked.borrow().clone()
                };
                return match std::fs::canonicalize(&running) {
                    Ok(p) => Output::success(format!("{}\n", p.display())),
                    Err(_) => Output::success(""),
                };
            }
            if line == "id -u" {
                return Output::success("0\n");
            }
            if line.starts_with("id -u forgejo") || line.starts_with("id -g forgejo") {
                return Output::success("4242\n");
            }
            if line == "uname -m" {
                return Output::success("x86_64\n");
            }
            if line.starts_with("readlink") && c.args.len() == 1 {
                return match std::fs::read_link(&c.args[0]) {
                    Ok(t) => Output::success(format!("{}\n", t.display())),
                    Err(_) => Output::failure(1, ""),
                };
            }
            if line.starts_with("readlink") {
                let arg = c.args.last().unwrap();
                if arg.ends_with("links/forgejo") {
                    return Output::success(format!("{old_s}\n"));
                }
                return match std::fs::canonicalize(arg) {
                    Ok(p) => Output::success(format!("{}\n", p.display())),
                    Err(_) => Output::success(""),
                };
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
        let (f, sys) = upgradable(dir.path(), "", false, false);
        let out = upgrade(&sys, &f, "15.0.13").unwrap();
        let runs = sys.runs();
        let at = |needle: &str| runs.iter().position(|r| r.contains(needle)).unwrap();
        assert!(at("curl") < at(" dump "));
        assert!(at(" dump ") < at("systemctl stop forgejo.service"));
        assert!(at("systemctl stop") < at("mv -T"));
        assert!(at("mv -T") < at("systemctl restart forgejo.service"));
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
        let (f, sys) = upgradable(dir.path(), "mv -T", true, false);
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
            runs.last().unwrap().contains("systemctl restart"),
            "{runs:#?}"
        );
    }

    #[test]
    fn a_rollback_that_fails_is_reported_as_failed_not_as_done() {
        let dir = tempfile::tempdir().unwrap();
        // Every restart fails: the new service does not come up and neither does the old.
        let (f, sys) = upgradable(dir.path(), "systemctl restart", false, false);
        let e = upgrade(&sys, &f, "15.0.13").unwrap_err().to_string();
        assert!(e.contains("ROLLBACK FAILED"), "{e}");
        assert!(!e.contains("is back and answers"), "{e}");
    }

    #[test]
    fn an_upgrade_with_nothing_to_go_back_to_stops_before_stopping_the_service() {
        let dir = tempfile::tempdir().unwrap();
        let (f, sys) = upgradable(dir.path(), "", false, false);
        std::fs::remove_file(dir.path().join("links/forgejo")).unwrap();
        let e = upgrade(&sys, &f, "15.0.13").unwrap_err().to_string();
        assert!(e.contains("no installed forgejo to go back to"), "{e}");
        assert!(sys.runs().iter().all(|r| !r.contains("systemctl stop")));
    }

    #[test]
    fn a_writable_higher_ancestor_of_the_releases_is_refused_before_any_write() {
        let dir = tempfile::tempdir().unwrap();
        let mut f = forge(dir.path());
        // bin_dir is two levels below a directory that others can write.
        let open = dir.path().join("open");
        mkdir755(&open);
        std::fs::set_permissions(&open, std::os::unix::fs::PermissionsExt::from_mode(0o777))
            .unwrap();
        mkdir755(&open.join("deep"));
        f.server.as_mut().unwrap().bin_dir = Some(open.join("deep/bin").display().to_string());
        let sys = host_with(dir.path(), b"binary", sha(b"binary", "15.0.12"), Some(4242));
        let e = install(&sys, &f).unwrap_err().to_string();
        assert!(e.contains("open is group- or world-writable"), "{e}");
        assert!(sys.runs().is_empty(), "{:?}", sys.runs());
    }

    #[test]
    fn an_ancestor_owned_by_another_account_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let sys = host_with(dir.path(), b"binary", sha(b"binary", "15.0.12"), Some(4242));
        // Root, for this test, is somebody else than the user that made the directories.
        let me = trust_the_test_user(dir.path());
        set_test_trust(me + 1, dir.path());
        let e = install(&sys, &f).unwrap_err().to_string();
        assert!(e.contains("not root"), "{e}");
        assert!(sys.runs().is_empty());
    }

    #[test]
    fn the_binary_is_looked_at_through_its_links() {
        let dir = tempfile::tempdir().unwrap();
        // The binary's directory is a link to a directory others can write.
        let open = dir.path().join("open");
        mkdir755(&open);
        std::fs::set_permissions(&open, std::os::unix::fs::PermissionsExt::from_mode(0o777))
            .unwrap();
        std::fs::remove_dir(dir.path().join("links")).ok();
        let mut f = forge(dir.path());
        let sys = host_with(dir.path(), b"binary", sha(b"binary", "15.0.12"), Some(4242));
        std::fs::remove_dir(dir.path().join("links")).unwrap();
        std::os::unix::fs::symlink(&open, dir.path().join("links")).unwrap();
        f.binary = dir.path().join("links/forgejo").display().to_string();
        let e = install(&sys, &f).unwrap_err().to_string();
        assert!(e.contains("group- or world-writable"), "{e}");
    }

    #[test]
    fn a_retry_with_nothing_left_to_change_still_restarts_a_running_forge_onto_the_files() {
        let dir = tempfile::tempdir().unwrap();
        let (f, _, _) = populated(dir.path());
        // The first run changes the link and the unit, then stops before the restart.
        let sys = host_failing(
            dir.path(),
            b"binary",
            sha(b"binary", "15.0.12"),
            None,
            Some("systemctl daemon-reload"),
        );
        install(&sys, &f).unwrap_err();
        let marker = dir.path().join("bin/.restart-pending");
        assert!(
            marker.exists(),
            "the pending restart is recorded before anything changes"
        );
        assert!(
            sys.runs().iter().all(|r| !r.contains("systemctl restart")),
            "{:?}",
            sys.runs()
        );
        // The retry finds the link and the unit as wanted. Only the marker says what is owed.
        let release = dir.path().join("bin/forgejo-15.0.12");
        std::fs::remove_file(dir.path().join("links/forgejo")).unwrap();
        std::os::unix::fs::symlink(&release, dir.path().join("links/forgejo")).unwrap();
        let sys = host_opts(
            dir.path(),
            b"binary",
            sha(b"binary", "15.0.12"),
            HostOpts {
                service_uid: Some(4242),
                running: Some(release.clone()),
                ..HostOpts::default()
            },
        );
        install(&sys, &f).unwrap();
        let runs = sys.runs();
        assert!(
            runs.iter().all(|r| !r.starts_with("ln -sfn")),
            "nothing to relink: {runs:#?}"
        );
        assert!(
            runs.iter()
                .any(|r| r == "systemctl restart forgejo.service"),
            "{runs:#?}"
        );
        assert!(!marker.exists());
    }

    #[test]
    fn a_restart_that_leaves_another_executable_running_is_not_reported_as_running() {
        let dir = tempfile::tempdir().unwrap();
        let (f, _, _) = populated(dir.path());
        // The service manager reports a main process that runs something else than the release.
        let other = dir.path().join("links/other");
        std::fs::write(&other, b"x").unwrap();
        let sys = host_opts(
            dir.path(),
            b"binary",
            sha(b"binary", "15.0.12"),
            HostOpts {
                service_uid: Some(4242),
                running: Some(other),
                ..HostOpts::default()
            },
        );
        let e = install(&sys, &f).unwrap_err().to_string();
        assert!(
            e.contains("runs ") && e.contains("links/other") && e.contains("not "),
            "{e}"
        );
        assert!(
            dir.path().join("bin/.restart-pending").exists(),
            "the owed restart stays owed"
        );
    }

    #[test]
    fn a_forge_running_from_another_configuration_file_is_not_started_a_second_time() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let sys = host(dir.path(), b"binary", sha(b"binary", "15.0.12"));
        let unit = dir.path().join("units/forgejo.service");
        mkdir755(&dir.path().join("units"));
        std::fs::write(
            &unit,
            "[Service]\nExecStart=/usr/local/bin/forgejo web --config /etc/forgejo/app.ini\n",
        )
        .unwrap();
        let e = install(&sys, &f).unwrap_err().to_string();
        assert!(e.contains("runs from /etc/forgejo/app.ini"), "{e}");
        assert!(sys.runs().is_empty());
        // The same unit with its app.ini missing is not a fresh install either.
        std::fs::write(
            &unit,
            format!(
                "[Service]\nExecStart=/x web --config {}/data/custom/conf/app.ini\n",
                dir.path().display()
            ),
        )
        .unwrap();
        let e = install(&sys, &f).unwrap_err().to_string();
        assert!(e.contains("not a fresh install"), "{e}");
        assert!(sys.runs().is_empty());
    }

    #[test]
    fn an_owner_token_file_is_made_on_one_descriptor_and_a_leftover_is_finished_or_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let token = dir.path().join("data/admin.token");
        // A new token is created, filled and handed over in one operation, not written by
        // pathname and handed over after.
        let sys = host(dir.path(), b"binary", sha(b"binary", "15.0.12"));
        install(&sys, &f).unwrap();
        let runs = sys.runs();
        assert!(
            runs.iter()
                .any(|r| r.starts_with("create-secret ") && r.contains("/data/admin.token 600 ")),
            "{runs:#?}"
        );
        assert!(
            runs.iter().all(|r| !r.starts_with("handover ")),
            "no separate pathname step: {runs:#?}"
        );
        // A run stopped between creating the file and filling it leaves an empty file: it is not a
        // token, and the next run replaces it.
        std::fs::write(&token, "").unwrap();
        let sys = host(dir.path(), b"binary", sha(b"binary", "15.0.12"));
        install(&sys, &f).unwrap();
        assert!(
            sys.runs()
                .iter()
                .any(|r| r.contains("generate-access-token"))
        );
        assert_eq!(
            std::fs::read_to_string(&token).unwrap().trim(),
            "ownertoken"
        );
        // A whole token that was never handed over is handed over, and not issued again.
        let sys = host(dir.path(), b"binary", sha(b"binary", "15.0.12"));
        install(&sys, &f).unwrap();
        let runs = sys.runs();
        assert!(
            runs.iter()
                .any(|r| r.starts_with("handover ") && r.contains("/data/admin.token 600 ")),
            "{runs:#?}"
        );
        assert!(runs.iter().all(|r| !r.contains("generate-access-token")));
    }

    #[test]
    fn a_failure_while_the_owner_token_is_made_leaves_no_file_to_trust() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let sys = host_failing(
            dir.path(),
            b"binary",
            sha(b"binary", "15.0.12"),
            None,
            Some("create-secret"),
        );
        install(&sys, &f).unwrap_err();
        assert!(!dir.path().join("data/admin.token").exists());
    }

    #[test]
    fn a_new_process_left_running_means_the_rollback_is_reported_as_failed() {
        let dir = tempfile::tempdir().unwrap();
        // The switch fails; the process the manager reports is the new binary even after the
        // restart onto the old one.
        let (f, sys) = upgradable(dir.path(), "mv -T", true, true);
        let e = upgrade(&sys, &f, "15.0.13").unwrap_err().to_string();
        assert!(e.contains("ROLLBACK FAILED"), "{e}");
        assert!(
            e.contains("forgejo-15.0.13"),
            "the error names what still runs: {e}"
        );
        assert!(!e.contains("is back and answers"), "{e}");
    }

    #[test]
    fn a_writable_directory_holding_a_link_of_the_configured_path_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut f = forge(dir.path());
        // The configured bin_dir is a link in a directory others can write; where it points is
        // root's and fine. Whoever can write `open` decides where the configured path leads.
        let open = dir.path().join("open");
        let safe = dir.path().join("safe/bin");
        std::fs::create_dir_all(&safe).unwrap();
        mkdir755(&dir.path().join("safe"));
        mkdir755(&safe);
        mkdir755(&open);
        std::os::unix::fs::symlink(&safe, open.join("bin")).unwrap();
        std::fs::set_permissions(&open, std::os::unix::fs::PermissionsExt::from_mode(0o777))
            .unwrap();
        f.server.as_mut().unwrap().bin_dir = Some(open.join("bin").display().to_string());
        let sys = host_with(dir.path(), b"binary", sha(b"binary", "15.0.12"), Some(4242));
        let e = install(&sys, &f).unwrap_err().to_string();
        assert!(e.contains("open is group- or world-writable"), "{e}");
        assert!(sys.runs().is_empty(), "{:?}", sys.runs());
    }

    #[test]
    fn a_directory_that_holds_only_an_intermediate_link_of_a_chain_is_refused_too() {
        let dir = tempfile::tempdir().unwrap();
        let mut f = forge(dir.path());
        // bin_dir = a/l1/bin, where a/l1 -> ../b/l2 and b/l2 -> ../c. The configured path and
        // where it finally lands (c/bin) never name `b`, but whoever can write `b` decides where
        // `l2` leads, and so where the releases are.
        let (a, b, c) = (
            dir.path().join("a"),
            dir.path().join("b"),
            dir.path().join("c"),
        );
        for d in [&a, &b, &c] {
            mkdir755(d);
        }
        std::os::unix::fs::symlink("../b/l2", a.join("l1")).unwrap();
        std::os::unix::fs::symlink("../c", b.join("l2")).unwrap();
        std::fs::set_permissions(&b, std::os::unix::fs::PermissionsExt::from_mode(0o777)).unwrap();
        f.server.as_mut().unwrap().bin_dir = Some(a.join("l1/bin").display().to_string());
        let sys = host_with(dir.path(), b"binary", sha(b"binary", "15.0.12"), Some(4242));
        let e = install(&sys, &f).unwrap_err().to_string();
        assert!(
            e.contains(&format!("{} is group- or world-writable", b.display())),
            "{e}"
        );
        assert!(sys.runs().is_empty(), "{:?}", sys.runs());
        // The same chain with every directory root's is accepted.
        std::fs::set_permissions(&b, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let sys = host_with(dir.path(), b"binary", sha(b"binary", "15.0.12"), Some(4242));
        install(&sys, &f).unwrap();
    }

    #[test]
    fn a_chain_of_links_that_never_ends_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut f = forge(dir.path());
        let a = dir.path().join("loop");
        mkdir755(&a);
        std::os::unix::fs::symlink("y", a.join("x")).unwrap();
        std::os::unix::fs::symlink("x", a.join("y")).unwrap();
        f.server.as_mut().unwrap().bin_dir = Some(a.join("x/bin").display().to_string());
        let sys = host_with(dir.path(), b"binary", sha(b"binary", "15.0.12"), Some(4242));
        assert!(install(&sys, &f).is_err());
        assert!(sys.runs().is_empty());
    }

    #[test]
    fn a_staged_unit_the_manager_has_not_loaded_is_still_an_installed_unit() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let units = dir.path().join("units");
        mkdir755(&units);
        let unit = units.join("forgejo.service");
        // Written and awaiting a daemon-reload (the manager says not-found), with no --config.
        std::fs::write(
            &unit,
            "[Service]\nExecStart=/x web --work-path /srv/forgejo\n",
        )
        .unwrap();
        let sys = host(dir.path(), b"binary", sha(b"binary", "15.0.12"));
        let e = install(&sys, &f).unwrap_err().to_string();
        assert!(e.contains("names no --config"), "{e}");
        assert!(sys.runs().is_empty(), "{:?}", sys.runs());
        // A unit file that cannot be read is an installed unit that cannot be established.
        std::fs::remove_file(&unit).unwrap();
        std::fs::create_dir(&unit).unwrap();
        let e = install(&sys, &f).unwrap_err().to_string();
        assert!(e.contains("cannot read the unit file"), "{e}");
        assert!(sys.runs().is_empty(), "{:?}", sys.runs());
    }

    #[test]
    fn a_link_target_is_followed_byte_for_byte_and_a_dangling_link_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut f = forge(dir.path());
        // a/l -> "../w " (a trailing space). `w` is safe; the directory the kernel follows, `w `,
        // is writable by others. A walk that trimmed the target would check `w` and pass.
        let (a, safe, odd) = (
            dir.path().join("a"),
            dir.path().join("w"),
            dir.path().join("w "),
        );
        for d in [&a, &safe, &odd] {
            mkdir755(d);
        }
        std::os::unix::fs::symlink("../w ", a.join("l")).unwrap();
        std::fs::set_permissions(&odd, std::os::unix::fs::PermissionsExt::from_mode(0o777))
            .unwrap();
        f.server.as_mut().unwrap().bin_dir = Some(a.join("l/bin").display().to_string());
        let sys = host_with(dir.path(), b"binary", sha(b"binary", "15.0.12"), Some(4242));
        let e = install(&sys, &f).unwrap_err().to_string();
        assert!(
            e.contains(&format!("{} is group- or world-writable", odd.display())),
            "{e}"
        );
        assert!(sys.runs().is_empty(), "{:?}", sys.runs());
        // A link to nothing is not a path to trust (it would be a component that "does not exist").
        std::fs::remove_file(a.join("l")).unwrap();
        std::os::unix::fs::symlink("../nowhere", a.join("l")).unwrap();
        let e = install(&sys, &f).unwrap_err().to_string();
        assert!(e.contains("does not exist"), "{e}");
        assert!(sys.runs().is_empty(), "{:?}", sys.runs());
    }

    /// An `install` that must not block: a watchdog ends the process if it does, and stops
    /// watching the moment the install returns.
    fn install_that_must_not_hang(sys: &Fake, f: &ForgeInstall) -> Result<Vec<String>> {
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        struct Disarm(std::sync::Arc<std::sync::atomic::AtomicBool>);
        impl Drop for Disarm {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let watch = done.clone();
        std::thread::spawn(move || {
            let until = std::time::Instant::now() + std::time::Duration::from_secs(60);
            while std::time::Instant::now() < until {
                if watch.load(std::sync::atomic::Ordering::SeqCst) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            // Completion during the last sleep is still completion.
            if watch.load(std::sync::atomic::Ordering::SeqCst) {
                return;
            }
            eprintln!("install blocked on a FIFO");
            std::process::abort();
        });
        let _disarm = Disarm(done);
        install(sys, f)
    }

    #[test]
    fn the_owner_token_retry_looks_at_what_is_there_before_it_reads_or_removes_it() {
        // A FIFO at the name: refused, not read (a read would block forever), not removed.
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let sys = host(dir.path(), b"binary", sha(b"binary", "15.0.12"));
        install(&sys, &f).unwrap();
        let token = dir.path().join("data/admin.token");
        std::fs::remove_file(&token).unwrap();
        let c = std::ffi::CString::new(token.to_str().unwrap()).unwrap();
        // SAFETY: a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let sys = host(dir.path(), b"binary", sha(b"binary", "15.0.12"));
        let e = install_that_must_not_hang(&sys, &f)
            .unwrap_err()
            .to_string();
        assert!(e.contains("not a plain file"), "{e}");
        assert!(token.exists(), "a FIFO is not ours to remove");
        assert!(
            sys.runs()
                .iter()
                .all(|r| !r.contains("generate-access-token"))
        );
        // A link at the name: refused, and what it points at is left alone.
        std::fs::remove_file(&token).unwrap();
        let victim = dir.path().join("victim");
        std::fs::write(&victim, "keep").unwrap();
        std::os::unix::fs::symlink(&victim, &token).unwrap();
        let sys = host(dir.path(), b"binary", sha(b"binary", "15.0.12"));
        let e = install(&sys, &f).unwrap_err().to_string();
        assert!(e.contains("not a plain file"), "{e}");
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep");
        assert!(
            std::fs::symlink_metadata(&token)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn a_nested_owner_token_is_removed_only_through_its_verified_parent() {
        let dir = tempfile::tempdir().unwrap();
        let mut f = forge(dir.path());
        f.server.as_mut().unwrap().admin_token_file = dir
            .path()
            .join("data/tok/admin.token")
            .display()
            .to_string();
        let sys = host(dir.path(), b"binary", sha(b"binary", "15.0.12"));
        std::fs::create_dir_all(dir.path().join("data/tok")).unwrap();
        // An empty leftover in a real directory is replaced.
        std::fs::write(dir.path().join("data/tok/admin.token"), "").unwrap();
        install(&sys, &f).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("data/tok/admin.token"))
                .unwrap()
                .trim(),
            "ownertoken"
        );
        // The same leftover where the directory is a link: refused, and the file behind it stays.
        if cfg!(target_os = "linux") {
            let real = dir.path().join("elsewhere");
            std::fs::create_dir(&real).unwrap();
            std::fs::write(real.join("admin.token"), "").unwrap();
            std::fs::remove_dir_all(dir.path().join("data/tok")).unwrap();
            std::os::unix::fs::symlink(&real, dir.path().join("data/tok")).unwrap();
            let sys = host(dir.path(), b"binary", sha(b"binary", "15.0.12"));
            assert!(install(&sys, &f).is_err());
            assert!(real.join("admin.token").exists());
        }
    }

    #[test]
    fn a_unit_staged_beside_a_loaded_one_is_not_written_over() {
        let dir = tempfile::tempdir().unwrap();
        let (f, _, _) = populated(dir.path());
        let ours = format!("{}/data/custom/conf/app.ini", dir.path().display());
        let loaded = |dir: &Path| {
            host_opts(
                dir,
                b"binary",
                sha(b"binary", "15.0.12"),
                HostOpts {
                    service_uid: Some(4242),
                    unit_exec: Some(format!("/x web --config {ours}")),
                    ..HostOpts::default()
                },
            )
        };
        let units = dir.path().join("units");
        mkdir755(&units);
        let unit = units.join("forgejo.service");
        // The loaded unit, the running command and the profile agree. The replacement staged
        // on disk names another INI (or none): the install stops and leaves it alone.
        for (staged, want) in [
            (
                "[Service]\nExecStart=/x web --config /etc/other.ini\n",
                "staged for forgejo.service runs from /etc/other.ini",
            ),
            (
                "[Service]\nExecStart=/x web\n",
                "staged for forgejo.service names no --config",
            ),
        ] {
            std::fs::write(&unit, staged).unwrap();
            let sys = loaded(dir.path());
            let e = install(&sys, &f).unwrap_err().to_string();
            assert!(e.contains(want), "{want}: {e}");
            assert_eq!(std::fs::read_to_string(&unit).unwrap(), staged);
            assert!(sys.runs().is_empty(), "{:?}", sys.runs());
        }
        // A staged unit that agrees is the install's to replace.
        std::fs::write(
            &unit,
            format!("[Service]\nExecStart=/x web --config {ours}\n"),
        )
        .unwrap();
        let sys = loaded(dir.path());
        install(&sys, &f).unwrap();
    }

    #[test]
    fn a_loaded_unit_with_more_than_one_start_command_is_not_adopted() {
        let dir = tempfile::tempdir().unwrap();
        let (f, _, _) = populated(dir.path());
        let ours = format!("{}/data/custom/conf/app.ini", dir.path().display());
        // The manager lists every command; the first is ours, a second runs something else.
        for second in [
            "/y web --config /etc/other.ini",
            &format!("/x web --config {ours}"),
        ] {
            let sys = host_opts(
                dir.path(),
                b"binary",
                sha(b"binary", "15.0.12"),
                HostOpts {
                    service_uid: Some(4242),
                    unit_exec: Some(format!(
                        "/x web --config {ours} ; ignore_errors=no ; }}\nExecStart={{ path=/y ; argv[]={second}"
                    )),
                    ..HostOpts::default()
                },
            );
            let e = install(&sys, &f).unwrap_err().to_string();
            assert!(e.contains("--config"), "{second}: {e}");
            assert!(sys.runs().is_empty(), "{:?}", sys.runs());
        }
    }

    #[test]
    fn a_dangling_staged_unit_is_an_unreadable_unit_not_an_absent_one() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let units = dir.path().join("units");
        mkdir755(&units);
        std::os::unix::fs::symlink("nowhere", units.join("forgejo.service")).unwrap();
        let sys = host(dir.path(), b"binary", sha(b"binary", "15.0.12"));
        let e = install(&sys, &f).unwrap_err().to_string();
        assert!(e.contains("cannot read the unit file"), "{e}");
        assert!(sys.runs().is_empty(), "{:?}", sys.runs());
    }

    #[test]
    fn an_executable_whose_name_ends_in_a_space_keeps_its_name_to_the_rollback_copy() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let real = dir.path().join("real");
        mkdir755(&real);
        std::fs::write(real.join("fg "), b"the owner's build").unwrap();
        let sys = host_with(dir.path(), b"binary", sha(b"binary", "15.0.12"), Some(4242));
        std::os::unix::fs::symlink("../real/fg ", dir.path().join("links/forgejo")).unwrap();
        let want = std::fs::canonicalize(real.join("fg ")).unwrap();
        assert_eq!(current_binary(&sys, &f).unwrap(), Some(want.clone()));
        // The rollback copy is made from that exact file.
        let s = f.server.as_ref().unwrap();
        let keep = preserve_current(&sys, &f, s).unwrap().unwrap();
        assert!(keep.ends_with("forgejo-previous"), "{keep:?}");
        assert!(
            sys.runs()
                .iter()
                .any(|r| r.contains(&format!("{} ", want.display()))
                    && r.starts_with("install -m 0755")),
            "{:?}",
            sys.runs()
        );
    }

    #[test]
    fn two_installers_at_once_cannot_both_decide_from_the_same_state() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let sys = host(dir.path(), b"binary", sha(b"binary", "15.0.12"));
        // One installer is in its read-decide-publish; another that arrives is refused, and it
        // takes over when the first has finished.
        let held = sys
            .lock_exclusive(&installer_lock_paths(&f, f.server.as_ref().unwrap())[0])
            .unwrap();
        let e = install(&sys, &f).unwrap_err().to_string();
        assert!(e.contains("another `forge install`"), "{e}");
        assert!(
            !dir.path().join("data/admin.token").exists(),
            "the refused installer touched nothing the first one owns"
        );
        drop(held);
        install(&sys, &f).unwrap();
        // An upgrade is one of them too.
        let (f, sys) = upgradable(dir.path(), "", false, false);
        let held = sys
            .lock_exclusive(&installer_lock_paths(&f, f.server.as_ref().unwrap())[0])
            .unwrap();
        let e = upgrade(&sys, &f, "15.0.13").unwrap_err().to_string();
        assert!(e.contains("another `forge install`"), "{e}");
        assert!(sys.runs().iter().all(|r| !r.contains("systemctl stop")));
        drop(held);
    }

    #[test]
    fn the_adoption_decision_is_made_under_the_installer_lock_not_before_it() {
        let dir = tempfile::tempdir().unwrap();
        let (f, _, ini) = populated(dir.path());
        // An INI the configuration does not describe would make the decision an error; with the
        // lock held by another installer the answer must be "another installer", which proves the
        // lock is taken first and nothing was read or decided before it.
        let changed = String::from_utf8(ini)
            .unwrap()
            .replace("HTTP_PORT = 3000", "HTTP_PORT = 8080");
        std::fs::write(ini_path(dir.path()), &changed).unwrap();
        let sys = host(dir.path(), b"binary", sha(b"binary", "15.0.12"));
        let held = sys
            .lock_exclusive(&installer_lock_paths(&f, f.server.as_ref().unwrap())[0])
            .unwrap();
        let e = install(&sys, &f).unwrap_err().to_string();
        assert!(e.contains("another `forge install`"), "{e}");
        assert!(sys.runs().is_empty(), "{:?}", sys.runs());
        drop(held);
        // The first installer's INI survives byte for byte whichever installer comes second.
        std::fs::remove_file(ini_path(dir.path())).unwrap();
        let sys = host(dir.path(), b"binary", sha(b"binary", "15.0.12"));
        install(&sys, &f).unwrap();
        let first = std::fs::read(ini_path(dir.path())).unwrap();
        let sys = host(dir.path(), b"binary", sha(b"binary", "15.0.12"));
        install(&sys, &f).unwrap();
        assert_eq!(std::fs::read(ini_path(dir.path())).unwrap(), first);
    }

    #[test]
    fn a_pending_drop_in_that_changes_the_profile_is_refused_before_any_write() {
        let dir = tempfile::tempdir().unwrap();
        let (f, _, _) = populated(dir.path());
        let ours = format!("{}/data/custom/conf/app.ini", dir.path().display());
        // The base unit and the running command name this profile's INI; a drop-in written and
        // not yet loaded resets ExecStart to another.
        let staged = format!(
            "[Service]\nExecStart=/x web --config {ours}\n# /etc/systemd/system/forgejo.service.d/override.conf\n[Service]\nExecStart=\nExecStart=/x web --config /etc/other.ini\n"
        );
        let sys = host_opts(
            dir.path(),
            b"binary",
            sha(b"binary", "15.0.12"),
            HostOpts {
                service_uid: Some(4242),
                unit_exec: Some(format!("/x web --config {ours}")),
                staged_cat: Some(staged),
                ..HostOpts::default()
            },
        );
        let e = install(&sys, &f).unwrap_err().to_string();
        assert!(
            e.contains("with their drop-ins") && e.contains("/etc/other.ini"),
            "{e}"
        );
        assert!(sys.runs().is_empty(), "{:?}", sys.runs());
        // Not loaded at all, only staged: the effective staged command decides the same way.
        let staged = "[Service]\nExecStart=/x web --config /etc/other.ini\n".to_string();
        let sys = host_opts(
            dir.path(),
            b"binary",
            sha(b"binary", "15.0.12"),
            HostOpts {
                staged_cat: Some(staged),
                ..HostOpts::default()
            },
        );
        let e = install(&sys, &f).unwrap_err().to_string();
        assert!(e.contains("runs from /etc/other.ini"), "{e}");
        assert!(sys.runs().is_empty(), "{:?}", sys.runs());
    }

    #[cfg(unix)]
    #[test]
    fn a_path_that_is_not_valid_utf8_is_refused_not_altered() {
        use std::os::unix::ffi::OsStrExt as _;
        let odd = Path::new(std::ffi::OsStr::from_bytes(b"/opt/forgejo/fg\xff"));
        let e = utf8_arg(odd).unwrap_err().to_string();
        assert!(e.contains("not valid UTF-8"), "{e}");
        assert_eq!(utf8_arg(Path::new("/opt/fg ")).unwrap(), "/opt/fg ");
    }

    #[test]
    fn the_exec_start_is_read_as_systemd_reads_it() {
        let cfg = |text: &str| unit_config_path(text);
        let svc = |body: &str| format!("[Unit]\nDescription=x\n[Service]\n{body}\n");
        // Plain, with the option before or after, and `=` form.
        assert_eq!(
            cfg(&svc("ExecStart=/x web --config /a/app.ini")),
            Some("/a/app.ini".into())
        );
        assert_eq!(
            cfg(&svc("ExecStart=/x web --config=/a/app.ini --x")),
            Some("/a/app.ini".into())
        );
        // White space around the `=`, and a reset written the same way.
        assert_eq!(
            cfg(&svc(
                "ExecStart=/x web --config /a/app.ini\nExecStart  =\nExecStart   =   /x web --config /b/app.ini"
            )),
            Some("/b/app.ini".into())
        );
        assert_eq!(
            cfg(&svc("ExecStart=/x web --config /a/app.ini\nExecStart =")),
            None,
            "reset to nothing"
        );
        // Continuation lines, comments, and a command's prefix characters.
        assert_eq!(
            cfg(&svc("ExecStart=/x web \\\n   --config /a/app.ini")),
            Some("/a/app.ini".into())
        );
        assert_eq!(
            cfg(&svc(
                "# ExecStart=/x --config /no\n; ExecStart=/x --config /no2\nExecStart=-/x web --config /a/app.ini"
            )),
            Some("/a/app.ini".into())
        );
        assert_eq!(
            cfg(&svc("ExecStart=@/x argv0 web --config /a/app.ini")),
            Some("/a/app.ini".into())
        );
        // Quotes group; the last --config wins; other keys and other sections do not count.
        assert_eq!(
            cfg(&svc("ExecStart=/x web --config \"/a b/app.ini\"")),
            Some("/a b/app.ini".into())
        );
        // Two commands with no reset between are a list; which is the forge cannot be said.
        assert_eq!(
            cfg(&svc(
                "ExecStart=/x web --config /a/app.ini\nExecStart=/y web --config /a/app.ini"
            )),
            None
        );
        assert_eq!(
            cfg(&svc("ExecStart=/x --config /a/1.ini --config /a/2.ini")),
            Some("/a/2.ini".into())
        );
        assert_eq!(cfg(&svc("ExecStartPre=/x --config /pre.ini")), None);
        assert_eq!(cfg("[Install]\nExecStart=/x --config /a/app.ini\n"), None);
        // What cannot be established is None: a specifier or variable in the path, bad quoting.
        assert_eq!(cfg(&svc("ExecStart=/x --config %h/app.ini")), None);
        assert_eq!(cfg(&svc("ExecStart=/x --config $CONF")), None);
        assert_eq!(cfg(&svc("ExecStart=/x --config \"/a/app.ini")), None);
    }

    #[test]
    fn systemd_escapes_and_continued_lines_are_decoded_or_refused() {
        let cfg = |text: &str| unit_config_path(text);
        let svc = |body: &str| format!("[Service]\n{body}\n");
        // Escapes decode the way systemd decodes them, in either kind of quote or none.
        assert_eq!(
            cfg(&svc(r"ExecStart=/x --config /a\x2fapp.ini")),
            Some("/a/app.ini".into())
        );
        assert_eq!(
            cfg(&svc(r"ExecStart=/x --config '/a\057app.ini'")),
            Some("/a/app.ini".into())
        );
        assert_eq!(
            cfg(&svc(r#"ExecStart=/x --config "/a\sb/app.ini""#)),
            Some("/a b/app.ini".into())
        );
        assert_eq!(
            cfg(&svc(r"ExecStart=/x --config /aé/app.ini")),
            Some("/a\u{e9}/app.ini".into())
        );
        // An escaped quote or backslash is a character, not syntax; an escaped space is one word.
        assert_eq!(
            cfg(&svc(r"ExecStart=/x --config /a\\b.ini")),
            Some(r"/a\b.ini".into())
        );
        assert_eq!(
            cfg(&svc(r"ExecStart=/x --config /a\sb.ini")),
            Some("/a b.ini".into())
        );
        // An escape that hides a `%` or `$` is still a specifier or variable to the service.
        assert_eq!(cfg(&svc(r"ExecStart=/x --config \x25h/app.ini")), None);
        // What is not a path or not decodable is refused: an unknown escape, a truncated one, a
        // byte that is not UTF-8, a NUL, a second command.
        for bad in [
            r"ExecStart=/x --config /a\qb.ini",
            r"ExecStart=/x --config /a\x2",
            r"ExecStart=/x --config /a\xffb.ini",
            r"ExecStart=/x --config /a\000b.ini",
            r"ExecStart=/x --config /a/app.ini ; /y --config /b/app.ini",
        ] {
            assert_eq!(cfg(&svc(bad)), None, "{bad}");
        }
        // A continuation keeps the next line's own white space (inside quotes it is part of the
        // word), and a trailing backslash with white space after it continues nothing.
        assert_eq!(
            cfg(&svc("ExecStart=/x --config \"/a\\\n b/app.ini\"")),
            Some("/a  b/app.ini".into())
        );
        assert_eq!(
            cfg(&svc(
                "ExecStart=/x --config /a/app.ini \\ \nExecStart=\nExecStart=/x --config /b/app.ini"
            )),
            Some("/b/app.ini".into()),
            "a backslash that is followed by a space continues nothing: the next line is its own"
        );
        // A comment that ends in a backslash, a comment inside a continuation, and a
        // continuation that ends the text are read differently by different systemd versions.
        for bad in [
            "# note \\\nExecStart=/x --config /a/app.ini",
            "ExecStart=/x \\\n# note\n  --config /a/app.ini",
            "ExecStart=/x --config /a/app.ini \\",
            "; x \\\nExecStart=/x --config /a/app.ini",
        ] {
            assert_eq!(cfg(&svc(bad)), None, "{bad}");
        }
    }

    #[test]
    fn a_pending_drop_in_written_with_spaces_around_the_equals_is_still_a_pending_drop_in() {
        let dir = tempfile::tempdir().unwrap();
        let (f, _, _) = populated(dir.path());
        let ours = format!("{}/data/custom/conf/app.ini", dir.path().display());
        let staged = format!(
            "[Service]\nExecStart=/x web --config {ours}\n[Service]\nExecStart   =\nExecStart   =   /x web --config /etc/other.ini\n"
        );
        let sys = host_opts(
            dir.path(),
            b"binary",
            sha(b"binary", "15.0.12"),
            HostOpts {
                service_uid: Some(4242),
                unit_exec: Some(format!("/x web --config {ours}")),
                staged_cat: Some(staged),
                ..HostOpts::default()
            },
        );
        let e = install(&sys, &f).unwrap_err().to_string();
        assert!(e.contains("/etc/other.ini"), "{e}");
        assert!(sys.runs().is_empty(), "{:?}", sys.runs());
        // A command that cannot be read with certainty (a specifier in the path) is refused too.
        let staged = "[Service]\nExecStart=/x web --config %h/app.ini\n".to_string();
        let sys = host_opts(
            dir.path(),
            b"binary",
            sha(b"binary", "15.0.12"),
            HostOpts {
                service_uid: Some(4242),
                unit_exec: Some(format!("/x web --config {ours}")),
                staged_cat: Some(staged),
                ..HostOpts::default()
            },
        );
        let e = install(&sys, &f).unwrap_err().to_string();
        assert!(e.contains("no --config"), "{e}");
        assert!(sys.runs().is_empty(), "{:?}", sys.runs());
    }

    #[test]
    fn configurations_that_share_a_unit_or_an_ini_share_a_lock_whatever_their_release_directories()
    {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        // The same unit, binary and INI; only the release directory differs.
        let mut other = f.clone();
        other.server.as_mut().unwrap().bin_dir =
            Some(dir.path().join("bin-two").display().to_string());
        assert_ne!(
            bin_dir(&f, f.server.as_ref().unwrap()),
            bin_dir(&other, other.server.as_ref().unwrap())
        );
        let sys = host(dir.path(), b"binary", sha(b"binary", "15.0.12"));
        let held = installer_lock(&sys, &f, f.server.as_ref().unwrap()).unwrap();
        let e = install(&sys, &other).unwrap_err().to_string();
        assert!(e.contains("another `forge install`"), "{e}");
        assert!(sys.runs().is_empty(), "{:?}", sys.runs());
        assert!(!dir.path().join("data/custom/conf/app.ini").exists());
        drop(held);
        // The lock paths of two configurations that share a unit_dir and INI share a file.
        let shared = installer_lock_paths(&f, f.server.as_ref().unwrap());
        let also = installer_lock_paths(&other, other.server.as_ref().unwrap());
        assert_eq!(shared, also);
    }

    #[test]
    fn the_same_ini_is_one_lock_whatever_directory_holds_the_unit() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        // Another configuration for the same INI (the same data_dir), with its own unit
        // directory, so none of the unit-side lock paths is shared.
        let mut other = f.clone();
        other.server.as_mut().unwrap().unit_dir =
            dir.path().join("units-two").display().to_string();
        let (a, b) = (
            installer_lock_paths(&f, f.server.as_ref().unwrap()),
            installer_lock_paths(&other, other.server.as_ref().unwrap()),
        );
        assert_eq!(a.iter().filter(|p| b.contains(p)).count(), 1, "{a:?} {b:?}");
        let sys = host(dir.path(), b"binary", sha(b"binary", "15.0.12"));
        let held = installer_lock(&sys, &f, f.server.as_ref().unwrap()).unwrap();
        let e = install(&sys, &other).unwrap_err().to_string();
        assert!(e.contains("another `forge install`"), "{e}");
        assert!(!dir.path().join("data/custom/conf/app.ini").exists());
        drop(held);
    }

    #[cfg(unix)]
    #[test]
    fn a_directory_lock_is_held_on_the_directory_by_whichever_path_names_it() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().join("d");
        std::fs::create_dir(&d).unwrap();
        let sys =
            crate::sys::RealSystem::new(crate::sys::fake::env(dir.path(), crate::env::Os::Linux));
        let held = sys.lock_exclusive(&d).unwrap();
        let again = sys
            .lock_exclusive(&dir.path().join("d/../d"))
            .err()
            .unwrap();
        assert_eq!(again.kind(), std::io::ErrorKind::WouldBlock);
        assert!(
            std::fs::read_dir(&d).unwrap().next().is_none(),
            "no file was made in it"
        );
        drop(held);
        // A child another test forks shares the descriptor until it execs: retry while
        // one still holds it.
        let mut tries = 0;
        loop {
            match sys.lock_exclusive(&d) {
                Ok(_) => break,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && tries < 1_000_000 => {
                    tries += 1;
                    std::thread::yield_now();
                }
                Err(e) => panic!("{e}"),
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_refused_install_leaves_existing_directory_modes_as_it_found_them() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let bin = dir.path().join("bin");
        let units = dir.path().join("units");
        for d in [&bin, &units] {
            mkdir755(d);
            std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        // Refused by the lock.
        let sys = host(dir.path(), b"binary", sha(b"binary", "15.0.12"));
        let held = installer_lock(&sys, &f, f.server.as_ref().unwrap()).unwrap();
        assert!(install(&sys, &f).is_err());
        drop(held);
        assert_eq!((mode(&bin), mode(&units)), (0o700, 0o700));
        // Refused by the preflight: an INI the configuration does not describe.
        let (f, sys, ini) = {
            let (f, sys, ini) = populated(dir.path());
            (f, sys, ini)
        };
        let changed = String::from_utf8(ini)
            .unwrap()
            .replace("HTTP_PORT = 3000", "HTTP_PORT = 8080");
        std::fs::write(ini_path(dir.path()), changed).unwrap();
        assert!(install(&sys, &f).is_err());
        assert_eq!((mode(&bin), mode(&units)), (0o700, 0o700));
        // A directory the install makes itself, because it was absent, is made with its mode.
        let fresh = tempfile::tempdir().unwrap();
        let f = forge(fresh.path());
        let sys = host(fresh.path(), b"binary", sha(b"binary", "15.0.12"));
        install(&sys, &f).unwrap();
        assert_eq!(mode(&fresh.path().join("bin")), 0o755);
        assert_eq!(mode(&fresh.path().join("units")), 0o755);
    }

    #[test]
    fn a_path_that_cannot_be_resolved_fails_the_install_before_any_write() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let sys = host_opts(
            dir.path(),
            b"binary",
            sha(b"binary", "15.0.12"),
            HostOpts {
                service_uid: Some(4242),
                unresolvable: true,
                ..HostOpts::default()
            },
        );
        let e = install(&sys, &f).unwrap_err().to_string();
        assert!(e.contains("cannot resolve"), "{e}");
        assert!(sys.runs().is_empty(), "{:?}", sys.runs());
    }

    #[test]
    fn the_unit_the_service_manager_has_loaded_decides_which_ini_the_forge_runs_from() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let ours = format!("{}/data/custom/conf/app.ini", dir.path().display());
        let cases = [
            // A vendor unit that chooses its own configuration: nothing names --config.
            (
                "/usr/bin/forgejo web --work-path /srv/forgejo".to_string(),
                None,
                "names no --config",
            ),
            // What a drop-in left after it cleared ExecStart and set another file.
            (
                "/x web --config /etc/other.ini".to_string(),
                None,
                "runs from /etc/other.ini",
            ),
            // The loaded unit is ours; the process running was started with another file.
            (
                format!("/x web --config {ours}"),
                Some("/x web --config /etc/other.ini".to_string()),
                "was started with /etc/other.ini",
            ),
            // ... or with none.
            (
                format!("/x web --config {ours}"),
                Some("/x web".to_string()),
                "was started with no --config",
            ),
        ];
        for (exec, running, want) in cases {
            let sys = host_opts(
                dir.path(),
                b"binary",
                sha(b"binary", "15.0.12"),
                HostOpts {
                    unit_exec: Some(exec),
                    running_cmdline: running,
                    ..HostOpts::default()
                },
            );
            let e = install(&sys, &f).unwrap_err().to_string();
            assert!(e.contains(want), "{want}: {e}");
            assert!(sys.runs().is_empty(), "{:?}", sys.runs());
        }
    }

    #[test]
    fn a_service_manager_that_cannot_answer_is_not_a_unit_that_is_absent() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let sys = host_opts(
            dir.path(),
            b"binary",
            sha(b"binary", "15.0.12"),
            HostOpts {
                manager_fails: true,
                ..HostOpts::default()
            },
        );
        let e = install(&sys, &f).unwrap_err().to_string();
        assert!(e.contains("cannot be established"), "{e}");
        assert!(sys.runs().is_empty());
        // A manager that answers "not-found" is an absence, and the install goes on.
        let sys = host(dir.path(), b"binary", sha(b"binary", "15.0.12"));
        install(&sys, &f).unwrap();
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
