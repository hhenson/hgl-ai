//! A remote driven over ssh by a proxy builder (docs/build.md §2a): the proxy owns one
//! OpenSSH master connection per remote ([`Conn`], a control socket under its data
//! directory). PowerShell scripts delivered on stdin use a fresh SSH connection. The
//! proxy streams step output back into a local log
//! for the same parsers, enforces the time limit itself (on expiry or cancel it kills the
//! remote process tree, then the session), and removes the remote job directory.
//!
//! Commands are written for the remote's shell ([`Dialect`]): PowerShell on Windows (each
//! script passed as `-EncodedCommand`, so no quoting passes through `cmd.exe`), or POSIX
//! `sh`. There is no memory cap on a remote.

mod tree;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::build::{Platform, RemoteBoot};
use base64::Engine as _;
use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};

use super::remote_helper::{self, ARG as HELPER_ARG};
use super::remote_owner::{self, RemoteCmd};
pub use super::remote_owner::{OwnerMarker, RemoteContainer, RemoteRecord};
pub use super::route::Dial;
use super::{
    ARTIFACT_FILES, ARTIFACT_LIMIT, Cancel, Checkout, CheckoutSource, Executor, HostError, HostOps,
    Out, Prep, Probe, StepRun, StepSpec, Takeover, Unremoved, Workspace, checkout, expand_vars,
    remove_job,
};

/// `hgl_open NAME REAL`: give the directory `NAME`, and those below it, their owner's read
/// and write rights. Files keep theirs (one may be linked from outside the tree). A
/// surviving job process can put a link where a directory was at any moment, so no mode is
/// changed by name: the shell enters the directory, checks it arrived at the real path
/// `REAL`, and changes `.`, which stays that directory. One without search permission
/// cannot be entered: it stays, and `rm` names it.
const POSIX_OPEN_DIRS: &str = r#"hgl_open() {
  cd -P -- "./$1" 2>/dev/null && [ "$(pwd -P)" = "$2" ] || return 0
  [ -r . ] && [ -w . ] || chmod u+rwx .
  for c in ./* ./.[!.]* ./..?*; do
    if [ -d "$c" ] && [ ! -L "$c" ]; then (hgl_open "${c#./}" "${2%/}/${c#./}"); fi
  done
}
"#;

/// Longest command line sent; `cmd.exe`, Windows OpenSSH's default shell, takes 8191.
pub const MAX_COMMAND: usize = 8000;
/// ssh's own exit status for a connection error.
const SSH_FAILED: i32 = 255;
const GIT_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const SHORT: Duration = Duration::from_secs(30);
const PS_BOOTSTRAP_TIMEOUT: Duration = Duration::from_secs(30);
const KILL_GRACE: Duration = Duration::from_secs(10);
/// Recursive cache measurements and removals can traverse large Cargo trees.
const FILE_TREE_TIMEOUT: Duration = Duration::from_secs(600);
/// Longest transfer of one artifact.
const ARTIFACT_TIMEOUT: Duration = Duration::from_secs(600);
const PID_MARK: &[u8] = b"hgl-ai-pid ";

/// Refresh PowerShell's `PATH` from Windows's Machine and User registry environments
/// (plus `%USERPROFILE%\.cargo\bin` if present), because a persistent OpenSSH master
/// keeps its startup environment and non-interactive sessions may omit User `PATH`
/// entries where `rustup` installs Cargo.
const PS_REFRESH_PATH: &str = "& { $p = New-Object System.Collections.Generic.List[string]; $c = if ($env:USERPROFILE) { Join-Path $env:USERPROFILE '.cargo\\bin' }; foreach ($v in @($env:PATH) + @(foreach ($t in 'Machine','User') { try { [Environment]::GetEnvironmentVariable('Path', $t) } catch {} }) + @(if ($c -and (Test-Path -LiteralPath $c -PathType Container)) { $c })) { foreach ($e in ($v -split ';')) { if ($e -and $p -notcontains $e) { $p.Add($e) } } }; $env:PATH = $p -join ';' }";

/// Removes a file or a directory tree without following a reparse point at any depth
/// (hgl-ai#1181): `Remove-Item -Recurse` deletes through a junction or a symlink nested
/// inside the tree (PowerShell/PowerShell#26913), so a directory is enumerated one level
/// at a time, which lists a link without entering it, and any link is deleted as the
/// link (`[IO.Directory]::Delete(..., $false)` or `[IO.File]::Delete`). Read-only files
/// and directories have the attribute cleared, as `Remove-Item -Force` did.
const PS_REMOVE_TREE: &str = r#"function Remove-HglTree($i) {
if ($i.Attributes -band [IO.FileAttributes]::ReparsePoint) {
if ($i.PSIsContainer) { [IO.Directory]::Delete($i.FullName, $false) } else { [IO.File]::Delete($i.FullName) }
return
}
if ($i.PSIsContainer) {
foreach ($c in @(Get-ChildItem -LiteralPath $i.FullName -Force -ErrorAction Stop)) { Remove-HglTree $c }
if ($i.Attributes -band [IO.FileAttributes]::ReadOnly) { $i.Attributes = $i.Attributes -band (-bnot [IO.FileAttributes]::ReadOnly) }
[IO.Directory]::Delete($i.FullName, $false)
} else {
if ($i.Attributes -band [IO.FileAttributes]::ReadOnly) { $i.Attributes = $i.Attributes -band (-bnot [IO.FileAttributes]::ReadOnly) }
[IO.File]::Delete($i.FullName)
}
}
"#;

/// The remote's shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    PowerShell,
    Posix,
}

impl Dialect {
    /// Check the real index, then compare on-disk files using an index freshly
    /// populated from the verified tree. No stat cache, assume-unchanged or
    /// skip-worktree bits from the recipe's index can hide edits.
    pub(crate) fn verify_tree(self, tree: &str) -> String {
        let tree = self.quote(tree);
        let git = "git --no-replace-objects -c core.fsmonitor=false -c core.sparseCheckout=false -c core.ignoreStat=false";
        let diff = "--quiet --no-ext-diff --no-textconv --ignore-submodules=untracked";
        match self {
            Self::Posix => format!(
                r#"set -e
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_COMMON_DIR
{git} diff --cached {diff} {tree} --
d=$(mktemp -d "$TMPDIR/verify.XXXXXXXX")
trap 'rm -f "$d/index" "$d/index.lock"; rmdir "$d"' EXIT
export GIT_INDEX_FILE="$d/index"
{git} read-tree {tree}
{git} diff {diff} {tree} --"#
            ),
            Self::PowerShell => format!(
                r#"$ErrorActionPreference = 'Stop'
$env:GIT_DIR = $env:GIT_WORK_TREE = $env:GIT_INDEX_FILE = $env:GIT_COMMON_DIR = $null
{git} diff --cached {diff} {tree} --
if ($LASTEXITCODE) {{ exit $LASTEXITCODE }}
$env:GIT_INDEX_FILE = Join-Path $env:TEMP ([guid]::NewGuid().ToString())
try {{
    {git} read-tree {tree}
    if ($LASTEXITCODE) {{ exit $LASTEXITCODE }}
    {git} diff {diff} {tree} --
    exit $LASTEXITCODE
}} finally {{
    Remove-Item -LiteralPath $env:GIT_INDEX_FILE -Force -ErrorAction SilentlyContinue
}}"#
            ),
        }
    }

    pub fn parse(s: &str) -> Option<Dialect> {
        match s {
            "powershell" => Some(Dialect::PowerShell),
            "sh" => Some(Dialect::Posix),
            _ => None,
        }
    }

    pub fn quote(self, s: &str) -> String {
        match self {
            Dialect::PowerShell => format!("'{}'", s.replace('\'', "''")),
            Dialect::Posix => format!("'{}'", s.replace('\'', r"'\''")),
        }
    }

    /// The command line ssh sends to run `script`.
    pub fn command(self, script: &str) -> Result<String, String> {
        let c = match self {
            Dialect::PowerShell => format!(
                "powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -EncodedCommand {}",
                encode_ps(&format!(
                    "$ProgressPreference = 'SilentlyContinue'\n{script}"
                ))
            ),
            Dialect::Posix => format!("sh -c {}", self.quote(script)),
        };
        if c.len() > MAX_COMMAND {
            Err(format!(
                "the command is {} bytes for the remote shell; the limit is {MAX_COMMAND}",
                c.len()
            ))
        } else {
            Ok(c)
        }
    }

    pub fn git(self, cwd: &str, args: &[&str]) -> String {
        let mut s = format!("git -C {}", self.quote(cwd));
        for a in args {
            s.push(' ');
            s.push_str(&self.quote(a));
        }
        match self {
            Dialect::PowerShell => {
                format!("$env:GIT_TERMINAL_PROMPT = '0'\n{s}\nexit $LASTEXITCODE")
            }
            Dialect::Posix => s,
        }
    }

    /// A step: print the shell's process id first (the tree to kill), set the
    /// environment, enter `dir`, run `run`, exit with its status.
    pub fn step(self, dir: &str, env: &[(String, String)], run: &str) -> String {
        match self {
            Dialect::PowerShell => format!(
                "$ErrorActionPreference = 'Continue'\nWrite-Output ('hgl-ai-pid ' + $PID)\n{}",
                self.step_body_after_header(dir, env, run)
            ),
            Dialect::Posix => format!("echo \"hgl-ai-pid $$\"\n{}", self.step_body(dir, env, run)),
        }
    }

    /// A recorded step's payload: no `hgl-ai-pid` line (recorded steps are killed through
    /// their container record).
    pub fn step_body(self, dir: &str, env: &[(String, String)], run: &str) -> String {
        match self {
            Dialect::PowerShell => format!(
                "$ErrorActionPreference = 'Continue'\n{}",
                self.step_body_after_header(dir, env, run)
            ),
            Dialect::Posix => {
                let mut s = String::new();
                for (k, v) in env {
                    s.push_str(&format!("export {k}={}\n", self.quote(v)));
                }
                s.push_str(&format!("cd {} || exit 1\n{run}", self.quote(dir)));
                s
            }
        }
    }

    fn step_body_after_header(self, dir: &str, env: &[(String, String)], run: &str) -> String {
        let mut s = format!("{PS_REFRESH_PATH}\n");
        for (k, v) in env {
            s.push_str(&format!("$env:{k} = {}\n", self.quote(v)));
        }
        s.push_str(&format!(
            "Set-Location -LiteralPath {} -ErrorAction Stop\n$global:LASTEXITCODE = 0\n{run}\nif (-not $?) {{ if ($LASTEXITCODE) {{ exit $LASTEXITCODE }} else {{ exit 1 }} }}\nexit $LASTEXITCODE",
            self.quote(dir)
        ));
        s
    }

    /// The command line that kills process `pid` and its descendants.
    pub fn kill_tree(self, pid: u32) -> String {
        match self {
            Dialect::PowerShell => format!("taskkill /T /F /PID {pid}"),
            Dialect::Posix => format!(
                "sh -c {}",
                self.quote(&format!(
                    "k() {{ kill -STOP \"$1\" 2>/dev/null; for c in $(pgrep -P \"$1\"); do k \"$c\"; done; kill -KILL \"$1\" 2>/dev/null; }}; k {pid}"
                ))
            ),
        }
    }

    /// A command line that only checks the remote answers.
    pub fn noop(self) -> &'static str {
        match self {
            Dialect::PowerShell => "exit 0",
            Dialect::Posix => "true",
        }
    }

    fn boot_probe(self) -> &'static str {
        match self {
            Dialect::PowerShell => {
                r#"
try {
    $os = Get-CimInstance -ClassName Win32_OperatingSystem -Property LastBootUpTime -OperationTimeoutSec 4 -ErrorAction Stop
    $boot = ([DateTimeOffset]$os.LastBootUpTime).ToUnixTimeSeconds()
    "hgl-ai-boot $boot"
} catch {}
exit 0
"#
            }
            Dialect::Posix => {
                r#"
if [ -r /proc/stat ]; then
    boot=$(awk '$1 == "btime" { print $2; exit }' /proc/stat)
else
    boot=$(sysctl -n kern.boottime 2>/dev/null | sed -n 's/^{ sec = \([0-9][0-9]*\),.*/\1/p')
fi
printf 'hgl-ai-boot %s\n' "$boot"
"#
            }
        }
    }

    pub fn exists(self, p: &str) -> String {
        match self {
            Dialect::PowerShell => format!(
                "if (Test-Path -LiteralPath {}) {{ exit 0 }} else {{ exit 1 }}",
                self.quote(p)
            ),
            Dialect::Posix => format!("test -e {}", self.quote(p)),
        }
    }

    /// A directory itself, not a link (or junction) to one.
    pub fn is_dir(self, p: &str) -> String {
        match self {
            Dialect::PowerShell => format!(
                "$i = Get-Item -LiteralPath {} -Force -ErrorAction SilentlyContinue; \
                 if ($i -and $i.PSIsContainer -and -not ($i.Attributes -band \
                 [IO.FileAttributes]::ReparsePoint)) {{ exit 0 }} else {{ exit 1 }}",
                self.quote(p)
            ),
            Dialect::Posix => format!("test -d {0} && test ! -L {0}", self.quote(p)),
        }
    }

    pub fn mkdirs(self, p: &str) -> String {
        match self {
            Dialect::PowerShell => format!(
                "New-Item -ItemType Directory -Force -Path {} | Out-Null",
                self.quote(p)
            ),
            Dialect::Posix => format!("mkdir -p {}", self.quote(p)),
        }
    }

    /// Removes `p`; an absent `p` counts as removed. A reparse point (a junction or a
    /// symlink) at any depth is removed as the link it is: `Remove-Item -Recurse` would
    /// delete through a nested one (hgl-ai#1160, hgl-ai#1181).
    ///
    /// In PowerShell only a path or drive that is not there counts as removed: any other
    /// error reading it (access denied) fails. PowerShell ends with its last statement's
    /// status, so the script exits itself, and a failure writes its message to stderr as
    /// plain text (hgl-ai#1250).
    pub fn remove(self, p: &str) -> String {
        match self {
            Dialect::PowerShell => {
                let p = self.quote(p);
                format!(
                    "{PS_REMOVE_TREE}try {{ $root = Get-Item -LiteralPath {p} -Force -ErrorAction Stop }}
catch [System.Management.Automation.ItemNotFoundException], [System.Management.Automation.DriveNotFoundException] {{ exit 0 }}
catch {{ [Console]::Error.WriteLine($_.Exception.Message); exit 1 }}
try {{ Remove-HglTree $root }} catch {{ [Console]::Error.WriteLine($_.Exception.Message); exit 1 }}
exit 0"
                )
            }
            // A test can leave directories their owner cannot change (hgl-ai#1594,
            // hgl-ai#1707): where the first pass fails, [`POSIX_OPEN_DIRS`] gives this
            // user's directories those rights and it runs again.
            Dialect::Posix => {
                let (parent, name) = match p.rsplit_once('/') {
                    Some(("", name)) => ("/", name),
                    Some(parts) => parts,
                    None => (".", p),
                };
                format!(
                    "rm -rf {p} 2>/dev/null || {{\n{POSIX_OPEN_DIRS}\
(cd -P -- {parent} && w=$(pwd -P) && hgl_open {name} \"${{w%/}}\"/{name})\n\
rm -rf {p}\n}}",
                    p = self.quote(p),
                    parent = self.quote(parent),
                    name = self.quote(name),
                )
            }
        }
    }

    pub fn has_tool(self, t: &str) -> String {
        match self {
            Dialect::PowerShell => format!(
                "{PS_REFRESH_PATH}\nif (Get-Command -Name {} -ErrorAction SilentlyContinue) {{ exit 0 }} else {{ exit 3 }}",
                self.quote(t)
            ),
            Dialect::Posix => format!(
                "if command -v -- {} >/dev/null 2>&1; then exit 0; else exit 3; fi",
                self.quote(t)
            ),
        }
    }

    pub fn version(self, t: &str) -> String {
        match self {
            Dialect::PowerShell => format!(
                "{PS_REFRESH_PATH}\nif (Get-Command {0} -ErrorAction SilentlyContinue) {{ & {0} --version 2>&1 | Select-Object -First 1 }}",
                self.quote(t)
            ),
            Dialect::Posix => format!(
                "command -v {0} >/dev/null 2>&1 && {0} --version 2>&1 | head -n 1",
                self.quote(t)
            ),
        }
    }

    /// Prints the free bytes of the volume holding `p`.
    pub fn free_bytes(self, p: &str) -> String {
        match self {
            Dialect::PowerShell => format!(
                "$d = (Get-Item -LiteralPath {}).PSDrive.Name\n(Get-PSDrive -Name $d).Free",
                self.quote(p)
            ),
            Dialect::Posix => format!(
                "df -Pk {} | awk 'NR==2 {{ print $4 * 1024 }}'",
                self.quote(p)
            ),
        }
    }

    fn cache_slots(self, path: &str) -> String {
        self.dirs(path, "cache-*")
    }

    /// The names of the directories in `path` matching `pattern` (a literal glob).
    fn dirs(self, path: &str, pattern: &str) -> String {
        let p = self.quote(path);
        match self {
            Dialect::PowerShell => format!(
                "if (!(Test-Path -LiteralPath {p} -ErrorAction Stop)) {{ exit 0 }}\n\
                 Get-ChildItem -LiteralPath {p} -Directory -Force -Filter '{pattern}' -ErrorAction Stop | ForEach-Object {{ $_.Name }}"
            ),
            Dialect::Posix => format!(
                "if [ ! -e {p} ]; then exit 0; fi\n\
                 cd {p} || exit 1\n\
                 find . ! -name . -prune -type d -name '{pattern}' -exec printf '%s\\0' {{}} +"
            ),
        }
    }

    fn cache_size(self, path: &str) -> String {
        let p = self.quote(path);
        match self {
            Dialect::PowerShell => format!(
                "if (!(Test-Path -LiteralPath {p})) {{ 0; exit 0 }}\n\
                 $size = (Get-ChildItem -LiteralPath {p} -File -Force -Recurse -ErrorAction Stop | Measure-Object -Property Length -Sum).Sum\n\
                 [uint64]$size"
            ),
            Dialect::Posix => format!(
                "if [ ! -e {p} ]; then echo 0; exit 0; fi\n\
                 size=$(du -sk {p}) || exit 1\n\
                 printf '%s\\n' \"$size\" | awk '{{ printf \"%.0f\\n\", $1 * 1024 }}'"
            ),
        }
    }

    fn checked_item(self, path: &str) -> String {
        format!(
            r#"$ErrorActionPreference='Stop'
$item=Get-Item -Force -LiteralPath {}
for ($p=$item; $null -ne $p;) {{
  if ($p.Attributes -band [IO.FileAttributes]::ReparsePoint) {{ exit 1 }}
  if ($p.PSIsContainer) {{ $p=$p.Parent }} else {{ $p=$p.Directory }}
}}"#,
            self.quote(path)
        )
    }

    /// Keep the pattern data, including when Git supplied a tracked name.
    pub fn list(self, dir: &str, pattern: &str) -> String {
        match self {
            Dialect::PowerShell => format!(
                r#"{}
Get-ChildItem -Force -LiteralPath $item.FullName -File -Filter {} | Where-Object {{ !($_.Attributes -band [IO.FileAttributes]::ReparsePoint) }} | ForEach-Object {{ "$($_.Length) $($_.LastWriteTimeUtc.Ticks) $($_.FullName)" }}"#,
                self.checked_item(dir),
                self.quote(pattern)
            ),
            Dialect::Posix => {
                let matches = if pattern.contains(['*', '?']) {
                    "case \"$name\" in $pattern) ;; *) continue ;; esac"
                } else {
                    "[ \"$name\" = \"$pattern\" ] || continue"
                };
                format!(
                    r#"dir={}; pattern={}
cd -P "$dir" && [ "$(pwd -P)" = "$dir" ] || exit 1
for f in ./* ./.[!.]* ./..?*; do
 name=${{f#./}}
 {matches}
 [ ! -L "$f" ] && [ -f "$f" ] || continue
 x=-; [ ! -x "$f" ] || x=x
 v=$(stat -c '%s %i:%y' "$f") || continue
 printf '%s %s:%s %s/%s\n' "${{v%% *}}" "$x" "$(printf '%s' "${{v#* }}" | tr ' ' _)" "$dir" "$name"
done"#,
                    self.quote(dir),
                    self.quote(pattern)
                )
            }
        }
    }

    pub fn cat(self, p: &str) -> String {
        match self {
            Dialect::PowerShell => format!(
                "{}\n$f = [IO.File]::OpenRead($item.FullName)\n$o = [Console]::OpenStandardOutput()\n$f.CopyTo($o)\n$o.Flush()\n$f.Close()",
                self.checked_item(p)
            ),
            Dialect::Posix => {
                let Some((dir, file)) = p.rsplit_once('/') else {
                    return "exit 1".into();
                };
                format!(
                    "dir={}; cd -P \"$dir\" && [ \"$(pwd -P)\" = \"$dir\" ] && dd if=./{} iflag=nofollow,nonblock status=none",
                    self.quote(dir),
                    self.quote(file)
                )
            }
        }
    }

    /// The command line of an interactive shell in `dir` with `env` (ssh with `-t`).
    pub fn interactive(self, dir: &str, env: &[(String, String)]) -> String {
        match self {
            Dialect::PowerShell => {
                let mut s = format!("{PS_REFRESH_PATH}\n");
                for (k, v) in env {
                    s.push_str(&format!("$env:{k} = {}\n", self.quote(v)));
                }
                s.push_str(&format!("Set-Location -LiteralPath {}", self.quote(dir)));
                format!(
                    "powershell -NoProfile -ExecutionPolicy Bypass -NoExit -EncodedCommand {}",
                    encode_ps(&s)
                )
            }
            Dialect::Posix => {
                let mut s = format!("cd {} || exit 1\n", self.quote(dir));
                for (k, v) in env {
                    s.push_str(&format!("export {k}={}\n", self.quote(v)));
                }
                s.push_str("exec \"${SHELL:-/bin/sh}\" -i");
                format!("sh -c {}", self.quote(&s))
            }
        }
    }
}

/// PowerShell's `-EncodedCommand`: base64 of the script in UTF-16LE.
pub fn encode_ps(script: &str) -> String {
    let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    base64::engine::general_purpose::STANDARD.encode(utf16)
}

struct Captured {
    status: Option<i32>,
    out: Vec<u8>,
    err: Vec<u8>,
    startup_missing: bool,
}

fn waiting_for_bootstrap(ack: Option<&OnceLock<Instant>>) -> bool {
    ack.is_some_and(|ack| ack.get().is_none())
}

fn bootstrap_failure(status: Option<i32>) -> String {
    match status {
        Some(code) => {
            format!("SSH exited {code} before Windows PowerShell acknowledged its script")
        }
        None => {
            "Windows PowerShell did not acknowledge its script before the startup deadline".into()
        }
    }
}

/// Run a program with a timeout, collecting stdout and stderr; `None` status when it
/// was killed for the timeout. A PowerShell stdin envelope also has a startup deadline.
fn run_with_timeout(
    mut cmd: Command,
    stdin: Option<&[u8]>,
    timeout: Duration,
    output_limit: u64,
    powershell_stdin: bool,
) -> std::io::Result<Captured> {
    let started = Instant::now();
    cmd.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    if let (Some(data), Some(mut w)) = (stdin, child.stdin.take()) {
        let data = data.to_vec();
        std::thread::spawn(move || {
            let _ = w.write_all(&data);
        });
    }
    let ack = powershell_stdin.then(|| Arc::new(OnceLock::new()));
    let out = child
        .stdout
        .take()
        .map(|pipe| reader(pipe, output_limit, None));
    let err = child
        .stderr
        .take()
        .map(|pipe| reader(pipe, output_limit, ack.clone()));
    let deadline = started + timeout;
    let startup_deadline = started + PS_BOOTSTRAP_TIMEOUT.min(timeout);
    let mut startup_timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s.code().or(Some(128 + 9)),
            Ok(None) => {}
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        }
        let now = Instant::now();
        startup_timed_out = now >= startup_deadline && waiting_for_bootstrap(ack.as_deref());
        if startup_timed_out || now >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let collect = |h: Option<std::sync::mpsc::Receiver<Vec<u8>>>| {
        h.and_then(|r| r.recv_timeout(Duration::from_secs(5)).ok())
            .unwrap_or_default()
    };
    let (out, err) = (collect(out), collect(err));
    if out.len() as u64 > output_limit || err.len() as u64 > output_limit {
        return Err(std::io::Error::other("executor output exceeds limit"));
    }
    Ok(Captured {
        status,
        out,
        err,
        startup_missing: startup_timed_out || waiting_for_bootstrap(ack.as_deref()),
    })
}

/// Consume an initial acknowledgement line without mixing it into Git output,
/// step logs or stderr diagnostics. SSH may emit diagnostics before it; bound the
/// scan even when a diagnostic has no newline.
fn pump_output(r: impl Read, ack: Option<&OnceLock<Instant>>, mut emit: impl FnMut(&[u8])) {
    let mut r = BufReader::new(r);
    if let Some(ack) = ack {
        let mut line = Vec::new();
        let mut at_line_start = true;
        loop {
            line.clear();
            if !matches!((&mut r).take(8192).read_until(b'\n', &mut line), Ok(n) if n > 0) {
                return;
            }
            if at_line_start
                && matches!(line.strip_suffix(b"\n"), Some(text)
                    if text.strip_suffix(b"\r").unwrap_or(text) == remote_owner::PS_STDIN_ACK.as_bytes())
            {
                let _ = ack.set(Instant::now());
                break;
            }
            at_line_start = line.ends_with(b"\n");
            emit(&line);
        }
    }
    while let Ok(chunk) = r.fill_buf() {
        if chunk.is_empty() {
            break;
        }
        emit(chunk);
        let len = chunk.len();
        r.consume(len);
    }
}

/// Read a pipe to its end on a thread of its own; the result arrives on the channel.
fn reader(
    r: impl Read + Send + 'static,
    limit: u64,
    ack: Option<Arc<OnceLock<Instant>>>,
) -> std::sync::mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut b = Vec::new();
        pump_output(r, ack.as_deref(), |chunk| {
            let left = limit.saturating_add(1).saturating_sub(b.len() as u64);
            b.extend_from_slice(&chunk[..left.min(chunk.len() as u64) as usize]);
        });
        let _ = tx.send(b);
    });
    rx
}

fn last_line(b: &[u8]) -> String {
    String::from_utf8_lossy(b)
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .unwrap_or("no message")
        .to_string()
}

fn parse_boot(out: &[u8]) -> Option<DateTime<Utc>> {
    let stamp = std::str::from_utf8(out)
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("hgl-ai-boot "))?
        .trim()
        .parse::<i64>()
        .ok()
        .filter(|&at| at > 0)?;
    DateTime::from_timestamp(stamp, 0)
}

struct ConnState {
    master: Option<Child>,
    dial: Dial,
    reachable: bool,
    reason: Option<String>,
    boot: Option<RemoteBoot>,
}

/// The proxy's connection to one remote: an OpenSSH master (`ControlMaster`) that this
/// process starts, checks and closes; every command goes through its control socket.
///
/// The socket is this connection's own (`<label>.<tag>.sock`, or `<tag>` where that is
/// too long; the tag names the process and connection): during a handover the outgoing and
/// incoming builders each run a master and never check, close or unlink the other's
/// (hgl-ai#1122). `<label>.sock` links to the socket of the lane's owner for borrowers;
/// a connection whose lane was handed over ([`Conn::retire_link`]) leaves it alone.
pub struct Conn {
    pub label: String,
    alias: String,
    program: PathBuf,
    socket: PathBuf,
    /// The stable name borrowers use, linked to an owner's socket while its master runs.
    link: Option<PathBuf>,
    /// The lane went to another process: this connection no longer links or unlinks
    /// `link`. Held while it does, so a retirement waits for a link change in progress.
    retired: Mutex<bool>,
    dir: PathBuf,
    log: PathBuf,
    dialect: Dialect,
    /// `false` for a borrower (`build shell`): it uses the proxy's master when there is
    /// one and never starts or stops it.
    owned: bool,
    /// Counts masters started and drops seen: a session that began under another
    /// generation lost its master, even if a new one answers now.
    generation: std::sync::atomic::AtomicU64,
    state: Mutex<ConnState>,
    reachable: tokio::sync::watch::Sender<bool>,
    /// Chooses the master's path (hgl-ai#1159); none: the alias as configured.
    router: std::sync::OnceLock<Arc<super::route::Router>>,
}

impl Conn {
    /// `dir` holds the master's log and, when short enough, its control socket.
    pub fn new(
        label: &str,
        alias: &str,
        program: PathBuf,
        dir: &Path,
        dialect: Dialect,
    ) -> std::io::Result<Arc<Conn>> {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR");
        Self::make(
            label,
            alias,
            program,
            dir,
            dialect,
            true,
            runtime.as_deref().map(Path::new),
        )
    }

    fn make(
        label: &str,
        alias: &str,
        program: PathBuf,
        dir: &Path,
        dialect: Dialect,
        owned: bool,
        runtime: Option<&Path>,
    ) -> std::io::Result<Arc<Conn>> {
        std::fs::create_dir_all(dir)?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        let runtime = runtime.filter(|p| !p.as_os_str().is_empty());
        let (socket, link) = if !owned
            && runtime.is_none()
            && dir.join(format!("{label}.sock")).as_os_str().len() > socket_limit()
        {
            (PathBuf::new(), None)
        } else if owned {
            (
                claim_socket(dir, label, runtime)?,
                control_socket(dir, label, runtime).ok(),
            )
        } else {
            (control_socket(dir, label, runtime)?, None)
        };
        let (tx, _) = tokio::sync::watch::channel(false);
        Ok(Arc::new(Conn {
            label: label.to_string(),
            alias: alias.to_string(),
            program,
            log: dir.join(format!("{label}.log")),
            socket,
            link,
            retired: Mutex::new(false),
            dir: dir.to_path_buf(),
            dialect,
            owned,
            generation: std::sync::atomic::AtomicU64::new(0),
            state: Mutex::new(ConnState {
                master: None,
                dial: Dial::Alias,
                reachable: false,
                reason: Some("not connected yet".into()),
                boot: None,
            }),
            reachable: tx,
            router: std::sync::OnceLock::new(),
        }))
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// The ssh alias this connection dials.
    pub fn alias(&self) -> &str {
        &self.alias
    }

    /// Let `router` choose the path of each master this connection starts (a LAN
    /// endpoint or Tailscale, hgl-ai#1159). Set once; a later call is ignored.
    pub fn route_via(&self, router: Arc<super::route::Router>) {
        let _ = self.router.set(router);
    }

    /// A connection that borrows the proxy's master if it runs, else connects directly.
    pub fn borrowed(
        label: &str,
        alias: &str,
        program: PathBuf,
        dir: &Path,
        dialect: Dialect,
    ) -> std::io::Result<Arc<Conn>> {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR");
        Self::make(
            label,
            alias,
            program,
            dir,
            dialect,
            false,
            runtime.as_deref().map(Path::new),
        )
    }

    /// A direct connection, without a control socket or runtime-directory lookup.
    pub fn direct(
        label: &str,
        alias: &str,
        program: PathBuf,
        dir: &Path,
        dialect: Dialect,
    ) -> std::io::Result<Arc<Conn>> {
        let mut conn = Self::make(label, alias, program, dir, dialect, false, None)?;
        Arc::get_mut(&mut conn)
            .expect("new connection is unshared")
            .socket = PathBuf::new();
        Ok(conn)
    }

    // The fixture uses a regular file for its control channel, so no
    // socket path limit or runtime directory is needed.
    #[cfg(all(test, feature = "integration"))]
    pub(crate) fn scripted_master(program: PathBuf, dir: &Path) -> Arc<Self> {
        let mut conn = Self::direct("win1", "peer", program, dir, Dialect::Posix).unwrap();
        let c = Arc::get_mut(&mut conn).unwrap();
        c.owned = true;
        c.socket = dir.join("control");
        conn
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ConnState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Options of every command that uses the master.
    pub fn opts(&self) -> Vec<OsString> {
        let path = if self.owned || self.socket.exists() {
            self.socket.display().to_string()
        } else {
            "none".into()
        };
        Self::transport_opts(&path)
    }

    fn transport_opts(path: &str) -> Vec<OsString> {
        [
            format!("ControlPath={path}"),
            "ControlMaster=no".into(),
            "BatchMode=yes".into(),
            "ConnectTimeout=15".into(),
            "ServerAliveInterval=5".into(),
            "ServerAliveCountMax=3".into(),
        ]
        .into_iter()
        .flat_map(|o| [OsString::from("-o"), o.into()])
        .collect()
    }

    pub fn command(&self, tty: bool) -> Command {
        let mut c = Command::new(&self.program);
        c.args(self.opts());
        if tty {
            c.arg("-t");
        } else {
            c.arg("-T");
        }
        c.arg(&self.alias);
        c
    }

    fn powershell_stdin_command(&self) -> Command {
        // A shared ControlMaster can lose stdin on overlapping Windows sessions.
        // Use the master's selected endpoint and host-key options on a fresh connection.
        let mut cmd = Command::new(&self.program);
        cmd.args(Self::transport_opts("none"));
        for option in self.lock().dial.opts() {
            cmd.arg("-o").arg(option);
        }
        cmd.arg("-T").arg(&self.alias);
        cmd
    }

    /// Run `cmdline` on the remote. `Ok((status, out, err))`; status `None` on a timeout.
    fn run(
        &self,
        cmdline: &str,
        stdin: Option<&[u8]>,
        timeout: Duration,
    ) -> std::io::Result<Captured> {
        let powershell_stdin = self.dialect == Dialect::PowerShell && stdin.is_some();
        let mut c = if powershell_stdin {
            self.powershell_stdin_command()
        } else {
            self.command(false)
        };
        c.arg(cmdline);
        run_with_timeout(c, stdin, timeout, u64::MAX, powershell_stdin)
    }

    fn control(&self, op: &str) -> bool {
        let mut c = Command::new(&self.program);
        c.arg("-o")
            .arg(format!("ControlPath={}", self.socket.display()))
            .args(["-O", op])
            .arg(&self.alias);
        matches!(
            run_with_timeout(c, None, Duration::from_secs(10), u64::MAX, false),
            Ok(Captured {
                status: Some(0),
                ..
            })
        )
    }

    /// The remote answers a no-op through the master.
    pub fn answers(&self) -> bool {
        matches!(
            self.run(self.dialect.noop(), None, Duration::from_secs(20)),
            Ok(Captured {
                status: Some(0),
                ..
            })
        )
    }

    /// A boot query also checks SSH. If the query cannot run, use the ordinary
    /// reachability check and keep the last known boot time.
    fn health(&self) -> Option<Option<DateTime<Utc>>> {
        let command = self.dialect.command(self.dialect.boot_probe()).ok()?;
        let mut child = self.command(false);
        child.arg(command);
        match run_with_timeout(child, None, Duration::from_secs(5), 4096, false) {
            Ok(Captured {
                status: Some(0),
                out,
                ..
            }) => Some(parse_boot(&out)),
            _ => self.answers().then_some(None),
        }
    }

    fn observe_health(&self, generation: u64, boot: Option<DateTime<Utc>>) -> bool {
        let mut state = self.lock();
        if self.generation() != generation {
            return false;
        }
        if let Some(at) = boot
            && state.boot.is_none_or(|last| at > last.at)
        {
            let previous_at = state.boot.map(|last| last.at);
            if let Some(previous_at) = previous_at {
                tracing::info!(remote = %self.label, %at, %previous_at, "observed a new remote boot");
            }
            state.boot = Some(RemoteBoot { at, previous_at });
        }
        if !state.reachable {
            state.reachable = true;
            state.reason = None;
            self.reachable.send_replace(true);
        }
        true
    }

    pub fn health_snapshot(&self) -> (bool, Option<String>, Option<RemoteBoot>) {
        let state = self.lock();
        (state.reachable, state.reason.clone(), state.boot)
    }

    pub fn reachable_boot(&self) -> Option<RemoteBoot> {
        let state = self.lock();
        state.boot.filter(|_| state.reachable)
    }

    pub fn is_reachable(&self) -> bool {
        self.lock().reachable
    }

    pub fn reason(&self) -> Option<String> {
        self.lock().reason.clone()
    }

    pub fn watch(&self) -> tokio::sync::watch::Receiver<bool> {
        self.reachable.subscribe()
    }

    /// The master generation now; see [`Conn::lost_since`].
    pub fn generation(&self) -> u64 {
        self.generation.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// A session begun at generation `g` ended with ssh's own failure (255): it lost its
    /// connection if the master changed since (a reconnect may already answer), the owned
    /// master or its control socket is gone, or the remote does not answer now.
    pub fn lost_since(&self, g: u64) -> bool {
        self.generation() != g
            || (self.owned && (!self.master_alive() || !self.control("check")))
            || !self.answers()
    }

    fn master_alive(&self) -> bool {
        let mut s = self.lock();
        match s.master.as_mut() {
            Some(c) => matches!(c.try_wait(), Ok(None)),
            None => false,
        }
    }

    /// Mark the remote unreachable (a command saw the connection drop).
    pub fn mark_down(&self, reason: impl Into<String>) {
        let mut state = self.lock();
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        state.reachable = false;
        state.reason = Some(reason.into());
        self.reachable.send_replace(false);
    }

    /// The connection is up: this process's master runs and the remote answers, or, for a
    /// connection without a master of this process (a borrowed or direct one), the remote
    /// answers through the master it borrows or on a session of its own.
    pub fn check(&self) -> bool {
        let generation = self.generation();
        let ok = if self.owned {
            let alive = {
                let mut s = self.lock();
                match s.master.as_mut() {
                    Some(c) => matches!(c.try_wait(), Ok(None)),
                    None => false,
                }
            };
            alive
                && self.control("check")
                && self
                    .health()
                    .is_some_and(|boot| self.observe_health(generation, boot))
        } else {
            // No master child to check: answering is the whole test, as in
            // `connect_via`'s borrower branch. The missing master is not a drop, and
            // treating it as one would mark a healthy connection down every check.
            self.answers() && self.observe_health(generation, None)
        };
        if !ok && self.is_reachable() {
            self.mark_down("the connection dropped");
        }
        ok
    }

    /// Start the master (after closing a stale one) and wait until it answers.
    pub fn connect(&self) -> Result<(), String> {
        self.connect_via(&Dial::Alias)
    }

    /// [`Conn::connect`], with the master dialling `dial`. A borrower never starts a
    /// master, so it ignores `dial`.
    pub fn connect_via(&self, dial: &Dial) -> Result<(), String> {
        if !self.owned {
            let generation = self.generation();
            return if self.answers() && self.observe_health(generation, None) {
                Ok(())
            } else {
                self.mark_down("the remote does not answer");
                Err("the remote does not answer".into())
            };
        }
        if self.check() {
            return Ok(());
        }
        self.stop_master();
        let log = std::fs::File::create(&self.log).map_err(|e| e.to_string())?;
        let mut c = Command::new(&self.program);
        for o in [
            format!("ControlPath={}", self.socket.display()),
            "ControlMaster=yes".into(),
            "ControlPersist=no".into(),
            "BatchMode=yes".into(),
            "ConnectTimeout=15".into(),
            "ServerAliveInterval=5".into(),
            "ServerAliveCountMax=3".into(),
        ]
        .into_iter()
        .chain(dial.opts())
        {
            c.arg("-o").arg(o);
        }
        c.args(["-N", "-T"])
            .arg(&self.alias)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log);
        let child = c.spawn().map_err(|e| format!("starting ssh: {e}"))?;
        {
            let mut state = self.lock();
            state.master = Some(child);
            state.dial = dial.clone();
        }
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let exited = {
                let mut s = self.lock();
                matches!(
                    s.master.as_mut().map(|c| c.try_wait()),
                    Some(Ok(Some(_))) | None
                )
            };
            if exited {
                self.lock().master = None;
                let why = std::fs::read(&self.log)
                    .map(|b| last_line(&b))
                    .unwrap_or_else(|_| "ssh exited".into());
                self.mark_down(why.clone());
                return Err(why);
            }
            let generation = self.generation();
            if self.control("check")
                && let Some(boot) = self.health()
            {
                self.publish_link();
                if self.observe_health(generation, boot) {
                    return Ok(());
                }
            }
            if Instant::now() >= deadline {
                self.stop_master();
                self.mark_down("the connection did not come up within 20s");
                return Err("the connection did not come up within 20s".into());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// The lane of this connection went to another builder process (a handover): from now
    /// on only that process points `<label>.sock` at its master; this one never changes it.
    pub fn retire_link(&self) {
        *self.retired.lock().unwrap_or_else(|e| e.into_inner()) = true;
    }

    /// Point the borrowers' name at this process's socket (replacing it atomically), while
    /// this process owns the lane.
    fn publish_link(&self) {
        let Some(link) = &self.link else { return };
        let retired = self.retired.lock().unwrap_or_else(|e| e.into_inner());
        if *retired {
            return;
        }
        let mut tmp = link.clone().into_os_string();
        // This connection's own socket name: no other live connection writes this file.
        tmp.push(".");
        tmp.push(self.socket.file_name().unwrap_or_default());
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        let _ = std::fs::remove_file(&tmp);
        if let Err(e) = std::os::unix::fs::symlink(&self.socket, &tmp)
            .and_then(|()| std::fs::rename(&tmp, link))
        {
            tracing::warn!(
                "linking {} to {}: {e}",
                link.display(),
                self.socket.display()
            );
            let _ = std::fs::remove_file(&tmp);
        }
    }

    /// Close this process's own master and remove its socket, and the borrowers' link
    /// while it still names it. Another process's master is never touched.
    fn stop_master(&self) {
        if self.socket.exists() || self.lock().master.is_some() {
            let _ = self.control("exit");
        }
        if let Some(mut c) = self.lock().master.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        let _ = std::fs::remove_file(&self.socket);
        let retired = self.retired.lock().unwrap_or_else(|e| e.into_inner());
        // Only the lane's owner changes the link: no other process replaces it meanwhile.
        if !*retired
            && let Some(link) = &self.link
            && std::fs::read_link(link).is_ok_and(|to| to == self.socket)
        {
            let _ = std::fs::remove_file(link);
        }
    }

    /// Close the master connection.
    pub fn close(&self) {
        if !self.owned {
            return;
        }
        self.stop_master();
        self.mark_down("closed");
    }
}

fn control_socket(dir: &Path, label: &str, runtime: Option<&Path>) -> std::io::Result<PathBuf> {
    let socket = dir.join(format!("{label}.sock"));
    if socket.as_os_str().len() <= socket_limit() {
        return Ok(socket);
    }
    let runtime = runtime.filter(|p| p.is_absolute()).ok_or_else(|| {
        std::io::Error::other("control socket path is too long and XDG_RUNTIME_DIR is unavailable")
    })?;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let metadata = std::fs::metadata(runtime)?;
    // SAFETY: geteuid has no preconditions.
    if !metadata.is_dir()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
    {
        return Err(std::io::Error::other(
            "XDG_RUNTIME_DIR must be a private directory owned by the current user",
        ));
    }
    let sockets = runtime.join("hgl-ai");
    let mut builder = std::fs::DirBuilder::new();
    use std::os::unix::fs::DirBuilderExt;
    builder.mode(0o700);
    match builder.create(&sockets) {
        Ok(()) => (),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e),
    }
    let metadata = std::fs::symlink_metadata(&sockets)?;
    if !metadata.is_dir()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.permissions().mode() & 0o077 != 0
    {
        return Err(std::io::Error::other(
            "control socket directory is not private",
        ));
    }
    let socket = fallback_socket(&sockets, &std::fs::canonicalize(dir)?, label);
    if socket.as_os_str().len() > socket_limit() {
        return Err(std::io::Error::other(
            "XDG_RUNTIME_DIR is too long for a control socket",
        ));
    }
    Ok(socket)
}

/// Base-36 digits: socket names are short and case-insensitive file systems keep them apart.
const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";

/// Owned sockets of this process's live connections (hgl-ai#1122): a slot is reused only
/// once the connection that held it has dropped.
static CLAIMED: Mutex<std::collections::BTreeSet<PathBuf>> =
    Mutex::new(std::collections::BTreeSet::new());

/// The tag of slot `slot` of this process: its PID in five base-36 digits (any Linux or
/// macOS PID) and the slot in `width` base-36 digits. Unique among the processes of the
/// host (a fixed-width PID first); no dot, so it never looks like another file here.
fn owner_tag(slot: usize, width: u32) -> String {
    let mut tag = format!("{:0>5}", base36(std::process::id()));
    for i in (0..width).rev() {
        tag.push(DIGITS[slot / DIGITS.len().pow(i) % DIGITS.len()] as char);
    }
    tag
}

/// The slot digits a bare tag has room for in `dir` (one to three): every label whose
/// `<label>.sock` fits there shares this width, so labels of two or more characters
/// share at least 36² names and one-character labels (36 of them at most) 36.
fn slot_width(dir: &Path) -> u32 {
    let room = socket_limit().saturating_sub(dir.as_os_str().len() + 1);
    room.saturating_sub(5).clamp(1, 3) as u32
}

/// A socket for a new owned connection to `label`: the first slot no live connection of
/// this process holds at that path. Its name stays within the budget [`own_socket`]
/// states, however many connections came before.
fn claim_socket(dir: &Path, label: &str, runtime: Option<&Path>) -> std::io::Result<PathBuf> {
    let mut claimed = CLAIMED.lock().unwrap_or_else(|e| e.into_inner());
    let width = slot_width(dir);
    let slots = DIGITS.len().pow(width);
    for slot in 0..slots {
        let socket = own_socket(dir, label, &owner_tag(slot, width), runtime)?;
        if claimed.insert(socket.clone()) {
            return Ok(socket);
        }
    }
    Err(std::io::Error::other(format!(
        "{label}: this process already holds {slots} connections there"
    )))
}

/// Give back a socket [`claim_socket`] returned.
fn release_socket(socket: &Path) {
    CLAIMED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(socket);
}

/// An owned connection's socket: `<label>.<tag>.sock` where it fits, else `<tag>` (its
/// slot width fits wherever `<label>.sock` does), else in the private runtime directory
/// as [`control_socket`] does.
fn own_socket(
    dir: &Path,
    label: &str,
    tag: &str,
    runtime: Option<&Path>,
) -> std::io::Result<PathBuf> {
    for name in [format!("{label}.{tag}.sock"), tag.to_string()] {
        let socket = dir.join(name);
        if socket.as_os_str().len() <= socket_limit() {
            return Ok(socket);
        }
    }
    control_socket(dir, &format!("{label}.{tag}"), runtime)
}

fn base36(mut n: u32) -> String {
    let digits = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut out = Vec::new();
    loop {
        out.push(digits[(n % 36) as usize]);
        n /= 36;
        if n == 0 {
            break;
        }
    }
    out.reverse();
    String::from_utf8(out).expect("ASCII")
}

fn socket_limit() -> usize {
    // OpenSSH appends a dot and 16 random characters before bind, plus NUL.
    // SAFETY: zero is a valid sockaddr_un value; only the array length is read.
    let address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_path.len() - 18
}

fn fallback_socket(sockets: &Path, dir: &Path, label: &str) -> PathBuf {
    let mut hash = Sha256::new();
    use std::os::unix::ffi::OsStrExt;
    hash.update(dir.as_os_str().as_bytes());
    hash.update([0]);
    hash.update(label.as_bytes());
    sockets.join(format!("{}.sock", hex::encode(&hash.finalize()[..16])))
}

impl Drop for Conn {
    fn drop(&mut self) {
        if let Some(mut c) = self.lock().master.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        if self.owned {
            release_socket(&self.socket);
        }
    }
}

/// Keep `conn` up until `stop`: check it every `every`, and when it is down reconnect
/// with backoff (2 s doubling to 5 min). `kick` asks for a check now.
pub async fn supervise(
    conn: Arc<Conn>,
    every: Duration,
    kick: Arc<tokio::sync::Notify>,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    let mut backoff = Duration::from_secs(2);
    loop {
        if *stop.borrow() {
            break;
        }
        let c = conn.clone();
        let up = tokio::task::spawn_blocking(move || c.check())
            .await
            .unwrap_or(false);
        let wait = if up {
            backoff = Duration::from_secs(2);
            every
        } else {
            let connected = match conn.router.get() {
                Some(r) => r.connect(&conn).await,
                None => {
                    let c = conn.clone();
                    tokio::task::spawn_blocking(move || c.connect().map(|()| "ssh alias".into()))
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()))
                }
            };
            match connected {
                Ok(path) => {
                    // The chosen path: logged at info by default (docs/lan-paths.md).
                    tracing::info!(target: "hgl_ai_builder::exec::route", remote = %conn.label, "connected: {path}");
                    backoff = Duration::from_secs(2);
                    every
                }
                Err(e) => {
                    tracing::warn!(remote = %conn.label, "unreachable: {e}; retrying in {backoff:?}");
                    let w = backoff;
                    backoff = (backoff * 2).min(Duration::from_secs(300));
                    w
                }
            }
        };
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = kick.notified() => {}
            _ = stop.changed() => {}
        }
    }
    let c = conn.clone();
    let _ = tokio::task::spawn_blocking(move || c.close()).await;
}

/// A remote step left behind after a dropped connection or unreachable kill.
enum Orphan {
    /// Unrecorded `Ssh` (existing behavior): a remote shell PID.
    Pid(u32),
    /// Recorded `Ssh` (BUILD-19): a recorded command's nonce, killed via guarded command.
    Recorded(String),
}

/// The binary a POSIX remote runs as its helper ([`remote_helper`], hgl-ai#1445): this
/// process's own executable unless [`set_helper_source`] named another.
static HELPER_SOURCE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
/// How long staging the helper may take.
const HELPER_STAGE_TIMEOUT: Duration = Duration::from_secs(600);

/// Stage `path` as the remote helper of every POSIX lane in this process instead of its
/// own executable: tests, whose executable is a test harness. The first call holds.
#[doc(hidden)]
pub fn set_helper_source(path: PathBuf) {
    let _ = HELPER_SOURCE.set(path);
}

/// The helper's bytes and the name it is staged under (`hgl-ai-helper-<sha256 prefix>`).
fn helper_image() -> Result<(Vec<u8>, String), String> {
    let path = match HELPER_SOURCE.get() {
        Some(p) => p.clone(),
        // The running image, also once an upgrade replaced its file.
        None if cfg!(target_os = "linux") => PathBuf::from("/proc/self/exe"),
        None => std::env::current_exe().map_err(|e| format!("locating this executable: {e}"))?,
    };
    let bytes = std::fs::read(&path)
        .map_err(|e| format!("reading the remote helper {}: {e}", path.display()))?;
    let digest = Sha256::digest(&bytes);
    Ok((
        bytes,
        format!("hgl-ai-helper-{}", hex::encode(&digest[..12])),
    ))
}

/// The Rust names (`std::env::consts`) of a remote's `uname -s` and `uname -m`.
fn remote_target(system: &str, machine: &str) -> (String, String) {
    let os = match system.trim() {
        "Linux" => "linux".to_string(),
        "Darwin" => "macos".to_string(),
        s => s.to_ascii_lowercase(),
    };
    let arch = match machine.trim() {
        "x86_64" | "amd64" => "x86_64".to_string(),
        "aarch64" | "arm64" => "aarch64".to_string(),
        m => m.to_string(),
    };
    (os, arch)
}

/// Ownership and replaceable-root state of a recorded remote lane (docs/build.md §2b,
/// BUILD-19).
struct RemoteOwnership {
    /// Unique identifier of this proxy instance (makes retrying exclusive marker creation
    /// idempotent after an SSH drop mid-takeover).
    instance_id: String,
    /// The staged remote helper of a POSIX remote and the connection generation it was
    /// checked under: checked again after a reconnect.
    helper: Mutex<Option<(u64, String)>>,
    /// `owner/<locks>.<generation>`, bound from the lane's hub lease before takeover.
    owner: Mutex<Option<OwnerMarker>>,
    /// Late Windows launches must be fenced before another command uses their roots.
    cancelled_starts: Mutex<Vec<(OwnerMarker, String)>>,
    /// Current generation of replaceable roots (`jobs.<n>`, `clone.<n>`).
    generation: AtomicU64,
}

/// A remote host built over ssh.
pub struct ShellExecutor {
    target: Target,
    platform: Platform,
    dialect: Dialect,
    work_dir: String,
    sdk: BTreeMap<String, String>,
    kick: Arc<tokio::sync::Notify>,
    /// Remote step shells whose session dropped: killed at the next cleanup.
    orphans: Mutex<Vec<Orphan>>,
    /// Bytes of artifacts one step may bring back.
    artifact_limit: u64,
    /// `Some` for a builder service lane (BUILD-19); `None` for `build shell` (BUILD-14)
    /// and unrecorded callers.
    recorded: Option<RemoteOwnership>,
    proxy_git: crate::git::Git,
}

/// Authenticated materialization on the proxy. The scratch tree stays on
/// the proxy until the receiver has installed its submodule bundles.
pub(crate) struct ProxySubmodules {
    scratch: tempfile::TempDir,
    tree: String,
    modules: Vec<SubmoduleBundle>,
}

struct SubmoduleBundle {
    parent: String,
    path: String,
    name: String,
    head: String,
    bundle: PathBuf,
}

pub fn supported(platform: Platform) -> std::io::Result<()> {
    if platform == Platform::Macos {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "Seatbelt builder-step requires a native macOS builder",
        ));
    }
    Ok(())
}

pub use ShellExecutor as Ssh;

/// Both targets keep every workspace operation on the far side of the credential boundary.
enum Target {
    Ssh(Arc<Conn>),
    Container { locks: PathBuf, digest: String },
}

impl ShellExecutor {
    pub fn new(
        platform: Platform,
        dialect: Dialect,
        work_dir: &str,
        sdk: BTreeMap<String, String>,
        conn: Arc<Conn>,
    ) -> Self {
        Self {
            platform,
            dialect,
            work_dir: work_dir.trim_end_matches(['/', '\\']).to_string(),
            sdk,
            target: Target::Ssh(conn),
            kick: Arc::new(tokio::sync::Notify::new()),
            orphans: Mutex::new(Vec::new()),
            artifact_limit: ARTIFACT_LIMIT,
            recorded: None,
            proxy_git: Default::default(),
        }
    }

    /// A builder service's remote lane (docs/build.md §2b, BUILD-19): ownership by
    /// `owner/<locks>.<generation>`, every mutating and kill command recorded and guarded,
    /// and replaceable roots (`jobs.<n>`, `clone.<n>`). `build shell` (BUILD-14) stays
    /// unrecorded.
    pub fn recorded(mut self) -> Self {
        let instance_id = super::launch::new_nonce().unwrap_or_else(|_| {
            format!(
                "{:016x}{:016x}",
                std::process::id() as u64,
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos() as u64)
            )
        });
        self.recorded = Some(RemoteOwnership {
            instance_id,
            helper: Mutex::new(None),
            owner: Mutex::new(None),
            cancelled_starts: Mutex::new(Vec::new()),
            generation: AtomicU64::new(1),
        });
        self
    }

    /// [`Ssh::recorded`] with its owner marker already bound (tests and direct callers).
    pub fn with_owner(self, owner: OwnerMarker) -> Self {
        let s = self.recorded();
        if let Some(rec) = &s.recorded {
            *rec.owner.lock().unwrap_or_else(|e| e.into_inner()) = Some(owner);
        }
        s
    }

    /// The remote owner marker bound to this executor, when recorded and set.
    pub fn owner(&self) -> Option<OwnerMarker> {
        self.recorded
            .as_ref()
            .and_then(|r| *r.owner.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// The lane's current generation of replaceable roots, when recorded.
    pub fn generation(&self) -> Option<u64> {
        self.recorded
            .as_ref()
            .map(|r| r.generation.load(Ordering::SeqCst))
    }

    /// Where job directories are made on the remote: `jobs.<n>` when recorded, else `jobs`.
    pub fn jobs_dir(&self) -> String {
        match self.generation() {
            Some(n) => format!("{}/jobs.{n}", self.work_dir),
            None => format!("{}/jobs", self.work_dir),
        }
    }

    /// Where shared clones live on the remote: `clone.<n>` when recorded, else `clones`.
    pub fn clones_dir(&self) -> String {
        match self.generation() {
            Some(n) => format!("{}/clone.{n}", self.work_dir),
            None => format!("{}/clones", self.work_dir),
        }
    }

    /// A smaller artifact budget than [`ARTIFACT_LIMIT`] (tests).
    pub fn with_artifact_limit(mut self, bytes: u64) -> Ssh {
        self.artifact_limit = bytes;
        self
    }

    #[cfg(feature = "integration")]
    pub fn with_proxy_git(mut self, git: crate::git::Git) -> Self {
        self.proxy_git = git;
        self
    }

    /// The SSH connection supplied to the public constructor.
    pub fn conn(&self) -> &Arc<Conn> {
        match &self.target {
            Target::Ssh(conn) => conn,
            Target::Container { .. } => unreachable!("container constructor exposes only Executor"),
        }
    }

    pub fn container(
        locks: PathBuf,
        digest: String,
        sdk: BTreeMap<String, String>,
    ) -> impl Executor {
        Self {
            platform: Platform::Linux,
            dialect: Dialect::Posix,
            work_dir: "/work/builder".into(),
            sdk,
            target: Target::Container { locks, digest },
            kick: Arc::new(tokio::sync::Notify::new()),
            orphans: Mutex::new(Vec::new()),
            artifact_limit: ARTIFACT_LIMIT,
            recorded: None,
            proxy_git: Default::default(),
        }
    }

    fn command(&self, tty: bool) -> Command {
        match &self.target {
            Target::Ssh(conn) => conn.command(tty),
            Target::Container { .. } => {
                // Only arguments cross this boundary. Recipe environment assignments and
                // cwd take effect after setpriv, including when CapCommand rebuilds argv.
                let mut cmd = Command::new("/usr/local/bin/hgl-builder-step");
                cmd.args(["/bin/sh", "-c"]);
                cmd
            }
        }
    }

    /// Notified when a command sees the connection drop, for [`supervise`].
    pub fn kick(&self) -> Arc<tokio::sync::Notify> {
        self.kick.clone()
    }

    pub fn dialect(&self) -> Dialect {
        self.dialect
    }

    /// Run `script` on the remote (read-only or unrecorded).
    fn exec(&self, script: &str, timeout: Duration) -> Result<Out, HostError> {
        let cmdline = self.dialect.command(script).map_err(HostError::Failed)?;
        self.exec_line(&cmdline, timeout)
    }

    fn exec_line(&self, cmdline: &str, timeout: Duration) -> Result<Out, HostError> {
        self.exec_raw(cmdline, None, timeout, None)
    }

    fn exec_guarded(&self, cmd: &RemoteCmd, timeout: Duration) -> Result<Out, HostError> {
        Self::check_guarded(self.exec_raw(&cmd.cmdline, cmd.stdin.as_deref(), timeout, None)?)
    }

    fn check_guarded(out: Out) -> Result<Out, HostError> {
        if let Some(why) = remote_owner::parse_fenced(out.code, &out.stderr) {
            return Err(HostError::Failed(format!("remote ownership lost: {why}")));
        }
        if let Some(why) = remote_owner::parse_owner_exists(out.code, &out.stderr) {
            return Err(HostError::Failed(format!(
                "remote owner marker conflict: {why}"
            )));
        }
        Ok(out)
    }

    fn exec_owner_step(
        &self,
        step: &str,
        cmd: Result<RemoteCmd, String>,
        timeout: Duration,
    ) -> Result<Out, HostError> {
        let started = Instant::now();
        let result = cmd
            .map_err(HostError::Failed)
            .and_then(|cmd| self.exec_guarded(&cmd, timeout));
        log_startup_step(
            &self.conn().label,
            step,
            started.elapsed(),
            result.as_ref().is_ok_and(|out| out.ok),
        );
        result.map_err(|e| owner_step_error(step, e))
    }

    fn require_owner(&self) -> Result<(&RemoteOwnership, OwnerMarker), HostError> {
        let rec = self
            .recorded
            .as_ref()
            .ok_or_else(|| HostError::Failed("remote executor is not recorded".into()))?;
        let owner = (*rec.owner.lock().unwrap_or_else(|e| e.into_inner()))
            .ok_or_else(|| HostError::Failed("remote owner marker is not set".into()))?;
        Ok((rec, owner))
    }

    /// Run a mutating remote command: recorded and guarded by `owner/<locks>.<generation>`
    /// when this executor is recorded, else run directly via [`Self::exec`].
    fn exec_recorded(
        &self,
        what: &str,
        roots: &[String],
        script: &str,
        timeout: Duration,
    ) -> Result<Out, HostError> {
        if self.recorded.is_none() {
            return self.exec(script, timeout);
        }
        self.fence_windows_starts(None)?;
        let (_, owner) = self.require_owner()?;
        let helper = self.helper()?;
        let nonce = super::launch::new_nonce()
            .map_err(|e| HostError::Failed(format!("generating remote record nonce: {e}")))?;
        let cmd = remote_owner::recorded_command(
            self.dialect,
            &self.work_dir,
            owner,
            helper.as_deref(),
            &nonce,
            what,
            roots,
            script,
        )
        .map_err(HostError::Failed)?;
        Self::check_guarded(self.exec_raw(
            &cmd.cmdline,
            cmd.stdin.as_deref(),
            timeout,
            Some((owner, &nonce)),
        )?)
    }

    /// The staged remote helper of a recorded POSIX lane, staged or checked once per
    /// connection (a reconnect checks it again); `None` for PowerShell and unrecorded
    /// executors, which need none.
    fn helper(&self) -> Result<Option<String>, HostError> {
        let (Some(rec), Dialect::Posix, Target::Ssh(conn)) =
            (&self.recorded, self.dialect, &self.target)
        else {
            return Ok(None);
        };
        let g = conn.generation();
        if let Some((at, path)) = &*rec.helper.lock().unwrap_or_else(|e| e.into_inner())
            && *at == g
        {
            return Ok(Some(path.clone()));
        }
        let path = self.stage_helper()?;
        *rec.helper.lock().unwrap_or_else(|e| e.into_inner()) = Some((g, path.clone()));
        Ok(Some(path))
    }

    /// [`Self::helper`] as a startup step, logged with its time.
    fn startup_helper(&self) -> Result<Option<String>, HostError> {
        let step = "staging the remote helper";
        let started = Instant::now();
        let result = self.helper();
        if self.dialect == Dialect::Posix && self.recorded.is_some() {
            log_startup_step(&self.conn().label, step, started.elapsed(), result.is_ok());
        }
        result.map_err(|e| owner_step_error(step, e))
    }

    /// Stage this proxy's own binary as the remote helper, `work_dir/bin/<name>`, unless
    /// the remote already holds it: the remote's system and machine must be the proxy's,
    /// and the staged file must answer `probe` as a helper of this protocol does. The file
    /// is written whole to a private name and moved into place, so a dropped connection
    /// leaves no partial helper under its name. Not recorded: a record needs the helper,
    /// and two writers of one name write the same bytes.
    fn stage_helper(&self) -> Result<String, HostError> {
        let d = self.dialect;
        let out = self.exec_line("uname -s; uname -m", SHORT)?;
        let mut lines = out.stdout.lines();
        let (os, arch) = remote_target(lines.next().unwrap_or(""), lines.next().unwrap_or(""));
        let (here_os, here_arch) = (std::env::consts::OS, std::env::consts::ARCH);
        if !out.ok || os != here_os || arch != here_arch {
            return Err(HostError::Failed(format!(
                "the remote is {}/{} and this proxy {here_os}/{here_arch}: a POSIX remote \
                 runs the proxy's own hgl-ai as its helper, so its proxy must be of the \
                 same system and machine",
                crate::redact::single_line(&os, 40),
                crate::redact::single_line(&arch, 40),
            )));
        }
        let (bytes, name) = helper_image().map_err(HostError::Failed)?;
        let dir = format!("{}/bin", self.work_dir);
        let path = format!("{dir}/{name}");
        let want = remote_helper::probe_line(here_os, here_arch);
        let answers = |what: &str| -> Result<bool, HostError> {
            let out = self.exec_line(&format!("{} {HELPER_ARG} probe", d.quote(&path)), SHORT)?;
            if out.ok && out.stdout.trim() == want {
                return Ok(true);
            }
            tracing::debug!(builder = %self.conn().label, what, "the remote helper does not answer");
            Ok(false)
        };
        if answers("staged")? {
            return Ok(path);
        }
        let script = format!(
            "umask 077\n\
d={dir_q}\n\
p=\"$d/{name}.part.$$\"\n\
mkdir -p \"$d\" && cat > \"$p\" && [ \"$(wc -c < \"$p\" | tr -d ' ')\" = {len} ] && \
chmod 700 \"$p\" && mv -f \"$p\" {path_q} || {{ rm -f \"$p\"; exit 1; }}\n",
            dir_q = d.quote(&dir),
            path_q = d.quote(&path),
            len = bytes.len(),
        );
        let cmdline = d.command(&script).map_err(HostError::Failed)?;
        let out = self.exec_raw(&cmdline, Some(&bytes), HELPER_STAGE_TIMEOUT, None)?;
        if !out.ok {
            return Err(HostError::Failed(format!(
                "copying the helper to the remote: {}",
                failure(&out)
            )));
        }
        if !answers("copied")? {
            return Err(HostError::Failed(format!(
                "the remote helper {name} does not run on the remote"
            )));
        }
        Ok(path)
    }

    fn verify_owner(&self) -> Result<(), HostError> {
        let (_, owner) = self.require_owner()?;
        let cmd = remote_owner::guarded_script(self.dialect, &self.work_dir, owner, "exit 0")
            .map_err(HostError::Failed)?;
        let out = self.exec_guarded(&cmd, SHORT)?;
        if out.ok {
            Ok(())
        } else {
            Err(HostError::Failed(format!(
                "verifying remote owner {}: {}",
                owner.file_name(),
                failure(&out)
            )))
        }
    }

    /// Guarded kill of our own recorded command identified by `nonce`: returns `Ok(true)`
    /// once its record was seen and drained, `Ok(false)` when its record does not exist
    /// yet (still starting), or `Err` on unreachable / fenced.
    fn kill_recorded_nonce(&self, nonce: &str) -> Result<bool, HostError> {
        let (_, owner) = self.require_owner()?;
        let helper = self.helper()?;
        let cmd = remote_owner::guarded_kill_own_record(
            self.dialect,
            &self.work_dir,
            owner,
            helper.as_deref(),
            nonce,
            remote_owner::GRACE_SECS,
        )
        .map_err(HostError::Failed)?;
        let out = self.exec_guarded(&cmd, SHORT)?;
        if !out.ok {
            return Err(HostError::Failed(format!(
                "killing recorded remote command {nonce}: {}",
                failure(&out)
            )));
        }
        Ok(remote_owner::parse_kv_usize(&out.stdout, "missing") != Some(1))
    }

    fn fence_windows_starts(&self, start: Option<(OwnerMarker, &str)>) -> Result<(), HostError> {
        if self.dialect != Dialect::PowerShell {
            return Ok(());
        }
        let Some(rec) = &self.recorded else {
            return Ok(());
        };
        let mut pending = rec
            .cancelled_starts
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some((owner, nonce)) = start {
            pending.push((owner, nonce.into()));
        }
        while let Some((owner, nonce)) = pending.last() {
            let cmd = remote_owner::cancel_windows_start(&self.work_dir, *owner, nonce)
                .map_err(HostError::Failed)?;
            let out = self.exec_guarded(&cmd, SHORT)?;
            if !out.ok
                || (remote_owner::parse_kv_usize(&out.stdout, "missing") != Some(1)
                    && remote_owner::parse_kv_usize(&out.stdout, "empty") != Some(1))
            {
                return Err(HostError::Failed(format!(
                    "could not fence Windows PowerShell start {nonce}: {}",
                    failure(&out)
                )));
            }
            pending.pop();
        }
        Ok(())
    }

    fn fence_windows_failure(&self, start: Option<(OwnerMarker, &str)>, why: String) -> String {
        if let Some(start) = start
            && let Err(e) = self.fence_windows_starts(Some(start))
        {
            let (HostError::Failed(detail) | HostError::Unreachable(detail)) = e;
            return format!("{why}; fencing pending: {detail}");
        }
        why
    }

    fn exec_raw(
        &self,
        cmdline: &str,
        stdin: Option<&[u8]>,
        timeout: Duration,
        start: Option<(OwnerMarker, &str)>,
    ) -> Result<Out, HostError> {
        let Target::Ssh(conn) = &self.target else {
            let mut cmd = self.command(false);
            cmd.arg(cmdline);
            let Captured {
                status, out, err, ..
            } = run_with_timeout(cmd, stdin, timeout, 4 << 20, false)
                .map_err(|e| HostError::Failed(format!("starting container command: {e}")))?;
            let code =
                status.ok_or_else(|| HostError::Failed("container command timed out".into()))?;
            // A workspace's Git config, hooks and helpers can write arbitrary
            // diagnostics. Preserve the stderr indicator used for path filters.
            return Ok(Out {
                ok: code == 0,
                code: Some(code),
                stdout: String::from_utf8_lossy(&out).into_owned(),
                stderr: if err.is_empty() {
                    String::new()
                } else {
                    format!("container command diagnostic (exit {code})")
                },
            });
        };
        let g = conn.generation();
        let Captured {
            status,
            out,
            err,
            startup_missing,
        } = conn
            .run(cmdline, stdin, timeout)
            .map_err(|e| HostError::Failed(format!("running ssh: {e}")))?;
        if startup_missing {
            return Err(HostError::Failed(
                self.fence_windows_failure(start, bootstrap_failure(status)),
            ));
        }
        if stdin.is_some()
            && self.dialect == Dialect::PowerShell
            && matches!(status, None | Some(SSH_FAILED))
            && let Some(start) = start
        {
            self.fence_windows_starts(Some(start))?;
        }
        match status {
            // A command that never ended: the connection, unless the remote answers.
            None if !conn.answers() => {
                let why = format!("no answer within {timeout:?}");
                conn.mark_down(why.clone());
                self.kick.notify_one();
                Err(HostError::Unreachable(why))
            }
            None => Err(HostError::Failed(format!(
                "a remote command took longer than {timeout:?}"
            ))),
            Some(SSH_FAILED) if conn.lost_since(g) => {
                let why = last_line(&err);
                conn.mark_down(why.clone());
                self.kick.notify_one();
                Err(HostError::Unreachable(why))
            }
            Some(code) => Ok(Out {
                ok: code == 0,
                code: Some(code),
                stdout: String::from_utf8_lossy(&out).into_owned(),
                stderr: String::from_utf8_lossy(&err).into_owned(),
            }),
        }
    }

    fn reachable(&self) -> Result<(), HostError> {
        match &self.target {
            Target::Ssh(c) if !c.is_reachable() => Err(HostError::Unreachable(
                c.reason().unwrap_or_else(|| "unreachable".into()),
            )),
            _ => Ok(()),
        }
    }

    /// Use the proxy's Git configuration to fetch. Only a bundle of the pinned
    /// objects crosses the SSH connection.
    fn fetch_proxy_bundle(
        &self,
        conn: &Conn,
        clone: &str,
        job: &str,
        c: &Checkout,
    ) -> Result<CheckoutSource, Prep> {
        if c.worktree.is_some() {
            return Err(Prep::NotRun(
                "a Windows checkout needs a head on origin".into(),
            ));
        }
        let scratch = tempfile::Builder::new()
            .prefix("source-")
            .tempdir_in(&conn.dir)
            .map_err(|e| Prep::NotRun(format!("creating proxy Git scratch: {e}")))?;
        let git = super::local::Local::new(
            scratch.path().to_path_buf(),
            BTreeMap::new(),
            self.proxy_git.clone(),
        );
        // Use the normal checkout on the authenticated side, including Git's
        // relative URL resolution and recursive pinned submodule initialization.
        // Its diagnostic and origin configuration stay on the proxy.
        let mut proxy = c.clone();
        proxy.slot = None;
        let staged = git.prepare(&proxy).map_err(|_| {
            Prep::NotRun(format!(
                "preparing {} and its submodules on the builder proxy failed",
                c.repo
            ))
        })?;
        let bare = staged
            .clone
            .as_deref()
            .expect("a prepared local checkout has a bare clone");
        let base = staged.base_sha.filter(|_| c.train_base.is_empty());
        let bundle = scratch.path().join("source.bundle");
        let bundle_path = bundle
            .to_str()
            .ok_or_else(|| Prep::NotRun("the proxy Git bundle path is not UTF-8".into()))?;
        let pins = std::iter::once(&c.head).chain(&c.train_base).chain(&base);
        let mut refs = Vec::new();
        for (n, sha) in pins.enumerate() {
            let name = format!("refs/hgl-source/{n}");
            if !git.git(bare, &["update-ref", &name, sha])?.ok {
                return Err(Prep::NotRun(
                    "a requested commit is missing on the builder proxy".into(),
                ));
            }
            refs.push(name);
        }
        let mut create = vec!["bundle", "create", "--quiet", bundle_path];
        create.extend(refs.iter().map(String::as_str));
        if !git.git(bare, &create)?.ok {
            return Err(Prep::NotRun("creating the proxy Git bundle failed".into()));
        }

        let tree = Self::checkout_tree(&git, &staged.src)?;
        let modules = Self::bundle_submodules(&git, &staged.src, scratch.path())?;
        self.mkdirs(job)?;
        let nonce = super::launch::new_nonce()
            .map_err(|e| Prep::NotRun(format!("naming the remote Git bundle: {e}")))?;
        let path = format!("{job}/.hgl-source-{nonce}.bundle");
        let imported = self
            .copy_bundle(conn, &bundle, &path)
            .map_err(Prep::from)
            .and_then(|()| {
                let mut args = vec![
                    "-c",
                    "protocol.allow=never",
                    "-c",
                    "protocol.file.allow=always",
                    "fetch",
                    "--quiet",
                    "--no-tags",
                    "--no-write-fetch-head",
                    "--no-recurse-submodules",
                    "--",
                    &path,
                ];
                args.extend(refs.iter().map(String::as_str));
                super::fetch_checkout(self, clone, &format!("{} bundle", c.repo), &args)
            });
        imported.and(self.remove(&path).map_err(Prep::from))?;
        Ok(CheckoutSource {
            base,
            submodules: Some(ProxySubmodules {
                scratch,
                tree,
                modules,
            }),
        })
    }

    fn checkout_tree(exec: &dyn Executor, src: &str) -> Result<String, Prep> {
        let tree = exec.git(src, &["rev-parse", "--verify", "HEAD^{tree}"])?;
        let sha = tree.stdout.trim_start_matches('\u{feff}').trim();
        if !tree.ok || crate::check_head(sha).is_err() {
            return Err(Prep::NotRun(
                "could not verify the checkout tree before applying submodules".into(),
            ));
        }
        Ok(sha.to_owned())
    }

    fn bundle_submodules(
        git: &dyn Executor,
        src: &str,
        scratch: &Path,
    ) -> Result<Vec<SubmoduleBundle>, Prep> {
        let list = git.git(
            src,
            &[
                "submodule",
                "foreach",
                "--quiet",
                "--recursive",
                r#"printf '%s\0%s\0%s\0%s\0' "$displaypath" "$sm_path" "$name" "$sha1""#,
            ],
        )?;
        if !list.ok {
            return Err(Prep::NotRun(
                "reading pinned submodules on the builder proxy failed".into(),
            ));
        }
        let fields: Vec<_> = list.stdout.split_terminator('\0').collect();
        let mut modules = Vec::new();
        for fields in fields.chunks(4) {
            let [display, path, name, head] = fields else {
                return Err(Prep::NotRun("invalid proxy submodule listing".into()));
            };
            if !portable_submodule_path(display)
                || !portable_submodule_path(path)
                || name.is_empty()
                || name.contains(['=', '\n', '\r'])
                || crate::check_head(head).is_err()
            {
                return Err(Prep::NotRun("invalid proxy submodule metadata".into()));
            }
            let parent = if display == path {
                ""
            } else {
                display
                    .strip_suffix(path)
                    .and_then(|rest| rest.strip_suffix('/'))
                    .ok_or_else(|| Prep::NotRun("invalid nested submodule path".into()))?
            };
            let repo = format!("{src}/{display}");
            if super::resolve_commit(git, &repo, "HEAD")?.as_deref() != Some(*head) {
                return Err(Prep::NotRun(
                    "the proxy submodule did not resolve to its pinned commit".into(),
                ));
            }
            let bundle = scratch.join(format!("submodule-{}.bundle", modules.len()));
            let out = git.git(
                &repo,
                &[
                    "bundle",
                    "create",
                    "--quiet",
                    bundle.to_str().ok_or_else(|| {
                        Prep::NotRun("the proxy submodule bundle path is not UTF-8".into())
                    })?,
                    "HEAD",
                ],
            )?;
            if !out.ok {
                return Err(Prep::NotRun(
                    "creating a proxy submodule bundle failed".into(),
                ));
            }
            modules.push(SubmoduleBundle {
                parent: parent.to_owned(),
                path: (*path).to_owned(),
                name: (*name).to_owned(),
                head: (*head).to_owned(),
                bundle,
            });
        }
        Ok(modules)
    }

    fn install_proxy_submodules(
        &self,
        ws: &Workspace,
        source: ProxySubmodules,
    ) -> Result<(), Prep> {
        let ProxySubmodules {
            scratch: _scratch,
            tree,
            modules,
        } = source;
        if Self::checkout_tree(self, &ws.src)? != tree {
            return Err(Prep::NotRun(
                "the Windows checkout tree differs from the proxy checkout".into(),
            ));
        }
        for module in modules {
            let parent = if module.parent.is_empty() {
                ws.src.clone()
            } else {
                format!("{}/{}", ws.src, module.parent)
            };
            let nonce = super::launch::new_nonce()
                .map_err(|e| Prep::NotRun(format!("naming the remote submodule bundle: {e}")))?;
            let path = format!("{}/.hgl-submodule-{nonce}.bundle", ws.tmp);
            let imported = self
                .copy_bundle(self.conn(), &module.bundle, &path)
                .map_err(Prep::from)
                .and_then(|()| {
                    let url = format!("submodule.{}.url={path}", module.name);
                    let out = self.git(
                        &parent,
                        &[
                            "-c",
                            "protocol.allow=never",
                            "-c",
                            "protocol.file.allow=always",
                            "-c",
                            "clone.defaultRemoteName=origin",
                            "-c",
                            &url,
                            "submodule",
                            "update",
                            "--init",
                            "--checkout",
                            "--quiet",
                            "--",
                            &module.path,
                        ],
                    )?;
                    if !out.ok {
                        return Err(Prep::NotRun(format!(
                            "importing a Windows submodule bundle: {}",
                            failure(&out)
                        )));
                    }
                    let checkout = format!("{parent}/{}", module.path);
                    if super::resolve_commit(self, &checkout, "HEAD")?.as_deref()
                        != Some(module.head.as_str())
                    {
                        return Err(Prep::NotRun(
                            "the Windows submodule did not resolve to its pinned commit".into(),
                        ));
                    }
                    // Git's clone records the bundle as its origin even though the
                    // superproject URL override only lasts for the update command.
                    let out = self.git(&checkout, &["remote", "remove", "origin"])?;
                    if !out.ok {
                        return Err(Prep::NotRun(format!(
                            "removing the Windows submodule bundle origin: {}",
                            failure(&out)
                        )));
                    }
                    Ok(())
                });
            imported.and(self.remove(&path).map_err(Prep::from))?;

            // Explicit activation makes Git recognize the checkout without a URL.
            let active = format!("submodule.{}.active", module.name);
            let out = self.git(&parent, &["config", "--local", &active, "true"])?;
            if !out.ok {
                return Err(Prep::NotRun(format!(
                    "registering a Windows submodule checkout: {}",
                    failure(&out)
                )));
            }
        }
        Ok(())
    }

    fn copy_bundle(&self, conn: &Conn, local: &Path, remote: &str) -> Result<(), HostError> {
        let generation = conn.generation();
        let mut cmd = Command::new(conn.program.with_file_name("scp"));
        cmd.arg("-s")
            .arg("-B")
            .args(conn.opts())
            .arg("-S")
            .arg(&conn.program)
            .arg("--")
            .arg(local)
            .arg(format!("{}:{remote}", conn.alias()));
        let Captured { status, err, .. } =
            run_with_timeout(cmd, None, GIT_TIMEOUT, 64 << 10, false)
                .map_err(|e| HostError::Failed(format!("transferring Git bundle: {e}")))?;
        if status == Some(0) {
            return Ok(());
        }
        let why = match status {
            Some(code) => {
                let detail = crate::redact::single_line(&last_line(&err), 220);
                format!("transferring Git bundle (exit {code}): {detail}")
            }
            None => format!("transferring Git bundle took longer than {GIT_TIMEOUT:?}"),
        };
        if conn.lost_since(generation) || !conn.answers() {
            conn.mark_down(why.clone());
            self.kick.notify_one();
            Err(HostError::Unreachable(why))
        } else {
            Err(HostError::Failed(why))
        }
    }

    /// Run a [`Dialect::dirs`] listing of `dir`: the directory names.
    /// Remove the job directories in `dir` but those `keep` names: whether `dir` may
    /// hold a kept one, and whether one stayed. One that cannot be listed is recorded;
    /// with nothing to keep, the caller then removes it whole.
    fn remove_jobs(
        &self,
        dir: &str,
        keep: &BTreeSet<String>,
        unremoved: &mut Unremoved,
    ) -> Result<(bool, bool), HostError> {
        let listing = self.dialect.dirs(dir, "*");
        let Some(names) = unremoved.take(self.list_dirs(&listing, dir))? else {
            return Ok((!keep.is_empty(), false));
        };
        let (mut kept, mut stuck) = (false, false);
        for name in names {
            if keep.contains(&name) {
                kept = true;
            } else {
                stuck |= !unremoved.note(self.remove(&format!("{dir}/{name}")))?;
            }
        }
        Ok((kept, stuck))
    }

    fn list_dirs(&self, listing: &str, dir: &str) -> Result<Vec<String>, HostError> {
        let out = self.exec(listing, SHORT)?;
        if !out.ok {
            return Err(HostError::Failed(format!(
                "listing {dir}: {}",
                last_line(out.stderr.as_bytes())
            )));
        }
        Ok(match self.dialect {
            Dialect::Posix => out
                .stdout
                .split('\0')
                .filter_map(|name| name.strip_prefix("./"))
                .map(str::to_string)
                .collect(),
            Dialect::PowerShell => out.stdout.lines().map(str::to_string).collect(),
        })
    }

    fn kill_orphans(&self) -> Result<(), HostError> {
        let orphans = std::mem::take(&mut *self.orphans.lock().unwrap_or_else(|e| e.into_inner()));
        let mut iter = orphans.into_iter();
        while let Some(orphan) = iter.next() {
            let res = match &orphan {
                Orphan::Pid(pid) => self
                    .exec_line(&self.dialect.kill_tree(*pid), SHORT)
                    .map(|_| ()),
                Orphan::Recorded(nonce) => self.kill_recorded_nonce(nonce).map(|_| ()),
            };
            if let Err(e) = res {
                // Re-queue only when the remote is unreachable; a fenced/failed error
                // means ownership moved and retrying would keep hitting the marker check.
                if matches!(e, HostError::Unreachable(_)) {
                    let mut guard = self.orphans.lock().unwrap_or_else(|e| e.into_inner());
                    guard.push(orphan);
                    guard.extend(iter);
                }
                return Err(e);
            }
        }
        Ok(())
    }

    /// Stream remote file `from` into local `to`, at most `budget` bytes: a file that
    /// grows past it is cut off and dropped (`None`). Returns the bytes written.
    /// The reader runs on a thread of its own, so `timeout` and `cancel` end a transfer
    /// that stalls: the session is killed and reaped, and the reader sees its pipe close.
    fn fetch(
        &self,
        from: &str,
        to: &Path,
        budget: u64,
        timeout: Duration,
        cancel: &Cancel,
    ) -> Option<u64> {
        let cmdline = self.dialect.command(&self.dialect.cat(from)).ok()?;
        let mut c = self.command(false);
        c.arg(&cmdline)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = c.spawn().ok()?;
        let mut out = child.stdout.take()?;
        let mut file = match std::fs::File::create(to) {
            Ok(f) => f,
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        };
        let (tx, rx) = std::sync::mpsc::channel::<Option<u64>>();
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 64 << 10];
            let mut n = 0u64;
            let res = loop {
                match out.read(&mut buf) {
                    Ok(0) => break Some(n),
                    Ok(k) => {
                        n += k as u64;
                        if n > budget || file.write_all(&buf[..k]).is_err() {
                            break None;
                        }
                    }
                    Err(_) => break None,
                }
            };
            let _ = tx.send(res);
        });
        let deadline = Instant::now() + timeout;
        let read = loop {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(r) => break r,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break None,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            }
            if cancel.is_cancelled() || Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                // The session's pipe is closed now and the reader ends with it; it is not
                // waited for long, in case something else still holds the pipe.
                let _ = rx.recv_timeout(Duration::from_secs(1));
                return None;
            }
        };
        if read.is_none() {
            let _ = child.kill();
        }
        // The session ends after its output; a few seconds more, never unbounded.
        let until = Instant::now() + Duration::from_secs(10);
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break Some(st),
                Ok(None) if Instant::now() < until && !cancel.is_cancelled() => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
            }
        };
        read.filter(|_| status.is_some_and(|s| s.success()))
    }

    fn is_absolute(&self, p: &str) -> bool {
        p.starts_with('/') || p.starts_with('\\') || p.as_bytes().get(1) == Some(&b':')
    }

    fn cargo_cache_dir(&self) -> String {
        format!("{}/cargo-cache/{}", self.work_dir, self.platform)
    }
}

fn portable_submodule_path(path: &str) -> bool {
    !path.contains(['\\', ':'])
        && path.split('/').all(|part| {
            !part.is_empty() && !part.ends_with(['.', ' ']) && !part.eq_ignore_ascii_case(".git")
        })
}

impl Ssh {
    /// The local file whose `flock` gives a remote clone's exclusive use.
    fn clone_lock_path(&self, clone: &str) -> PathBuf {
        let repo = clone.rsplit(['/', '\\']).next().unwrap_or(clone);
        match &self.target {
            Target::Ssh(conn) => conn.dir.join(format!("{}.clone.{repo}.lock", conn.label)),
            Target::Container { locks, .. } => locks.join(format!("clone.{repo}.lock")),
        }
    }
}

impl HostOps for Ssh {
    fn fetch_source(&self, clone: &str, job: &str, c: &Checkout) -> Result<CheckoutSource, Prep> {
        if let Target::Ssh(conn) = &self.target
            && self.platform == Platform::Windows
            && self.dialect == Dialect::PowerShell
        {
            return self.fetch_proxy_bundle(conn, clone, job, c);
        }
        super::fetch_origin(self, clone, c)?;
        Ok(CheckoutSource::default())
    }

    fn prepare_submodules(
        &self,
        ws: &Workspace,
        source: Option<ProxySubmodules>,
    ) -> Result<(), Prep> {
        if let Some(source) = source {
            self.install_proxy_submodules(ws, source)
        } else {
            super::prepare_submodules(self, ws)
        }
    }

    fn clones_dir(&self, _root: &str) -> String {
        ShellExecutor::clones_dir(self)
    }

    fn jobs_dir(&self, _root: &str) -> String {
        ShellExecutor::jobs_dir(self)
    }

    /// A `flock` on this host in the configured data directory: the proxy's builder
    /// and its `build shell`s, in their own processes, take turns on the remote clone.
    fn lock_clone(&self, clone: &str) -> Result<super::CloneGuard, HostError> {
        let path = self.clone_lock_path(clone);
        let l = crate::lock::FileLock::lock(&path)
            .map_err(|e| HostError::Failed(format!("locking {}: {e}", path.display())))?;
        Ok(Box::new(l))
    }
    fn try_lock_clone(&self, clone: &str) -> Result<Option<super::CloneGuard>, HostError> {
        let path = self.clone_lock_path(clone);
        let l = crate::lock::FileLock::try_lock(&path)
            .map_err(|e| HostError::Failed(format!("locking {}: {e}", path.display())))?;
        Ok(l.map(|l| Box::new(l) as super::CloneGuard))
    }

    fn exists(&self, path: &str) -> Result<bool, HostError> {
        Ok(self.exec(&self.dialect.exists(path), SHORT)?.ok)
    }
    fn is_dir(&self, path: &str) -> Result<bool, HostError> {
        Ok(self.exec(&self.dialect.is_dir(path), SHORT)?.ok)
    }
    fn mkdirs(&self, path: &str) -> Result<(), HostError> {
        let o = self.exec_recorded(
            "mkdirs",
            &[path.to_string()],
            &self.dialect.mkdirs(path),
            SHORT,
        )?;
        if o.ok {
            Ok(())
        } else {
            Err(HostError::Failed(format!(
                "mkdir {path}: {}",
                last_line(o.stderr.as_bytes())
            )))
        }
    }
    fn remove(&self, path: &str) -> Result<(), HostError> {
        let o = self.exec_recorded(
            "remove",
            &[path.to_string()],
            &self.dialect.remove(path),
            FILE_TREE_TIMEOUT,
        )?;
        if o.ok {
            Ok(())
        } else {
            Err(HostError::Failed(format!(
                "removing {path}: {}",
                failure(&o)
            )))
        }
    }
}

/// Trace each remote startup operation even when it returns an expected nonzero exit.
pub(crate) fn log_startup_step(builder: &str, step: &str, elapsed: Duration, ok: bool) {
    if ok {
        tracing::info!(target: "hgl_ai_builder::takeover", builder, step, ?elapsed, "remote builder startup step finished");
    } else {
        tracing::warn!(target: "hgl_ai_builder::takeover", builder, step, ?elapsed, "remote builder startup step failed");
    }
}

fn owner_step_error(step: &str, error: HostError) -> HostError {
    match error {
        HostError::Unreachable(why) => HostError::Unreachable(format!("{step}: {why}")),
        HostError::Failed(why) => HostError::Failed(format!("{step}: {why}")),
    }
}

/// A failed remote command's last line of stderr and its exit code (hgl-ai#1250). A
/// container command's stderr already ends with its exit code: not repeated.
fn failure(o: &Out) -> String {
    let code = o
        .code
        .map_or_else(|| "no exit code".to_string(), |c| format!("exit {c}"));
    match o.stderr.lines().map(str::trim).rfind(|l| !l.is_empty()) {
        Some(line) if line.ends_with(&format!("({code})")) => line.to_string(),
        Some(line) => format!("{line} ({code})"),
        None => format!("{code}, nothing on stderr"),
    }
}

impl Executor for Ssh {
    fn kind(&self) -> &'static str {
        match self.target {
            Target::Ssh(_) => "ssh",
            Target::Container { .. } => "container",
        }
    }

    fn image_digest(&self) -> Option<&str> {
        match &self.target {
            Target::Container { digest, .. } => Some(digest),
            _ => None,
        }
    }

    fn platform(&self) -> Platform {
        self.platform
    }

    fn sdk(&self, name: &str) -> Option<String> {
        self.sdk.get(name).cloned()
    }

    fn sdk_names(&self) -> Vec<String> {
        self.sdk.keys().cloned().collect()
    }

    fn has_tool(&self, tool: &str) -> Result<bool, HostError> {
        let out = self.exec(&self.dialect.has_tool(tool), SHORT)?;
        match out.code {
            Some(0) => Ok(true),
            Some(3) => Ok(false),
            _ => Err(HostError::Failed("remote PATH lookup failed".into())),
        }
    }

    fn git(&self, cwd: &str, args: &[&str]) -> Result<Out, HostError> {
        let roots = [self.clones_dir(), self.jobs_dir(), self.cargo_cache_dir()];
        self.exec_recorded("git", &roots, &self.dialect.git(cwd, args), GIT_TIMEOUT)
    }

    fn prepare(&self, c: &Checkout) -> Result<Workspace, Prep> {
        supported(self.platform).map_err(|e| Prep::NotRun(e.to_string()))?;
        self.reachable()?;
        checkout(self, &self.work_dir, c)
    }

    fn stage_git(
        &self,
        ws: &Workspace,
        dep: &crate::recipe::GitDependency,
        url: &str,
    ) -> Result<String, HostError> {
        super::stage_git(self, ws, dep, url)
    }

    fn prepare_step_dirs(&self, ws: &Workspace, indices: &[usize]) -> Result<String, HostError> {
        let indices: Vec<_> = indices.iter().map(usize::to_string).collect();
        if indices.is_empty() {
            return Ok(ws.tmp.clone());
        }
        let prefix = self.dialect.quote(&format!("{}/s", ws.tmp));
        let script = match self.dialect {
            Dialect::Posix => format!(
                r#"for i in {}; do d={prefix}"$i"; mkdir -p "$d" && test ! -L "$d" || exit 1; done"#,
                indices.join(" ")
            ),
            Dialect::PowerShell => format!(
                "$ErrorActionPreference = 'Stop'; foreach ($i in @({})) {{ \
                 $d = [IO.Directory]::CreateDirectory({prefix} + $i); \
                 if ($d.Attributes -band [IO.FileAttributes]::ReparsePoint) {{ exit 1 }} }}",
                indices.join(",")
            ),
        };
        let out = self.exec_recorded("mkdirs", std::slice::from_ref(&ws.tmp), &script, SHORT)?;
        if !out.ok {
            return Err(HostError::Failed(format!(
                "creating step directories: {}",
                last_line(out.stderr.as_bytes())
            )));
        }
        Ok(ws.tmp.clone())
    }

    fn step_dialect(&self) -> Dialect {
        self.dialect
    }

    fn run_step(&self, ws: &Workspace, step: &StepSpec, log: &Path, cancel: &Cancel) -> StepRun {
        if let Err(e) = supported(self.platform) {
            return StepRun {
                error: Some(e.to_string()),
                ..Default::default()
            };
        }
        let Target::Ssh(conn) = &self.target else {
            // The outer cap and its log belong to the daemon. The shell that
            // sets recipe variables and changes directory runs as the step user.
            let mut cmd = self.command(false);
            cmd.arg(r#"cd "$1" && shift && exec /usr/bin/env -- "$@""#)
                .arg("step")
                .arg(Path::new(&ws.src).join(&step.cwd))
                .args(step.env.iter().map(|(k, v)| format!("{k}={v}")))
                .args(["/bin/sh", "-c", &step.script]);
            let cap = crate::cap::CapSpec::new(step.mem_bytes)
                .with_time(step.time)
                .with_address_limit(step.address_limit);
            return super::local::run_capped(&cmd, cap, log, cancel);
        };
        let started = Instant::now();
        let mut r = StepRun::default();
        if let Err(HostError::Unreachable(_)) = self.reachable() {
            r.unreachable = true;
            return r;
        }
        let dir = format!("{}/{}", ws.src, step.cwd);
        let mut env = step.env.clone();
        if self.platform == Platform::Windows && step.scratch.is_none() {
            env.push(("TMP".into(), ws.tmp.clone()));
            env.push(("TEMP".into(), ws.tmp.clone()));
        }
        if let Err(HostError::Failed(e) | HostError::Unreachable(e)) =
            self.fence_windows_starts(None)
        {
            r.error = Some(e);
            return r;
        }
        let (recorded, cmdline, stdin_bytes) = if self.recorded.is_some() {
            let owner = match self.require_owner() {
                Ok((_, owner)) => owner,
                Err(HostError::Failed(e)) | Err(HostError::Unreachable(e)) => {
                    r.error = Some(e);
                    return r;
                }
            };
            let helper = match self.helper() {
                Ok(h) => h,
                Err(HostError::Unreachable(_)) => {
                    r.unreachable = true;
                    return r;
                }
                Err(HostError::Failed(e)) => {
                    r.error = Some(e);
                    return r;
                }
            };
            let nonce = match super::launch::new_nonce() {
                Ok(n) => n,
                Err(e) => {
                    r.error = Some(format!("generating remote record nonce: {e}"));
                    return r;
                }
            };
            let roots: Vec<String> = match &ws.job {
                Some(job) => vec![job.clone()],
                None => [&ws.src, &ws.build, &ws.tmp]
                    .into_iter()
                    .filter(|p| !p.is_empty())
                    .map(|p| (*p).to_string())
                    .collect(),
            };
            let payload = self.dialect.step_body(&dir, &env, &step.script);
            match remote_owner::recorded_command(
                self.dialect,
                &self.work_dir,
                owner,
                helper.as_deref(),
                &nonce,
                "step",
                &roots,
                &payload,
            ) {
                Ok(cmd) => (Some((owner, nonce)), cmd.cmdline, cmd.stdin),
                Err(e) => {
                    r.error = Some(e);
                    return r;
                }
            }
        } else {
            match self
                .dialect
                .command(&self.dialect.step(&dir, &env, &step.script))
            {
                Ok(c) => (None, c, None),
                Err(e) => {
                    r.error = Some(e);
                    return r;
                }
            }
        };
        let file = match std::fs::File::create(log) {
            Ok(f) => Arc::new(Mutex::new(f)),
            Err(e) => {
                r.error = Some(format!("{}: {e}", log.display()));
                return r;
            }
        };
        let recorded_nonce = recorded.as_ref().map(|(_, nonce)| nonce);
        let ack = (self.dialect == Dialect::PowerShell && stdin_bytes.is_some())
            .then(|| Arc::new(OnceLock::new()));
        let mut c = if ack.is_some() {
            conn.powershell_stdin_command()
        } else {
            self.command(false)
        };
        c.arg(&cmdline)
            .stdin(if stdin_bytes.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let generation = conn.generation();
        let stop = Arc::new(AtomicBool::new(false));
        let s2 = stop.clone();
        let (mut child, _hook) = match cancel.launch(|| {
            c.spawn()
                .map(|child| (child, move || s2.store(true, Ordering::SeqCst)))
        }) {
            Ok(Some(started)) => started,
            Ok(None) => {
                r.stopped = true;
                return r;
            }
            Err(e) => {
                r.error = Some(format!("running ssh: {e}"));
                return r;
            }
        };
        let transport_started = Instant::now();
        if let (Some(data), Some(mut w)) = (stdin_bytes, child.stdin.take()) {
            std::thread::spawn(move || {
                let _ = w.write_all(&data);
            });
        }
        let pid = Arc::new(AtomicU32::new(0));
        let stderr_tail = Arc::new(Mutex::new(Vec::<u8>::new()));
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        if let Some(out) = child.stdout.take() {
            let (file, pid, done) = (file.clone(), pid.clone(), done_tx.clone());
            let strip_pid = recorded_nonce.is_none();
            std::thread::spawn(move || {
                if strip_pid {
                    let mut rd = BufReader::new(out);
                    let mut first = Vec::new();
                    if rd.read_until(b'\n', &mut first).is_ok() {
                        match first.strip_prefix(PID_MARK) {
                            Some(rest) => {
                                let n = String::from_utf8_lossy(rest).trim().parse().unwrap_or(0);
                                pid.store(n, Ordering::SeqCst);
                            }
                            None => {
                                let _ = file.lock().map(|mut f| f.write_all(&first));
                            }
                        }
                    }
                    copy(rd, &file);
                } else {
                    copy(out, &file);
                }
                let _ = done.send(());
            });
        }
        if let Some(err) = child.stderr.take() {
            let (file, tail, done) = (file.clone(), stderr_tail.clone(), done_tx.clone());
            let ack = ack.clone();
            std::thread::spawn(move || {
                copy_with_tail(err, &file, &tail, ack.as_deref());
                let _ = done.send(());
            });
        }
        drop(done_tx);
        let deadline = started + step.time;
        let startup_deadline = started + PS_BOOTSTRAP_TIMEOUT.min(step.time);
        let mut startup_timed_out = false;
        let mut killing: Option<Instant> = None;
        // The remote tree's kill was sent (or handed to cleanup); its pid (or record) may
        // arrive after the stop, so it is looked for through the grace.
        let mut remote_killed = false;
        let status = loop {
            match child.try_wait() {
                Ok(Some(s)) => break s.code(),
                Ok(None) => {}
                Err(e) => {
                    r.error = Some(format!("waiting for ssh: {e}"));
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
            }
            let now = Instant::now();
            if killing.is_none()
                && (now >= startup_deadline || stop.load(Ordering::SeqCst))
                && waiting_for_bootstrap(ack.as_deref())
            {
                startup_timed_out = true;
                if !stop.load(Ordering::SeqCst) && now >= deadline {
                    r.limit = Some("time");
                }
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            if killing.is_none() && (stop.load(Ordering::SeqCst) || now >= deadline) {
                if stop.load(Ordering::SeqCst) {
                    r.stopped = true;
                } else {
                    r.limit = Some("time");
                }
                killing = Some(now);
                if ack.is_some() {
                    // A fresh SSH session can fail independently of the master.
                    // Close it, then fence the nonce and prove any Job Object empty.
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
            }
            if killing.is_some() && !remote_killed {
                if let Some(nonce) = recorded_nonce {
                    match self.kill_recorded_nonce(nonce) {
                        Ok(true) => remote_killed = true,
                        // Still starting: wait for the record to appear.
                        Ok(false) => {}
                        Err(HostError::Unreachable(_)) => {
                            self.orphans
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .push(Orphan::Recorded(nonce.clone()));
                            remote_killed = true;
                        }
                        Err(HostError::Failed(why)) => {
                            // Ownership lost (fenced) or failed: do not retry unguarded.
                            tracing::warn!(nonce = %nonce, "guarded remote kill failed: {why}");
                            remote_killed = true;
                        }
                    }
                } else {
                    let p = pid.load(Ordering::SeqCst);
                    if p > 0 {
                        if self.exec_line(&self.dialect.kill_tree(p), SHORT).is_err() {
                            // Not reachable now: the next cleanup kills it.
                            self.orphans
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .push(Orphan::Pid(p));
                        }
                        remote_killed = true;
                    }
                }
            }
            if let Some(k) = killing
                && now >= k + KILL_GRACE
            {
                let _ = child.kill();
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        if ack.is_none() && killing.is_some() && !remote_killed {
            if let Some(nonce) = recorded_nonce {
                if matches!(
                    self.kill_recorded_nonce(nonce),
                    Err(HostError::Unreachable(_))
                ) {
                    self.orphans
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(Orphan::Recorded(nonce.clone()));
                }
            } else {
                // The pid came with the last output, after the session ended.
                let p = pid.load(Ordering::SeqCst);
                if p > 0 && self.exec_line(&self.dialect.kill_tree(p), SHORT).is_err() {
                    self.orphans
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(Orphan::Pid(p));
                }
            }
        }
        // Ask at once whether the session dropped, before the remote can come back.
        let dropped =
            killing.is_none() && status == Some(SSH_FAILED) && conn.lost_since(generation);
        if dropped {
            conn.mark_down("the connection dropped during a step");
            self.kick.notify_one();
        }
        // The readers end with the session; a session that dropped may leave the remote
        // writing, so they get a few seconds.
        let wait_until = Instant::now() + Duration::from_secs(5);
        for _ in 0..2 {
            let left = wait_until.saturating_duration_since(Instant::now());
            if done_rx.recv_timeout(left).is_err() {
                break;
            }
        }
        let tail = String::from_utf8_lossy(&stderr_tail.lock().unwrap_or_else(|e| e.into_inner()))
            .into_owned();
        // The deadline includes setup, but step timing begins at the payload's
        // acknowledgement when the transport provides one. Discard a late
        // acknowledgement that arrived while draining a timed-out session.
        r.launched = match ack.as_deref() {
            None => Some(transport_started),
            Some(_) if startup_timed_out => None,
            Some(ack) => ack.get().copied(),
        };
        r.wall = r.launched.map_or(Duration::ZERO, |at| at.elapsed());
        r.exit = Some(status.unwrap_or(128 + 9));
        let start = recorded
            .as_ref()
            .map(|(owner, nonce)| (*owner, nonce.as_str()));
        let startup_missing = r.launched.is_none();
        if startup_missing {
            r.stopped = stop.load(Ordering::SeqCst);
            if r.stopped {
                // Only the transport started. No recipe exit means the
                // driver restores the original failure log on a retry.
                r.exit = None;
            } else if startup_timed_out {
                r.exit = Some(124);
            }
            let why = if r.stopped {
                "stopped before Windows PowerShell acknowledged its script".into()
            } else {
                bootstrap_failure(status)
            };
            r.error = Some(format!(
                "starting remote step: {}",
                self.fence_windows_failure(start, why)
            ));
        } else if killing.is_some() {
            r.exit = Some(if r.limit.is_some() { 124 } else { 143 });
        } else if dropped {
            r.unreachable = true;
            if let Some(nonce) = recorded_nonce.filter(|_| ack.is_none()) {
                self.orphans
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(Orphan::Recorded(nonce.clone()));
            } else {
                let p = pid.load(Ordering::SeqCst);
                if p > 0 {
                    self.orphans
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(Orphan::Pid(p));
                }
            }
        } else if let Some(why) = remote_owner::parse_fenced(status, &tail) {
            r.error = Some(format!("remote ownership lost: {why}"));
        }
        if ack.is_some()
            && matches!(status, None | Some(SSH_FAILED))
            && !startup_missing
            && let Some(start) = start
            && let Err(HostError::Failed(e) | HostError::Unreachable(e)) =
                self.fence_windows_starts(Some(start))
        {
            r.error = Some(format!("fencing the Windows step: {e}"));
        }
        r
    }

    fn collect(
        &self,
        ws: &Workspace,
        cwd: &str,
        patterns: &[String],
        env: &[(String, String)],
        target: super::ArtifactTarget<'_>,
        cancel: &Cancel,
    ) -> Vec<PathBuf> {
        let dest = target.dir;
        let mut out = Vec::new();
        let mut total = 0u64;
        for p in patterns {
            let p = expand_vars(p, env).replace('\\', "/");
            let full = if self.is_absolute(&p) {
                p
            } else {
                format!("{}/{cwd}/{p}", ws.src)
            };
            let full = full
                .split('/')
                .filter(|part| *part != ".")
                .collect::<Vec<_>>()
                .join("/");
            if full.contains(['\r', '\n'])
                || full.split('/').any(|part| part == "..")
                || ![&ws.src, &ws.build, &ws.tmp].iter().any(|root| {
                    !root.is_empty() && full.starts_with(&format!("{}/", root.replace('\\', "/")))
                })
            {
                continue;
            }
            let Some((dir, pat)) = full.rsplit_once('/') else {
                continue;
            };
            let Ok(o) = self.exec(&self.dialect.list(dir, pat), SHORT) else {
                continue;
            };
            for line in o.stdout.lines().map(str::trim).filter(|l| !l.is_empty()) {
                if cancel.is_cancelled() {
                    return out;
                }
                let Some((size, f)) = line
                    .split_once(' ')
                    .and_then(|(n, f)| Some((n.parse::<u64>().ok()?, f)))
                else {
                    continue;
                };
                let Some((version, f)) = f.split_once(' ') else {
                    continue;
                };
                let normal = f.replace('\\', "/");
                let Some((parent, name)) = normal.rsplit_once('/') else {
                    continue;
                };
                if !parent.eq_ignore_ascii_case(dir)
                    || name.contains(':')
                    || !super::wildcard(pat, name)
                {
                    continue;
                }
                let source = format!("{dir}/{name}");
                let f = source.as_str();
                if !target.seen.insert((f.into(), format!("{size}:{version}"))) {
                    continue;
                }
                if out.len() >= ARTIFACT_FILES || total >= self.artifact_limit {
                    continue;
                }
                let budget = self.artifact_limit - total;
                if size > budget || std::fs::create_dir_all(dest).is_err() {
                    tracing::warn!("skipped artifact exceeding budget or unavailable destination");
                    continue;
                }
                let name = f.rsplit(['/', '\\']).next().unwrap_or(f).to_string();
                if !matches!(
                    Path::new(&name).components().collect::<Vec<_>>().as_slice(),
                    [std::path::Component::Normal(_)]
                ) {
                    continue;
                }
                let to = dest.join(&name);
                let Ok(tmp) = tempfile::NamedTempFile::new_in(dest) else {
                    continue;
                };
                if let Some(n) = self.fetch(f, tmp.path(), budget, ARTIFACT_TIMEOUT, cancel)
                    && n == size
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mode = if version.starts_with("x:") {
                        0o755
                    } else {
                        0o644
                    };
                    if tmp
                        .as_file()
                        .set_permissions(std::fs::Permissions::from_mode(mode))
                        .is_ok()
                        && tmp.persist(to.as_path()).is_ok()
                    {
                        total += n;
                        out.push(to);
                    }
                }
            }
        }
        out
    }

    fn cleanup(&self, ws: &Workspace) -> Result<(), HostError> {
        if !ws.slot || ws.clone.is_some() {
            self.fence_windows_starts(None)?;
            self.kill_orphans()?;
        }
        remove_job(self, ws)
    }

    fn set_owner(&self, locks: i128, generation: u64) -> Result<(), HostError> {
        let Some(rec) = &self.recorded else {
            return Ok(());
        };
        let marker = OwnerMarker::from_lease(locks, generation).map_err(HostError::Failed)?;
        *rec.owner.lock().unwrap_or_else(|e| e.into_inner()) = Some(marker);
        Ok(())
    }

    fn adopt_owner(
        &self,
        locks: i128,
        generation: u64,
        root_generation: u64,
    ) -> Result<(), HostError> {
        let Some(rec) = &self.recorded else {
            return Ok(());
        };
        self.reachable()?;
        let marker = OwnerMarker::from_lease(locks, generation).map_err(HostError::Failed)?;
        *rec.owner.lock().unwrap_or_else(|e| e.into_inner()) = Some(marker);
        rec.generation
            .store(root_generation.max(1), Ordering::SeqCst);
        self.startup_helper()?;
        let step = "verifying adopted remote owner";
        let started = Instant::now();
        let result = self.verify_owner();
        log_startup_step(&self.conn().label, step, started.elapsed(), result.is_ok());
        result.map_err(|e| owner_step_error(step, e))
    }

    fn take_over(&self, cancel: &Cancel) -> Result<Takeover, HostError> {
        let Some(rec) = &self.recorded else {
            return Ok(Takeover::default());
        };
        self.reachable()?;
        let (_, owner) = self.require_owner()?;
        // 0. A POSIX remote's helper, which the records and kills below need.
        let helper = self.startup_helper()?;
        let run = |step, cmd, timeout| {
            if cancel.is_cancelled() {
                return Err(HostError::Failed("remote takeover cancelled".into()));
            }
            self.exec_owner_step(step, cmd, timeout)
        };
        // 1. Exclusively create `owner/<locks>.<generation>` and verify it is highest.
        // A late former holder creates a lower marker, sees a higher one, and stops here.
        let mk = remote_owner::create_owner_marker(
            self.dialect,
            &self.work_dir,
            owner,
            &rec.instance_id,
        );
        let out = run("creating remote owner marker", mk, SHORT)?;
        if !out.ok {
            return Err(HostError::Failed(format!(
                "creating remote owner marker {}: {}",
                owner.file_name(),
                failure(&out)
            )));
        }

        // 2. Read the current root generation on the remote (before draining records).
        let gen_cmd = remote_owner::read_generation_state(self.dialect, &self.work_dir, owner);
        let gen_out = run("reading remote generation", gen_cmd, SHORT)?;
        if !gen_out.ok {
            return Err(HostError::Failed(format!(
                "reading remote generation: {}",
                failure(&gen_out)
            )));
        }
        let current_gen = remote_owner::parse_generation_state(&gen_out.stdout, &self.work_dir)
            .map_err(|why| HostError::Failed(format!("parsing remote generation: {why}")))?;

        // 3. Apply BUILD-19's rules to every record of every lower marker.
        let mut total_records = 0usize;
        let mut total_killed = 0usize;
        let mut stuck: BTreeSet<(String, String)> = BTreeSet::new();
        // Keep the evidence for replacement if this attempt fails before publishing
        // a new generation. Stuck Job Object records stay even after publication.
        let mut unproven_records = BTreeSet::new();
        let mut lower_dirs: BTreeSet<String> = BTreeSet::new();
        let mut drained = false;
        for _ in 0..64 {
            let list_cmd = remote_owner::list_records(self.dialect, &self.work_dir, owner);
            let list_out = run("listing remote records", list_cmd, SHORT)?;
            if !list_out.ok {
                return Err(HostError::Failed(format!(
                    "listing remote records: {}",
                    failure(&list_out)
                )));
            }
            let mut work: Vec<(String, String)> = Vec::new();
            for line in list_out.stdout.lines() {
                if let Some(m) = line.strip_prefix("DIR ") {
                    let m = m.trim();
                    if OwnerMarker::parse(m).is_some_and(|mk| mk < owner) {
                        lower_dirs.insert(m.to_string());
                    }
                } else if let Some(rest) = line.strip_prefix("FILE ")
                    && let Some((m, file)) = rest.trim().split_once(' ')
                    && OwnerMarker::parse(m).is_some_and(|mk| mk < owner)
                {
                    lower_dirs.insert(m.to_string());
                    let key = (m.to_string(), file.to_string());
                    if !stuck.contains(&key) && !unproven_records.contains(&key) {
                        work.push(key);
                    }
                }
            }
            if work.is_empty() {
                drained = true;
                break;
            }
            for (marker, file) in work {
                let rec_path = format!("{}/records/{marker}/{file}", self.work_dir);
                if file.ends_with(".part") {
                    let rm = remote_owner::remove_file_guarded(
                        self.dialect,
                        &self.work_dir,
                        owner,
                        &rec_path,
                    );
                    let _ = run("removing partial remote record", rm, SHORT)?;
                    continue;
                }
                let Some(stem) = file.strip_suffix(".json") else {
                    continue;
                };
                total_records += 1;
                let read_cmd = remote_owner::read_record_file(
                    self.dialect,
                    &self.work_dir,
                    owner,
                    &marker,
                    &file,
                );
                let read_out = run("reading remote record", read_cmd, SHORT)?;
                if !read_out.ok {
                    // The record may have just been removed by a finishing command; re-list.
                    continue;
                }
                let parsed = serde_json::from_str::<RemoteRecord>(
                    read_out.stdout.trim_start_matches('\u{feff}').trim(),
                )
                .ok()
                .filter(|r| r.nonce == stem && crate::container::valid_nonce(&r.nonce));
                let Some(record) = parsed else {
                    // Torn or malformed record: roots are unknown -> replace roots.
                    unproven_records.insert((marker, file));
                    continue;
                };
                match record.container {
                    RemoteContainer::JobObject { name } if self.dialect == Dialect::PowerShell => {
                        let kill_cmd = remote_owner::guarded_kill_job_object(
                            &self.work_dir,
                            owner,
                            &name,
                            remote_owner::GRACE_SECS,
                        );
                        let kill_out = run("draining remote Windows Job Object", kill_cmd, SHORT)?;
                        let killed =
                            remote_owner::parse_kv_usize(&kill_out.stdout, "killed").unwrap_or(0);
                        let empty = kill_out.ok
                            && remote_owner::parse_kv_usize(&kill_out.stdout, "empty") == Some(1);
                        total_killed += killed;
                        if empty {
                            let rm = remote_owner::remove_file_guarded(
                                self.dialect,
                                &self.work_dir,
                                owner,
                                &rec_path,
                            );
                            let _ = run("removing drained remote record", rm, SHORT)?;
                        } else {
                            tracing::warn!(
                                what = %record.what,
                                job = %name,
                                "a former holder's remote Job Object did not empty; its roots are replaced"
                            );
                            stuck.insert((marker, file));
                        }
                    }
                    RemoteContainer::Session { sid, leader } if self.dialect == Dialect::Posix => {
                        let kill_cmd = remote_owner::guarded_kill_session(
                            &self.work_dir,
                            owner,
                            helper.as_deref().unwrap_or(""),
                            sid,
                            leader.as_deref(),
                            &record.nonce,
                            remote_owner::GRACE_SECS,
                        );
                        let kill_out = run("draining remote POSIX session", kill_cmd, SHORT)?;
                        if !kill_out.ok {
                            return Err(HostError::Failed(format!(
                                "draining a former holder's remote session: {}",
                                failure(&kill_out)
                            )));
                        }
                        total_killed +=
                            remote_owner::parse_kv_usize(&kill_out.stdout, "killed").unwrap_or(0);
                        let rm = remote_owner::remove_file_guarded(
                            self.dialect,
                            &self.work_dir,
                            owner,
                            &rec_path,
                        );
                        let _ = run("removing remote session record", rm, SHORT)?;
                    }
                    _ => {
                        // Container kind does not match this executor's dialect: unproven.
                        unproven_records.insert((marker, file));
                    }
                }
            }
        }
        if !drained {
            return Err(HostError::Failed(
                "lower remote owner records kept arriving during takeover".into(),
            ));
        }

        // 4. Proving container (PowerShell named Job Object): keep roots when all lower
        // containers proved empty. Session container (`sh`): replace every root.
        let proves = self.dialect == Dialect::PowerShell;
        let replaced = !proves || !stuck.is_empty() || !unproven_records.is_empty();
        let next_gen = if replaced {
            current_gen + 1
        } else {
            current_gen
        };
        let wg =
            remote_owner::write_generation_guarded(self.dialect, &self.work_dir, owner, next_gen);
        let wg_out = run("writing remote generation", wg, SHORT)?;
        if !wg_out.ok {
            return Err(HostError::Failed(format!(
                "writing remote generation {next_gen}: {}",
                failure(&wg_out)
            )));
        }
        rec.generation.store(next_gen, Ordering::SeqCst);
        rec.cancelled_starts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(marker, _)| *marker >= owner);
        for (step, root) in [
            ("creating remote jobs root", self.jobs_dir()),
            ("creating remote clones root", self.clones_dir()),
            ("creating remote Cargo cache root", self.cargo_cache_dir()),
        ] {
            if cancel.is_cancelled() {
                return Err(HostError::Failed("remote takeover cancelled".into()));
            }
            let started = Instant::now();
            let result = self.mkdirs(&root);
            log_startup_step(&self.conn().label, step, started.elapsed(), result.is_ok());
            result.map_err(|e| owner_step_error(step, e))?;
        }
        // Other builds' helpers. A former holder's command that would still run one
        // fails before it records, or after its marker check, as a fenced one does.
        if let Some(path) = &helper {
            let body = format!(
                "for f in {bin}/hgl-ai-helper-*; do [ \"$f\" = {path_q} ] || rm -f \"$f\"; done\nexit 0",
                bin = self.dialect.quote(&format!("{}/bin", self.work_dir)),
                path_q = self.dialect.quote(path),
            );
            let rm = remote_owner::guarded_script(self.dialect, &self.work_dir, owner, &body);
            let _ = run("removing former remote helpers", rm, SHORT)?;
        }
        for (marker, file) in unproven_records {
            let path = format!("{}/records/{marker}/{file}", self.work_dir);
            let rm = remote_owner::remove_file_guarded(self.dialect, &self.work_dir, owner, &path);
            let _ = run("removing unproven remote record", rm, SHORT)?;
        }
        for m in &lower_dirs {
            if stuck.iter().any(|(sm, _)| sm == m) {
                continue;
            }
            let rdir = format!("{}/records/{m}", self.work_dir);
            let rd = remote_owner::rmdir_empty_guarded(self.dialect, &self.work_dir, owner, &rdir);
            let _ = run("removing remote record directory", rd, SHORT)?;
            let mfile = format!("{}/owner/{m}", self.work_dir);
            let rm = remote_owner::remove_file_guarded(self.dialect, &self.work_dir, owner, &mfile);
            let _ = run("removing former remote owner marker", rm, SHORT)?;
        }
        Ok(Takeover {
            replaced,
            generation: Some(next_gen),
            records: total_records,
            killed: total_killed,
            live: 0,
        })
    }

    fn clean_all(&self, keep: &BTreeSet<String>) -> Result<(), HostError> {
        self.reachable()?;
        self.fence_windows_starts(None)?;
        self.kill_orphans()?;
        // What cannot be listed or removed stops none of the rest; all are reported.
        let mut unremoved = Unremoved::default();
        let Some(current) = self.generation() else {
            let jobs = format!("{}/jobs", self.work_dir);
            let (_, stuck) = self.remove_jobs(&jobs, keep, &mut unremoved)?;
            if keep.is_empty() && !stuck {
                unremoved.note(self.remove(&jobs))?;
            }
            return unremoved.into_result();
        };
        // Verify ownership up front so a superseded holder's `clean_all` exits on the
        // marker check even when no directories are present to remove.
        self.verify_owner()?;
        // Clean the current generation's jobs directory, keeping live builds.
        self.remove_jobs(&self.jobs_dir(), keep, &mut unremoved)?;
        // Clean older generations (`jobs`, `jobs.<k>`, `clone.<k>` for `k < current`),
        // never `clones` (used by `build shell`) and never any generation `>= current`.
        let mut old_jobs = Vec::new();
        let mut old_clones = Vec::new();
        let listing = self.dialect.dirs(&self.work_dir, "*");
        let names = unremoved.take(self.list_dirs(&listing, &self.work_dir))?;
        for name in names.unwrap_or_default() {
            if name == "jobs" {
                old_jobs.push(format!("{}/{name}", self.work_dir));
            } else if let Some(k) = older_gen_suffix(&name, "jobs.", current) {
                let _ = k;
                old_jobs.push(format!("{}/{name}", self.work_dir));
            } else if let Some(k) = older_gen_suffix(&name, "clone.", current) {
                let _ = k;
                old_clones.push(format!("{}/{name}", self.work_dir));
            }
        }
        let mut kept_old = false;
        for dir in &old_jobs {
            let (kept, stuck) = self.remove_jobs(dir, keep, &mut unremoved)?;
            if kept {
                kept_old = true;
            } else if !stuck {
                unremoved.note(self.remove(dir))?;
            }
        }
        if !kept_old {
            for dir in &old_clones {
                unremoved.note(self.remove(dir))?;
            }
        }
        let clones_now = self.clones_dir();
        // Under each clone's lock: a prune beside a worktree add removes the empty
        // `worktrees` directory under it (hgl-ai#1530). A clone in use is skipped; its
        // checkout or removal prunes under the lock.
        let listing = self.dialect.dirs(&clones_now, "*");
        let repos = unremoved.take(self.list_dirs(&listing, &clones_now))?;
        for repo in repos.unwrap_or_default() {
            let clone = format!("{clones_now}/{repo}");
            if let Some(_guard) = unremoved.take(self.try_lock_clone(&clone))?.flatten() {
                unremoved.take(self.git(&clone, &["worktree", "prune"]))?;
            }
        }
        unremoved.into_result()
    }

    fn cargo_cache_slots(&self) -> Result<Vec<String>, HostError> {
        let dir = self.cargo_cache_dir();
        self.list_dirs(&self.dialect.cache_slots(&dir), &dir)
    }

    fn cargo_cache_path(&self, slot: &str) -> String {
        format!("{}/{slot}", self.cargo_cache_dir())
    }

    fn cargo_cache_size(&self, path: &str) -> Result<u64, HostError> {
        let out = self.exec(&self.dialect.cache_size(path), FILE_TREE_TIMEOUT)?;
        if out.ok
            && let Ok(bytes) = out.stdout.trim().parse()
        {
            return Ok(bytes);
        }
        Err(HostError::Failed(format!("measuring Cargo cache {path}")))
    }

    fn remove_cargo_cache(&self, path: &str) -> Result<(), HostError> {
        self.remove(path)
    }

    fn probe(&self, tools: &[String]) -> Result<Probe, HostError> {
        self.reachable()?;
        if !self.exists(&self.work_dir)? {
            self.mkdirs(&self.work_dir)?;
        }
        let mut p = Probe::default();
        let o = self.exec(&self.dialect.free_bytes(&self.work_dir), SHORT)?;
        p.free_gb = o
            .stdout
            .trim()
            .parse::<f64>()
            .ok()
            .map(|b| b as u64 / 1_000_000_000);
        for t in tools {
            let o = self.exec(&self.dialect.version(t), SHORT)?;
            if let Some(l) = o.stdout.lines().map(str::trim).find(|l| !l.is_empty()) {
                p.toolchains
                    .insert(t.clone(), l.chars().take(120).collect());
            }
        }
        Ok(p)
    }

    fn shell(&self, ws: &Workspace, env: &[(String, String)]) -> std::io::Result<i32> {
        supported(self.platform)?;
        let mut c = self.command(true);
        c.arg(self.dialect.interactive(&ws.src, env));
        Ok(c.status()?.code().unwrap_or(1))
    }
}

fn older_gen_suffix(name: &str, prefix: &str, current: u64) -> Option<u64> {
    name.strip_prefix(prefix)
        .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|n| n.parse::<u64>().ok())
        .filter(|k| *k < current)
}

fn copy(mut r: impl Read, file: &Mutex<std::fs::File>) {
    let mut buf = vec![0u8; 64 << 10];
    loop {
        match r.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if let Ok(mut f) = file.lock() {
                    let _ = f.write_all(&buf[..n]);
                }
            }
        }
    }
}

/// Like [`copy`], also retaining the last 2 KiB in `tail` so `run_step` can inspect
/// stderr for [`remote_owner::FENCED_MARK`].
fn copy_with_tail(
    r: impl Read,
    file: &Mutex<std::fs::File>,
    tail: &Mutex<Vec<u8>>,
    ack: Option<&OnceLock<Instant>>,
) {
    const KEEP: usize = 2048;
    pump_output(r, ack, |chunk| {
        if let Ok(mut f) = file.lock() {
            let _ = f.write_all(chunk);
        }
        if let Ok(mut t) = tail.lock() {
            let chunk = &chunk[chunk.len().saturating_sub(KEEP)..];
            let excess = (t.len() + chunk.len()).saturating_sub(KEEP);
            t.drain(..excess);
            t.extend_from_slice(chunk);
        }
    });
}

#[cfg(test)]
mod tests {
    mod short {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/support/short.rs"
        ));
    }

    use super::*;

    #[test]
    fn tracked_names_are_data_and_collection_checks_links() {
        let name = "suite 'a'; example";
        let d = Dialect::Posix;
        let command = d.list("/w/src", name);
        assert!(command.contains(&format!("pattern={}", d.quote(name))));
        assert!(command.contains("! -L") && command.contains("pwd -P"));
        assert!(d.cat("/w/src/out").contains("nofollow"));
        let d = Dialect::PowerShell;
        assert!(d.list("C:/w/src", name).contains("ReparsePoint"));
        assert!(d.cat("C:/w/src/out").contains("ReparsePoint"));
    }

    #[test]
    fn is_dir_refuses_a_link() {
        assert_eq!(
            Dialect::Posix.is_dir("/w/a b/src"),
            "test -d '/w/a b/src' && test ! -L '/w/a b/src'"
        );
        let ps = Dialect::PowerShell.is_dir("C:/w/src");
        assert!(
            ps.contains("Get-Item -LiteralPath 'C:/w/src' -Force"),
            "{ps}"
        );
        assert!(
            ps.contains("PSIsContainer") && ps.contains("ReparsePoint"),
            "{ps}"
        );
    }

    /// hgl-ai#1160, hgl-ai#1181: a reparse point (a junction or a symlink) anywhere in
    /// the tree is removed as the link itself. PowerShell 5.1's `Remove-Item -Recurse`
    /// deletes through a nested one, so the script does its own recursion over an
    /// enumeration that never descends.
    #[test]
    fn remove_deletes_a_reparse_point_as_the_link_at_any_depth() {
        let p = "C:/w/jobs/1/build";
        let ps = Dialect::PowerShell.remove(p);
        assert!(
            ps.contains("$root = Get-Item -LiteralPath 'C:/w/jobs/1/build' -Force"),
            "{ps}"
        );
        // The same check guards the path itself and every entry found below it.
        assert!(
            ps.contains("if ($i.Attributes -band [IO.FileAttributes]::ReparsePoint)"),
            "{ps}"
        );
        assert!(
            ps.contains(
                "if ($i.PSIsContainer) { [IO.Directory]::Delete($i.FullName, $false) } else { [IO.File]::Delete($i.FullName) }"
            ),
            "{ps}"
        );
        // One level at a time: `Get-ChildItem` without `-Recurse` lists a junction or
        // symlink without entering it, and each entry goes through the check above.
        assert!(
            ps.contains(
                "foreach ($c in @(Get-ChildItem -LiteralPath $i.FullName -Force -ErrorAction Stop)) { Remove-HglTree $c }"
            ),
            "{ps}"
        );
        assert!(!ps.contains("-Recurse"), "{ps}");
        assert!(!ps.contains("Remove-Item"), "{ps}");
        assert!(
            ps.contains("catch { [Console]::Error.WriteLine($_.Exception.Message); exit 1 }"),
            "{ps}"
        );
        let sh = Dialect::Posix.remove(p);
        assert!(
            sh.starts_with("rm -rf 'C:/w/jobs/1/build' "),
            "POSIX removes the link itself: {sh}"
        );
    }

    #[test]
    fn powershell_cleanup_clears_readonly_git_objects_before_deletion() {
        let ps = Dialect::PowerShell.remove("C:/w/clone.1/demo");
        let clear = "if ($i.Attributes -band [IO.FileAttributes]::ReadOnly) { $i.Attributes = $i.Attributes -band (-bnot [IO.FileAttributes]::ReadOnly) }";
        for delete in [
            "[IO.File]::Delete($i.FullName)",
            "[IO.Directory]::Delete($i.FullName, $false)",
        ] {
            assert!(ps.contains(&format!("{clear}\n{delete}")), "{ps}");
        }
    }

    /// hgl-ai#1250: a silenced `Get-Item` of an absent path left PowerShell's status
    /// failed, and the script, with no statement after it, exited 1 with nothing on
    /// stderr: every removal of an absent job directory or cache slot failed. Silenced,
    /// it also took an unreadable path for an absent one (r16 on #1253). Only a missing
    /// item or drive exits 0 before the removal; any other error exits 1 with its message
    /// on stderr as plain text.
    #[test]
    fn remove_of_an_absent_path_exits_0_in_powershell() {
        let ps = Dialect::PowerShell.remove("C:/w/jobs");
        let tail: Vec<&str> = ps.lines().rev().take(5).collect();
        let fail = "[Console]::Error.WriteLine($_.Exception.Message); exit 1";
        assert_eq!(
            tail,
            [
                "exit 0".to_string(),
                format!("try {{ Remove-HglTree $root }} catch {{ {fail} }}"),
                format!("catch {{ {fail} }}"),
                "catch [System.Management.Automation.ItemNotFoundException], \
                 [System.Management.Automation.DriveNotFoundException] { exit 0 }"
                    .to_string(),
                "try { $root = Get-Item -LiteralPath 'C:/w/jobs' -Force -ErrorAction Stop }"
                    .to_string(),
            ],
            "{ps}"
        );
        assert!(!ps.contains("SilentlyContinue"), "{ps}");
        assert!(!ps.contains("Write-Error"), "plain text on stderr: {ps}");
    }

    /// hgl-ai#1250: a failed removal names the remote's message and exit code; with
    /// nothing on stderr, it says so rather than `no message`.
    #[test]
    fn a_failed_command_names_its_message_and_exit_code() {
        let out = |code, stderr: &str| Out {
            ok: false,
            code,
            stdout: String::new(),
            stderr: stderr.into(),
        };
        assert_eq!(
            failure(&out(Some(1), "first\nAccess to the path is denied.\n\n")),
            "Access to the path is denied. (exit 1)"
        );
        assert_eq!(failure(&out(Some(1), "")), "exit 1, nothing on stderr");
        assert_eq!(
            failure(&out(None, " \n")),
            "no exit code, nothing on stderr"
        );
        // A container command's stderr names its exit code already.
        assert_eq!(
            failure(&out(Some(1), "container command diagnostic (exit 1)")),
            "container command diagnostic (exit 1)"
        );
    }

    #[test]
    fn socket_limit_reserves_openssh_suffix() {
        let label = "r";
        let dir = PathBuf::from("x".repeat(socket_limit() - "/r.sock".len()));
        assert_eq!(
            control_socket(&dir, label, None).unwrap().as_os_str().len(),
            socket_limit()
        );
        let too_long = PathBuf::from("x".repeat(socket_limit() - "/r.sock".len() + 1));
        assert!(control_socket(&too_long, label, None).is_err());
    }

    /// hgl-ai#1122 review r6: where `<label>.sock` fits, an owner's socket fits too, with
    /// no runtime directory; past that, the runtime directory as before.
    #[test]
    fn an_owned_socket_fits_wherever_the_label_socket_did() {
        let tag = owner_tag(0, 1);
        assert_eq!(tag.len(), 6, "{tag}");
        assert!(!tag.contains('.'));
        for label in ["r", "win1", "a-long-remote-label"] {
            let edge = socket_limit() - format!("/{label}.sock").len();
            for len in [edge.saturating_sub(10), edge] {
                let dir = PathBuf::from("x".repeat(len));
                assert!(control_socket(&dir, label, None).is_ok());
                let own = own_socket(&dir, label, &tag, None).unwrap();
                assert!(own.as_os_str().len() <= socket_limit(), "{}", own.display());
                assert_ne!(own, control_socket(&dir, label, None).unwrap());
            }
            let too_long = PathBuf::from("x".repeat(edge + 1));
            assert!(control_socket(&too_long, label, None).is_err());
            if format!("{label}.sock").len() > tag.len() {
                // Still room for the bare tag: one past the label socket's edge.
                assert!(own_socket(&too_long, label, &tag, None).is_ok());
            }
        }
        // A real directory at the edge, without XDG_RUNTIME_DIR: the owner starts. (None
        // can be made where the temporary directory itself is already too long.)
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        if let Some(edge) = socket_limit()
            .checked_sub("/win1.sock".len() + base.as_os_str().len() + 1)
            .filter(|n| *n > 0)
        {
            let dir = base.join("d".repeat(edge));
            assert_eq!(dir.join("win1.sock").as_os_str().len(), socket_limit());
            let conn = Conn::make(
                "win1",
                "host",
                "ssh".into(),
                &dir,
                Dialect::Posix,
                true,
                None,
            )
            .unwrap();
            assert!(conn.socket().starts_with(&dir) && conn.socket() != dir.join("win1.sock"));
            assert_eq!(conn.link.as_deref(), Some(dir.join("win1.sock").as_path()));
        }
        // Readable where there is room.
        let own = own_socket(Path::new("/s"), "win1", &tag, None).unwrap();
        assert_eq!(own, Path::new("/s").join(format!("win1.{tag}.sock")));
    }

    /// hgl-ai#1122 review r6: however many connections a process makes, an owned socket's
    /// name stays six characters at a one-character label's `<label>.sock` edge: 36 live
    /// ones per path, each its own; a slot is reused once its connection drops.
    #[test]
    fn owned_socket_names_stay_bounded() {
        let label = "b";
        let dir = PathBuf::from("y".repeat(socket_limit() - format!("/{label}.sock").len()));
        assert!(control_socket(&dir, label, None).is_ok(), "the old edge");
        let mut held = Vec::new();
        for _ in 0..36 {
            let socket = claim_socket(&dir, label, None).unwrap();
            assert!(
                socket.as_os_str().len() <= socket_limit(),
                "{}",
                socket.display()
            );
            assert_eq!(socket.file_name().unwrap().len(), 6, "{}", socket.display());
            held.push(socket);
        }
        let distinct: std::collections::BTreeSet<_> = held.iter().collect();
        assert_eq!(distinct.len(), 36);
        assert!(claim_socket(&dir, label, None).is_err(), "a 37th live one");
        release_socket(&held[7]);
        assert_eq!(claim_socket(&dir, label, None).unwrap(), held[7]);
        // Far more connections over time: never a longer name.
        for _ in 0..2000 {
            let socket = claim_socket(&dir, label, None).unwrap_or_else(|_| {
                release_socket(&held[0]);
                claim_socket(&dir, label, None).unwrap()
            });
            assert_eq!(socket.file_name().unwrap().len(), 6);
            release_socket(&socket);
        }
        for socket in &held {
            release_socket(socket);
        }
    }

    /// hgl-ai#1122 review r6: at the edge of two-character labels, 37 distinct labels (more
    /// than one-character slots) are live at once, each with its own socket within the
    /// old budget; the bare names never collide across labels or widths.
    #[test]
    fn distinct_labels_share_a_wider_slot_space() {
        let dir = PathBuf::from("z".repeat(socket_limit() - "/aa.sock".len()));
        assert_eq!(slot_width(&dir), 2);
        let labels: Vec<String> = (0..37)
            .map(|i| format!("{}{}", DIGITS[i / 36] as char, DIGITS[i % 36] as char))
            .collect();
        let mut held = Vec::new();
        for label in &labels {
            assert!(
                control_socket(&dir, label, None).is_ok(),
                "{label}: the old edge"
            );
            let socket = claim_socket(&dir, label, None).unwrap();
            assert!(
                socket.as_os_str().len() <= socket_limit(),
                "{}",
                socket.display()
            );
            held.push(socket);
        }
        let distinct: std::collections::BTreeSet<_> = held.iter().collect();
        assert_eq!(distinct.len(), 37);
        // One width per directory; the PID is fixed-width, so widths never meet.
        assert_eq!(
            slot_width(&PathBuf::from("z".repeat(socket_limit() - "/a.sock".len()))),
            1
        );
        assert_eq!(slot_width(Path::new("/s")), 3);
        assert_ne!(owner_tag(36, 2), owner_tag(1, 1));
        for socket in &held {
            release_socket(socket);
        }
    }

    #[test]
    fn borrowed_long_path_without_runtime_connects_directly() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("d".repeat(120));
        for runtime in [None, Some(Path::new(""))] {
            let conn = Conn::make(
                "r",
                "host",
                "ssh".into(),
                &dir,
                Dialect::Posix,
                false,
                runtime,
            )
            .unwrap();
            assert!(conn.opts().iter().any(|o| o == "ControlPath=none"));
        }
    }

    /// hgl-ai#1532: a direct connection has no master of this process. A check must not
    /// read that as a drop: it left a healthy remote down every heartbeat, and a job
    /// preparation landing in the gap was refused as unreachable.
    #[test]
    #[cfg(feature = "integration")]
    fn a_direct_connection_stays_reachable_across_checks() {
        let tmp = tempfile::Builder::new().prefix("hbd").tempdir().unwrap();
        let state = tmp.path().join("remote");
        std::fs::create_dir_all(&state).unwrap();
        let fake = Path::new("tests/support/fake-ssh").canonicalize().unwrap();
        let conn = Conn::direct(
            "r1",
            state.to_str().unwrap(),
            fake,
            tmp.path(),
            Dialect::Posix,
        )
        .unwrap();
        assert!(conn.check(), "the remote answers");
        let generation = conn.generation();
        for _ in 0..5 {
            assert!(conn.check(), "the remote answers again");
            assert!(
                conn.is_reachable(),
                "a check marked a healthy connection down"
            );
            assert_eq!(conn.generation(), generation, "a check counted a drop");
        }
    }

    #[test]
    fn powershell_stdin_connects_fresh_using_the_selected_lan_endpoint() {
        let tmp = tempfile::tempdir().unwrap();
        let conn =
            Conn::direct("r", "host", "ssh".into(), tmp.path(), Dialect::PowerShell).unwrap();
        conn.lock().dial = Dial::Lan {
            addr: "192.0.2.1:2222".parse().unwrap(),
            key_alias: "host.example.invalid".into(),
        };
        let cmd = conn.powershell_stdin_command();
        let args: Vec<_> = cmd.get_args().map(|arg| arg.to_str().unwrap()).collect();
        for option in [
            "ControlPath=none",
            "ControlMaster=no",
            "HostName=192.0.2.1",
            "Port=2222",
            "HostKeyAlias=host.example.invalid",
        ] {
            assert!(args.contains(&option), "{args:?}");
        }
        assert!(args.ends_with(&["-T", "host"]));
    }

    #[test]
    fn bootstrap_ack_is_removed_from_stderr_once() {
        let marker = remote_owner::PS_STDIN_ACK;
        let long_diagnostic = format!("{}{marker}\n", "x".repeat(8192));
        let input = format!("{long_diagnostic}warning\r\n{marker}\r\n{marker}\nerror");
        let ack = OnceLock::new();
        let mut received = Vec::new();
        pump_output(input.as_bytes(), Some(&ack), |chunk| {
            received.extend_from_slice(chunk)
        });
        assert!(!waiting_for_bootstrap(Some(&ack)));
        assert_eq!(
            received,
            format!("{long_diagnostic}warning\r\n{marker}\nerror").into_bytes()
        );
    }

    #[test]
    fn clone_locks_stay_in_each_configured_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = tmp.path().join("runtime");
        std::fs::create_dir(&runtime).unwrap();
        for name in ["one", "two"] {
            let dir = tmp.path().join(name);
            let conn = Conn::direct("r", "host", "ssh".into(), &dir, Dialect::Posix).unwrap();
            let mut conn = Arc::into_inner(conn).unwrap_or_else(|| panic!("unexpected sharing"));
            conn.socket = runtime.join("fallback.sock");
            let ex = Ssh::new(
                Platform::Linux,
                Dialect::Posix,
                "/work",
                BTreeMap::new(),
                Arc::new(conn),
            );
            let _guard = ex.lock_clone("/work/repo").unwrap();
            assert!(dir.join("r.clone.repo.lock").exists());
        }
        assert!(std::fs::read_dir(runtime).unwrap().next().is_none());
    }

    // What only a real Windows host checks: that PowerShell runs these scripts as
    // intended. Here: their text.
    #[test]
    fn powershell_text() {
        let d = Dialect::PowerShell;
        assert_eq!(d.quote("it's"), "'it''s'");
        let s = d.step(
            "C:/w/jobs/1/src/.",
            &[("HGL_AI_BUILD_DIR".into(), "C:/w/jobs/1/build".into())],
            "cargo test",
        );
        assert!(s.starts_with(
            "$ErrorActionPreference = 'Continue'\nWrite-Output ('hgl-ai-pid ' + $PID)\n"
        ));
        assert!(s.contains("$env:HGL_AI_BUILD_DIR = 'C:/w/jobs/1/build'\n"));
        assert!(s.contains(
            "Set-Location -LiteralPath 'C:/w/jobs/1/src/.' -ErrorAction Stop\n$global:LASTEXITCODE = 0\ncargo test\n"
        ));
        assert!(s.ends_with("exit $LASTEXITCODE"));
        let c = d.command("exit 0").unwrap();
        let b64 = c.rsplit(' ').next().unwrap();
        let raw = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .unwrap();
        let back: Vec<u16> = raw
            .chunks(2)
            .map(|p| u16::from_le_bytes([p[0], p[1]]))
            .collect();
        assert_eq!(
            String::from_utf16(&back).unwrap(),
            "$ProgressPreference = 'SilentlyContinue'\nexit 0"
        );
        assert!(c.starts_with(
            "powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -EncodedCommand "
        ));
        assert_eq!(d.kill_tree(42), "taskkill /T /F /PID 42");
        assert_eq!(
            d.git("C:/w/clones/x", &["fetch", "origin"]),
            "$env:GIT_TERMINAL_PROMPT = '0'\ngit -C 'C:/w/clones/x' 'fetch' 'origin'\nexit $LASTEXITCODE"
        );
        assert!(d.command(&"x".repeat(MAX_COMMAND)).is_err());
    }

    #[test]
    fn powershell_refreshes_path_for_tool_lookup_and_steps() {
        let d = Dialect::PowerShell;
        let step = d.step(
            "C:/w/jobs/1/src/.",
            &[("PATH".into(), "C:/custom".into())],
            "cargo fmt --check",
        );
        let refresh = step
            .find(PS_REFRESH_PATH)
            .expect("step refreshes PATH from Windows environment");
        let env_set = step
            .find("$env:PATH = 'C:/custom'")
            .expect("step env overrides PATH");
        assert!(refresh < env_set, "refresh runs before step env overrides");
        assert!(d.command(&step).is_ok());

        let has_cargo = d.has_tool("cargo");
        assert!(has_cargo.starts_with(PS_REFRESH_PATH));
        assert!(has_cargo.contains("Get-Command -Name 'cargo'"));
        assert!(d.command(&has_cargo).is_ok());

        let ver = d.version("cargo");
        assert!(ver.starts_with(PS_REFRESH_PATH));
        assert!(ver.contains("Get-Command 'cargo'"));
        assert!(d.command(&ver).is_ok());

        let shell = d.interactive("C:/w/shells/1/src", &[]);
        let b64 = shell.rsplit(' ').next().unwrap();
        let raw = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .unwrap();
        let back: Vec<u16> = raw
            .chunks(2)
            .map(|p| u16::from_le_bytes([p[0], p[1]]))
            .collect();
        let decoded = String::from_utf16(&back).unwrap();
        assert!(decoded.starts_with(PS_REFRESH_PATH));
    }

    #[test]
    fn cache_size_scripts_use_literal_paths_and_report_bytes() {
        let path = "work dir/it's cache";
        let ps = Dialect::PowerShell.cache_size(path);
        assert!(ps.contains("Test-Path -LiteralPath 'work dir/it''s cache'"));
        assert!(ps.contains("Get-ChildItem -LiteralPath 'work dir/it''s cache' -File -Force -Recurse -ErrorAction Stop"));
        assert!(ps.ends_with("[uint64]$size"));
        let sh = Dialect::Posix.cache_size(path);
        assert!(sh.contains(r"du -sk 'work dir/it'\''s cache'"));
        assert!(sh.contains("if [ ! -e "));
        assert!(sh.contains("$1 * 1024"));
    }

    #[test]
    fn long_control_socket_uses_private_runtime_and_is_stable() {
        let tmp = tempfile::tempdir().unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let runtime = tmp.path().canonicalize().unwrap();
        let dir = tmp.path().join("d".repeat(120));
        std::fs::create_dir(&dir).unwrap();
        if fallback_socket(&runtime.join("hgl-ai"), &dir, "remote")
            .as_os_str()
            .len()
            > socket_limit()
        {
            assert!(control_socket(&dir, "remote", Some(&runtime)).is_err());
            return;
        }
        let first = control_socket(&dir, "remote", Some(&runtime)).unwrap();
        assert!(first.as_os_str().len() <= socket_limit());
        assert_eq!(
            first,
            control_socket(&dir, "remote", Some(&runtime)).unwrap()
        );
        assert_ne!(
            first,
            control_socket(&dir, "other", Some(&runtime)).unwrap()
        );
        assert!(control_socket(&dir, "remote", None).is_err());
        std::os::unix::net::UnixListener::bind(&first).unwrap();
    }

    #[test]
    fn posix_text() {
        let d = Dialect::Posix;
        assert_eq!(d.quote("it's"), r"'it'\''s'");
        assert_eq!(d.command("echo hi").unwrap(), "sh -c 'echo hi'");
        let s = d.step("/w/src/.", &[("A".into(), "b c".into())], "make");
        assert_eq!(
            s,
            "echo \"hgl-ai-pid $$\"\nexport A='b c'\ncd '/w/src/.' || exit 1\nmake"
        );
        assert_eq!(
            d.step_body("/w/src/.", &[("A".into(), "b c".into())], "make"),
            "export A='b c'\ncd '/w/src/.' || exit 1\nmake"
        );
    }

    #[test]
    fn older_gen_suffix_matches_only_strictly_older_generations() {
        assert_eq!(older_gen_suffix("jobs.1", "jobs.", 2), Some(1));
        assert_eq!(older_gen_suffix("jobs.2", "jobs.", 2), None);
        assert_eq!(older_gen_suffix("jobs.3", "jobs.", 2), None);
        assert_eq!(older_gen_suffix("jobs.", "jobs.", 2), None);
        assert_eq!(older_gen_suffix("jobs.a", "jobs.", 2), None);
        assert_eq!(older_gen_suffix("clone.1", "clone.", 3), Some(1));
        assert_eq!(older_gen_suffix("clones", "clone.", 3), None);
    }

    #[test]
    fn recorded_ssh_names_generation_roots_and_binds_owner() {
        let tmp = tempfile::tempdir().unwrap();
        let conn = Conn::direct("r", "host", "ssh".into(), tmp.path(), Dialect::Posix).unwrap();
        let plain = Ssh::new(
            Platform::Windows,
            Dialect::Posix,
            "/remote/work",
            BTreeMap::new(),
            conn.clone(),
        );
        assert_eq!(plain.generation(), None);
        assert_eq!(plain.owner(), None);
        assert_eq!(plain.jobs_dir(), "/remote/work/jobs");
        assert_eq!(plain.clones_dir(), "/remote/work/clones");

        let rec = Ssh::new(
            Platform::Windows,
            Dialect::Posix,
            "/remote/work",
            BTreeMap::new(),
            conn,
        )
        .recorded();
        assert_eq!(rec.generation(), Some(1));
        assert_eq!(rec.owner(), None);
        assert_eq!(rec.jobs_dir(), "/remote/work/jobs.1");
        assert_eq!(rec.clones_dir(), "/remote/work/clone.1");
        rec.set_owner(12345, 7).unwrap();
        assert_eq!(
            rec.owner(),
            Some(OwnerMarker {
                locks: 12345,
                generation: 7
            })
        );
        assert!(rec.set_owner(-1, 7).is_err());
    }

    /// BUILD-19: every mutating remote operation (`mkdirs`, `remove`, `git`) runs through
    /// `exec_recorded`, never directly through unguarded `self.exec(...)`.
    #[test]
    fn every_mutating_remote_operation_uses_the_recorded_launcher() {
        let src = include_str!("ssh.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap();
        for forbidden in [
            "self.exec(&self.dialect.mkdirs(",
            "self.exec(&self.dialect.remove(",
            "self.exec(&self.dialect.git(",
        ] {
            assert!(
                !prod.contains(forbidden),
                "unguarded mutating remote command found: {forbidden}"
            );
        }
        assert!(prod.contains("self.exec_recorded(\"git\""));
        assert!(prod.contains("self.exec_recorded(\n            \"mkdirs\""));
        assert!(prod.contains("self.exec_recorded(\n            \"remove\""));
        assert!(prod.contains("remote_owner::recorded_command("));
        assert!(prod.contains("self.kill_recorded_nonce("));
    }
}
