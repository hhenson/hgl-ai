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

mod journal;
mod tree;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};
pub(crate) use tree::CopyError;

use crate::build::{Platform, RemoteBoot};
use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};

use super::remote_helper::{self, ARG as HELPER_ARG};
use super::remote_owner::{self, RemoteCmd};
pub use super::remote_owner::{OwnerMarker, RemoteContainer, RemoteRecord};
pub use super::route::Dial;
use super::{
    Cancel, Checkout, Executor, HostError, Out, Prep, Probe, RawOut, StepRun, StepSpec, Takeover,
    Workspace, expand_vars,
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

/// Why [`Ssh::fetch`] has no copy of a file.
enum Unfetched {
    Grew,
    Unreadable,
    /// The connection, the remote's disk or this host's own.
    Host(String),
}

/// Longest command line sent; `cmd.exe`, Windows OpenSSH's default shell, takes 8191.
pub const MAX_COMMAND: usize = 8000;
/// ssh's own exit status for a connection error.
const SSH_FAILED: i32 = 255;
/// What [`Dialect::cat`] exits with for a file that the account may not read.
const UNREADABLE: i32 = 66;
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

/// What ends a remote command before its own time limit. By default nothing.
#[derive(Clone, Copy, Default)]
struct Until<'a> {
    cancel: Option<&'a Cancel>,
    /// When the step that it prepares has used its time.
    deadline: Option<Instant>,
    /// A test's own word that the time has run out.
    #[cfg(test)]
    run_out: Option<&'a AtomicBool>,
}

impl<'a> Until<'a> {
    fn stop(cancel: &'a Cancel) -> Self {
        Self {
            cancel: Some(cancel),
            ..Self::default()
        }
    }

    fn stopped(self) -> bool {
        self.cancel.is_some_and(Cancel::is_cancelled)
    }

    fn expired(self) -> bool {
        #[cfg(test)]
        if self.run_out.is_some_and(|out| out.load(Ordering::SeqCst)) {
            return true;
        }
        self.deadline.is_some_and(|at| Instant::now() >= at)
    }

    /// `most`, or what is left of the step's time.
    fn left(self, most: Duration) -> Duration {
        self.deadline.map_or(most, |at| {
            most.min(at.saturating_duration_since(Instant::now()))
        })
    }

    fn check(self) -> Result<(), HostError> {
        if self.stopped() {
            Err(HostError::Failed("stopped".into()))
        } else if self.expired() {
            Err(HostError::Failed("the step's time ran out".into()))
        } else {
            Ok(())
        }
    }
}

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
            "Set-Location -LiteralPath {} -ErrorAction Stop\n{}",
            self.quote(dir),
            crate::powershell::step_script(run)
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
Get-ChildItem -Force -LiteralPath $item.FullName -Filter {} | ForEach-Object {{ if ($_.PSIsContainer -or ($_.Attributes -band [IO.FileAttributes]::ReparsePoint)) {{ "! $($_.FullName)" }} else {{ "$($_.Length) $($_.LastWriteTimeUtc.Ticks) $($_.FullName)" }} }}"#,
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
 if [ -L "$f" ] || [ ! -f "$f" ]; then
  if [ -L "$f" ] || [ -e "$f" ]; then printf '! %s/%s\n' "$dir" "$name"; fi
  continue
 fi
 x=-; [ ! -x "$f" ] || x=x
 v=$(stat -c '%s %i:%y:%z' "$f") || continue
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
                let file = self.quote(file);
                format!(
                    "dir={}; cd -P \"$dir\" && [ \"$(pwd -P)\" = \"$dir\" ] && {{ [ -r ./{file} ] || exit {UNREADABLE}; }} && dd if=./{file} iflag=nofollow,nonblock status=none",
                    self.quote(dir)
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

pub use crate::powershell::encode_ps;

/// The lines of a listing of the remote records, if it is whole.
fn listed_records(out: &Out) -> Result<std::str::Lines<'_>, HostError> {
    let lines = if out.ok {
        remote_owner::whole_listing(&out.stdout)
    } else {
        Err(failure(out))
    };
    lines.map_err(|why| HostError::Failed(format!("listing remote records: {why}")))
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
/// was killed for the timeout, or `ended` came before its end or that of its output. A
/// PowerShell stdin envelope also has a startup deadline.
fn run_with_timeout(
    mut cmd: Command,
    stdin: Option<&[u8]>,
    timeout: Duration,
    output_limit: u64,
    powershell_stdin: bool,
    ended: impl Fn() -> bool,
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
        if startup_timed_out || now >= deadline || ended() {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    // Nobody reads the output of a killed command. What the program started can hold the
    // pipes after its end: `ended` ends that wait too.
    let mut cut = status.is_none();
    let mut collect = |h: Option<std::sync::mpsc::Receiver<Vec<u8>>>| {
        let most = Instant::now() + Duration::from_secs(5);
        while let Some(rx) = h.as_ref().filter(|_| !cut) {
            match rx.recv_timeout(Duration::from_millis(20)) {
                Ok(read) => return read,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) if Instant::now() < most => {
                    cut = ended();
                }
                Err(_) => break,
            }
        }
        Vec::new()
    };
    let (out, err) = (collect(out), collect(err));
    let status = status.filter(|_| !cut);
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
        ended: impl Fn() -> bool,
    ) -> std::io::Result<Captured> {
        let powershell_stdin = self.dialect == Dialect::PowerShell && stdin.is_some();
        let mut c = if powershell_stdin {
            self.powershell_stdin_command()
        } else {
            self.command(false)
        };
        c.arg(cmdline);
        run_with_timeout(c, stdin, timeout, u64::MAX, powershell_stdin, ended)
    }

    fn control(&self, op: &str) -> bool {
        self.control_until(op, Until::default())
    }

    fn control_until(&self, op: &str, until: Until<'_>) -> bool {
        let ended = || until.check().is_err();
        let mut c = Command::new(&self.program);
        c.arg("-o")
            .arg(format!("ControlPath={}", self.socket.display()))
            .args(["-O", op])
            .arg(&self.alias);
        matches!(
            run_with_timeout(c, None, Duration::from_secs(10), u64::MAX, false, ended),
            Ok(Captured {
                status: Some(0),
                ..
            })
        )
    }

    /// The remote answers a no-op through the master.
    pub fn answers(&self) -> bool {
        self.answers_until(Until::default())
    }

    /// Also `false` once `until` ends the question: that says nothing of the remote.
    fn answers_until(&self, until: Until<'_>) -> bool {
        let ended = || until.check().is_err();
        matches!(
            self.run(self.dialect.noop(), None, Duration::from_secs(20), ended),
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
        match run_with_timeout(child, None, Duration::from_secs(5), 4096, false, || false) {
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
        self.lost_until(g, Until::default())
    }

    /// Also `true` once `until` ends the question: that says nothing of the connection.
    fn lost_until(&self, g: u64, until: Until<'_>) -> bool {
        self.generation() != g
            || (self.owned && (!self.master_alive() || !self.control_until("check", until)))
            || !self.answers_until(until)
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

    pub(super) fn master_command(&self, dial: &Dial) -> Command {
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
            .stdout(Stdio::null());
        c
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
        let child = self
            .master_command(dial)
            .stderr(log)
            .spawn()
            .map_err(|e| format!("starting ssh: {e}"))?;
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

/// A remote command or scratch directory that still needs cleanup.
#[derive(Clone, PartialEq)]
enum Orphan {
    /// Unrecorded SSH shell that received permission to start.
    Pid {
        pid: u32,
        runner_tmp: String,
        recipe_end: Arc<OnceLock<(Instant, i32)>>,
    },
    StepScratch(String),
    /// Recorded `Ssh` (BUILD-19): killed via guarded command.
    Recorded {
        owner: OwnerMarker,
        nonce: String,
        /// What it may write; `None` for a tree command, which picks its checkout itself.
        roots: Option<Vec<String>>,
        /// The shared clone whose refs it writes too. No checkout is made there.
        clone: Option<String>,
        runner_tmp: Option<String>,
    },
}

impl Orphan {
    /// Whether it may write outside each of the directories `others`, where tree could make
    /// a checkout.
    fn leaves(&self, others: &[String]) -> bool {
        if let Self::StepScratch(path) = self {
            return !others
                .iter()
                .any(|other| Path::new(path).starts_with(other));
        }
        let Self::Recorded {
            roots: Some(roots), ..
        } = self
        else {
            return true;
        };
        let within = |root: &String| others.iter().any(|o| Path::new(root).starts_with(o));
        !roots.iter().all(within)
    }

    /// Whether it may write in `dir`, or in any checkout for `None`.
    fn touches(&self, dir: Option<&str>) -> bool {
        if let (Self::StepScratch(path), Some(dir)) = (self, dir) {
            return Path::new(path).starts_with(dir) || Path::new(dir).starts_with(path);
        }
        let (
            Self::Recorded {
                roots: Some(roots),
                clone,
                ..
            },
            Some(dir),
        ) = (self, dir)
        else {
            return true;
        };
        roots
            .iter()
            .chain(clone)
            .any(|root| Path::new(root).starts_with(dir) || Path::new(dir).starts_with(root))
    }
}

/// A recorded command that was started. Unless [`Tracked::ended`] is called it becomes
/// an [`Orphan`]: only proof drops it.
struct Tracked<'a> {
    orphans: &'a Mutex<Vec<Orphan>>,
    orphan: Option<Orphan>,
    /// Let go only after `orphan` is listed.
    entry: Option<journal::Entry>,
}

impl Tracked<'_> {
    fn ended(&mut self) {
        self.orphan = None;
        if let Some(entry) = self.entry.take() {
            entry.ended();
        }
    }

    /// The wrapper answered with the command's own status, after emptying its session.
    /// From 128 on, the wrapper itself may have been killed, or the session lost.
    fn answered(&mut self, code: Option<i32>) {
        if code.is_some_and(|c| c < 128) {
            self.ended();
        }
    }
}

impl Drop for Tracked<'_> {
    fn drop(&mut self) {
        if let Some(orphan) = self.orphan.take() {
            self.orphans
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(orphan);
        }
    }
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

/// Ownership of recorded remote commands.
struct RemoteOwnership {
    /// Unique identifier of this proxy instance (makes retrying exclusive marker creation
    /// idempotent after an SSH drop mid-takeover).
    instance_id: String,
    /// The staged remote helper of a POSIX remote and the connection generation it was
    /// checked under: checked again after a reconnect.
    helper: Mutex<Option<(u64, String)>>,
    /// `owner/<locks>.<generation>`, bound from the lane's hub lease before takeover.
    owner: Mutex<Option<OwnerMarker>>,
    /// The remote has refused a command of `owner` for a higher one.
    superseded: AtomicBool,
    /// Late Windows launches must be fenced before another command uses their roots.
    cancelled_starts: Arc<Starts>,
}

/// The Windows starts to fence. One caller at a time does that, without the lock: a stop
/// ends the wait of the others too.
#[derive(Default)]
struct Starts {
    state: Mutex<StartsState>,
    changed: Condvar,
}

#[derive(Default)]
struct StartsState {
    /// Each stays here until it is proven gone.
    pending: Vec<(OwnerMarker, String)>,
    fencing: bool,
    /// Told `true` at each wait for the turn, under the lock that the wait gives up.
    #[cfg(test)]
    waits: Option<std::sync::mpsc::Sender<bool>>,
}

impl Starts {
    fn lock(&self) -> std::sync::MutexGuard<'_, StartsState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Wait for the turn to fence.
    fn turn(self: &Arc<Self>, until: Until<'_>) -> Result<Fencing<'_>, HostError> {
        let _hook = until.cancel.map(|cancel| {
            let starts = self.clone();
            cancel.hook(move || {
                // A waiter that has just seen no stop holds the lock until it waits.
                drop(starts.lock());
                starts.changed.notify_all();
            })
        });
        let mut state = self.lock();
        while state.fencing {
            until.check()?;
            #[cfg(test)]
            if let Some(waits) = &state.waits {
                let _ = waits.send(true);
            }
            state = match until.deadline {
                None => self.changed.wait(state).unwrap_or_else(|e| e.into_inner()),
                Some(_) => {
                    let waited = self.changed.wait_timeout(state, until.left(Duration::MAX));
                    waited.unwrap_or_else(|e| e.into_inner()).0
                }
            };
        }
        state.fencing = true;
        Ok(Fencing(self))
    }
}

struct Fencing<'a>(&'a Starts);

impl Drop for Fencing<'_> {
    fn drop(&mut self) {
        self.0.lock().fencing = false;
        self.0.changed.notify_all();
    }
}

/// A remote host built over ssh.
pub struct ShellExecutor {
    target: Target,
    platform: Platform,
    dialect: Dialect,
    work_dir: String,
    sdk: BTreeMap<String, String>,
    kick: Arc<tokio::sync::Notify>,
    /// Commands not proven gone: killed by [`Executor::settle`], and kept until then.
    orphans: Mutex<Vec<Orphan>>,
    /// The same for all processes that use this proxy root.
    journal: journal::Journal,
    settling_orphans: Mutex<()>,
    /// Each remote command is over its time limit (tests).
    expired: AtomicBool,
    /// Bytes of artifacts one step may bring back.
    /// `Some` for a builder service lane (BUILD-19) and for `build shell` (BUILD-14), which
    /// follows the marker of that lane; `None` for unrecorded callers.
    recorded: Option<RemoteOwnership>,
    waits: crate::waits::Live,
    cap: String,
    checks: Option<String>,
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
    Container { digest: String },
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
            journal: Default::default(),
            settling_orphans: Mutex::new(()),
            expired: Default::default(),
            recorded: None,
            waits: Default::default(),
            cap: "cap".into(),
            checks: None,
        }
    }

    /// Fence every mutating and kill command to the owner marker.
    /// The interactive shell takes no ownership: see [`Ssh::following`].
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
            superseded: Default::default(),
            cancelled_starts: Default::default(),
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

    /// Share the lost commands with each process that names the same `dir`.
    pub fn with_journal(mut self, dir: PathBuf) -> Self {
        self.journal = journal::Journal::at(dir);
        self
    }

    /// Record commands under the marker of the builder that owns the remote now, without
    /// taking it over: `build shell`. The next owner's takeover ends them too.
    pub fn following(self) -> Result<Self, HostError> {
        match self.highest_marker()? {
            Some(marker) => {
                self.taken_over(marker)?;
                Ok(self.with_owner(marker))
            }
            None => Err(HostError::Failed(
                "no builder has taken this remote yet: start it first".into(),
            )),
        }
    }

    /// Follow a later owner, which can have come since [`Ssh::following`].
    pub(crate) fn follow_owner(&self) -> Result<(), HostError> {
        let Some(rec) = &self.recorded else {
            return Ok(());
        };
        let highest = self.highest_marker()?;
        if let Some(marker) = highest.filter(|_| highest > self.owner()) {
            self.taken_over(marker)?;
            *rec.owner.lock().unwrap_or_else(|e| e.into_inner()) = highest;
            rec.superseded.store(false, Ordering::SeqCst);
        }
        Ok(())
    }

    /// Whether the takeover of `owner` has ended every recorded command of the former
    /// owners. Until then nobody but that owner may use the remote.
    fn taken_over(&self, owner: OwnerMarker) -> Result<(), HostError> {
        let cmd = remote_owner::list_records(self.dialect, &self.work_dir, owner);
        let out = self.exec_guarded(&cmd.map_err(HostError::Failed)?, SHORT, Until::default())?;
        let mut lines = listed_records(&out)?;
        let former = |line: &str| {
            let (marker, file) = line.strip_prefix("FILE ")?.trim().split_once(' ')?;
            Some(OwnerMarker::parse(marker)? < owner && file.ends_with(".json"))
        };
        if lines.any(|line| former(line) == Some(true)) {
            return Err(HostError::Failed(
                "a builder is still taking this remote over: try again once it has started".into(),
            ));
        }
        Ok(())
    }

    fn highest_marker(&self) -> Result<Option<OwnerMarker>, HostError> {
        let step = "reading the last remote owner";
        let cmd = remote_owner::highest_owner(self.dialect, &self.work_dir);
        let out = self.exec_owner_step(step, cmd, SHORT)?;
        if !out.ok {
            return Err(HostError::Failed(format!("{step}: {}", failure(&out))));
        }
        Ok(OwnerMarker::parse(out.stdout.trim()))
    }

    /// The remote owner marker bound to this executor, when recorded and set.
    pub fn owner(&self) -> Option<OwnerMarker> {
        self.recorded
            .as_ref()
            .and_then(|r| *r.owner.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// While `over`, each remote command is over its time limit, one that runs too (tests).
    #[doc(hidden)]
    pub fn expire_commands(&self, over: bool) {
        self.expired.store(over, Ordering::SeqCst);
    }

    pub(crate) fn with_checks(mut self, checks: &str) -> Self {
        self.checks = Some(checks.into());
        self
    }

    pub fn with_waits(mut self, waits: crate::waits::Live) -> Self {
        self.waits = waits;
        self
    }

    fn grace_secs(&self) -> u64 {
        self.waits.get().remote_grace.as_secs()
    }

    pub fn with_cap(mut self, cap: &str) -> Self {
        self.cap = cap.into();
        self
    }

    /// The SSH connection supplied to the public constructor.
    pub fn conn(&self) -> &Arc<Conn> {
        match &self.target {
            Target::Ssh(conn) => conn,
            Target::Container { .. } => unreachable!("container constructor exposes only Executor"),
        }
    }

    pub fn container(digest: String, sdk: BTreeMap<String, String>) -> impl Executor {
        Self {
            platform: Platform::Linux,
            dialect: Dialect::Posix,
            work_dir: "/work/builder".into(),
            sdk,
            target: Target::Container { digest },
            kick: Arc::new(tokio::sync::Notify::new()),
            orphans: Mutex::new(Vec::new()),
            journal: Default::default(),
            settling_orphans: Mutex::new(()),
            expired: Default::default(),
            recorded: None,
            waits: Default::default(),
            cap: "cap".into(),
            checks: None,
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

    /// Recipe limits refer to the execution host, even on a proxy lane.
    pub(crate) fn processors(&self) -> Result<usize, HostError> {
        let script = match self.dialect {
            Dialect::Posix => "nproc",
            Dialect::PowerShell => "[Environment]::ProcessorCount",
        };
        let out = self.exec(script, SHORT)?;
        out.stdout
            .trim()
            .parse()
            .ok()
            .filter(|&n| out.ok && n > 0)
            .ok_or_else(|| HostError::Failed("cannot read remote processor count".into()))
    }

    /// Run `script` on the remote (read-only or unrecorded).
    fn exec(&self, script: &str, timeout: Duration) -> Result<Out, HostError> {
        let cmdline = self.dialect.command(script).map_err(HostError::Failed)?;
        self.exec_line(&cmdline, timeout)
    }

    fn exec_line(&self, cmdline: &str, timeout: Duration) -> Result<Out, HostError> {
        self.exec_raw(cmdline, None, timeout, None, Until::default())
    }

    fn exec_guarded(
        &self,
        cmd: &RemoteCmd,
        timeout: Duration,
        until: Until<'_>,
    ) -> Result<Out, HostError> {
        let stdin = cmd.stdin.as_deref();
        self.check_guarded(self.exec_raw(&cmd.cmdline, stdin, timeout, None, until)?)
    }

    fn check_guarded_status(&self, code: Option<i32>, stderr: &str) -> Result<(), HostError> {
        if let Some(why) = remote_owner::parse_fenced(code, stderr) {
            if let Ok((rec, owner)) = self.require_owner()
                && remote_owner::superseded(owner, code, stderr)
            {
                rec.superseded.store(true, Ordering::SeqCst);
            }
            return Err(HostError::Failed(format!("remote ownership lost: {why}")));
        }
        if let Some(why) = remote_owner::parse_owner_exists(code, stderr) {
            return Err(HostError::Failed(format!(
                "remote owner marker conflict: {why}"
            )));
        }
        Ok(())
    }

    fn check_guarded(&self, out: Out) -> Result<Out, HostError> {
        self.check_guarded_status(out.code, &out.stderr)?;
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
            .and_then(|cmd| self.exec_guarded(&cmd, timeout, Until::default()));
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
        self.exec_recorded_bytes(what, roots, script, timeout)
            .map(Out::from)
    }

    fn exec_recorded_bytes(
        &self,
        what: &str,
        roots: &[String],
        script: &str,
        timeout: Duration,
    ) -> Result<RawOut, HostError> {
        let stop = &super::build_stop().stop;
        self.exec_until_bytes(what, roots, None, (script, None), timeout, stop)
    }

    /// [`Ssh::exec_recorded`] of a POSIX script that reads `input`. A command line takes at
    /// most [`MAX_COMMAND`] bytes.
    fn exec_fed(
        &self,
        what: &str,
        roots: &[String],
        (script, input): (&str, &str),
        timeout: Duration,
    ) -> Result<Out, HostError> {
        if self.dialect != Dialect::Posix {
            return Err(HostError::Failed(
                "this remote command needs a POSIX shell".into(),
            ));
        }
        let stop = &super::build_stop().stop;
        let script = (script, Some(input.as_bytes()));
        self.exec_until(what, roots, None, script, timeout, stop)
    }

    /// [`Self::exec_recorded`], which a cancel ends. The remote command may still run then:
    /// [`Executor::settle`] ends it. It may write in the shared clone `clone` too.
    fn exec_until(
        &self,
        what: &str,
        roots: &[String],
        clone: Option<&str>,
        (script, input): (&str, Option<&[u8]>),
        timeout: Duration,
        cancel: &Cancel,
    ) -> Result<Out, HostError> {
        self.exec_until_bytes(what, roots, clone, (script, input), timeout, cancel)
            .map(Out::from)
    }

    fn exec_until_bytes(
        &self,
        what: &str,
        roots: &[String],
        clone: Option<&str>,
        (script, input): (&str, Option<&[u8]>),
        timeout: Duration,
        cancel: &Cancel,
    ) -> Result<RawOut, HostError> {
        if self.recorded.is_none() {
            let cmdline = self.dialect.command(script).map_err(HostError::Failed)?;
            return self.exec_raw_bytes(&cmdline, input, timeout, None, Until::default());
        }
        let until = Until::stop(cancel);
        self.fence_windows_starts(None, until)?;
        let (_, owner) = self.require_owner()?;
        let helper = self.helper(until)?;
        let nonce = super::launch::new_nonce()
            .map_err(|e| HostError::Failed(format!("generating remote record nonce: {e}")))?;
        let written: Vec<_> = roots.iter().cloned().chain(clone.map(Into::into)).collect();
        let cmd = remote_owner::recorded_command(
            self.dialect,
            &self.work_dir,
            owner,
            helper.as_deref(),
            &nonce,
            what,
            &written,
            script,
            self.grace_secs(),
        )
        .map_err(HostError::Failed)?;
        let roots = (what != "tree").then(|| roots.to_vec());
        let mut tracked = self.track(owner, &nonce, roots, clone, None);
        if let Some(orphan) = &tracked.orphan {
            match self.journal.begin(orphan) {
                Ok(entry) => tracked.entry = entry,
                Err(e) => {
                    tracked.ended();
                    let why = format!("noting a remote command: {e}");
                    return Err(HostError::Failed(why));
                }
            }
        }
        let out = self.exec_raw_bytes(
            &cmd.cmdline,
            // PowerShell reads its script there, and `input` is for a POSIX one.
            cmd.stdin.as_deref().or(input),
            timeout,
            Some((owner, &nonce)),
            until,
        )?;
        tracked.answered(out.code);
        self.check_guarded_status(out.code, &out.stderr)?;
        Ok(out)
    }

    /// Track a recorded command from its start. A PowerShell start has its own list,
    /// [`RemoteOwnership::cancelled_starts`].
    fn track(
        &self,
        owner: OwnerMarker,
        nonce: &str,
        roots: Option<Vec<String>>,
        clone: Option<&str>,
        runner_tmp: Option<&str>,
    ) -> Tracked<'_> {
        Tracked {
            orphans: &self.orphans,
            entry: None,
            orphan: (self.dialect == Dialect::Posix).then(|| Orphan::Recorded {
                owner,
                nonce: nonce.into(),
                roots,
                clone: clone.map(Into::into),
                runner_tmp: runner_tmp.map(Into::into),
            }),
        }
    }

    /// The staged remote helper of a recorded POSIX lane, staged or checked once per
    /// connection (a reconnect checks it again); `None` for PowerShell and unrecorded
    /// executors, which need none.
    fn helper(&self, until: Until<'_>) -> Result<Option<String>, HostError> {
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
        let path = self.stage_helper(until)?;
        *rec.helper.lock().unwrap_or_else(|e| e.into_inner()) = Some((g, path.clone()));
        Ok(Some(path))
    }

    /// [`Self::helper`] as a startup step, logged with its time.
    fn startup_helper(&self) -> Result<Option<String>, HostError> {
        let step = "staging the remote helper";
        let started = Instant::now();
        let result = self.helper(Until::default());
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
    fn stage_helper(&self, until: Until<'_>) -> Result<String, HostError> {
        let d = self.dialect;
        let out = self.exec_raw("uname -s; uname -m", None, SHORT, None, until)?;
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
            let probe = format!("{} {HELPER_ARG} probe", d.quote(&path));
            let out = self.exec_raw(&probe, None, SHORT, None, until)?;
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
        let out = self.exec_raw(&cmdline, Some(&bytes), HELPER_STAGE_TIMEOUT, None, until)?;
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
        let out = self.exec_guarded(&cmd, SHORT, Until::default())?;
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

    /// Guarded kill of our own recorded command identified by `nonce`. `Ok` is proof that
    /// it does not run: its container is empty, it has no record and can no longer start,
    /// or a higher owner fenced it, and its record is gone ([`Self::former_ended`]).
    fn kill_recorded_nonce(
        &self,
        owner: OwnerMarker,
        nonce: &str,
        runner_tmp: Option<&str>,
    ) -> Result<(), HostError> {
        if self
            .recorded
            .as_ref()
            .is_some_and(|rec| rec.superseded.load(Ordering::SeqCst))
        {
            return self.former_ended(owner, nonce, runner_tmp);
        }
        let helper = self.helper(Until::default())?;
        let cmd = remote_owner::guarded_kill_own_record(
            self.dialect,
            &self.work_dir,
            owner,
            helper.as_deref(),
            nonce,
            self.grace_secs(),
            runner_tmp,
        )
        .map_err(HostError::Failed)?;
        let out = self.exec_raw(
            &cmd.cmdline,
            cmd.stdin.as_deref(),
            SHORT,
            None,
            Until::default(),
        )?;
        if remote_owner::superseded(owner, out.code, &out.stderr) {
            if let Some(rec) = &self.recorded
                && self.owner() == Some(owner)
            {
                rec.superseded.store(true, Ordering::SeqCst);
            }
            return self.former_ended(owner, nonce, runner_tmp);
        }
        let says = |key| remote_owner::parse_kv_usize(&out.stdout, key);
        if out.ok && (says("missing") == Some(1) || says("empty") == Some(1)) {
            return Ok(());
        }
        Err(HostError::Failed(match says("left").filter(|_| out.ok) {
            Some(left) => format!("remote command {nonce} still has {left} processes"),
            None => format!("killing recorded remote command {nonce}: {}", failure(&out)),
        }))
    }

    /// Fence each start that may still come, `start` included. One that is not proven gone,
    /// also because `until` ended this, stays for the next command or [`Executor::settle`].
    fn fence_windows_starts(
        &self,
        start: Option<(OwnerMarker, &str)>,
        until: Until<'_>,
    ) -> Result<(), HostError> {
        if self.dialect != Dialect::PowerShell {
            return Ok(());
        }
        let Some(rec) = &self.recorded else {
            return Ok(());
        };
        let starts = &rec.cancelled_starts;
        if let Some((owner, nonce)) = start {
            starts.lock().pending.push((owner, nonce.into()));
        }
        let _turn = starts.turn(until)?;
        loop {
            let last = starts.lock().pending.last().cloned();
            let Some((owner, nonce)) = last else {
                return Ok(());
            };
            let cmd = remote_owner::cancel_windows_start(
                &self.work_dir,
                owner,
                &nonce,
                self.grace_secs(),
            )
            .map_err(HostError::Failed)?;
            let out = self.exec_guarded(&cmd, SHORT, until)?;
            if !out.ok
                || (remote_owner::parse_kv_usize(&out.stdout, "missing") != Some(1)
                    && remote_owner::parse_kv_usize(&out.stdout, "empty") != Some(1))
            {
                return Err(HostError::Failed(format!(
                    "could not fence Windows PowerShell start {nonce}: {}",
                    failure(&out)
                )));
            }
            let mut state = starts.lock();
            state.pending.retain(|(o, n)| (o, n) != (&owner, &nonce));
        }
    }

    fn fence_windows_failure(
        &self,
        start: Option<(OwnerMarker, &str)>,
        why: String,
        until: Until<'_>,
    ) -> String {
        if let Some(start) = start
            && let Err(e) = self.fence_windows_starts(Some(start), until)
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
        until: Until<'_>,
    ) -> Result<Out, HostError> {
        self.exec_raw_bytes(cmdline, stdin, timeout, start, until)
            .map(Out::from)
    }

    fn exec_raw_bytes(
        &self,
        cmdline: &str,
        stdin: Option<&[u8]>,
        timeout: Duration,
        start: Option<(OwnerMarker, &str)>,
        until: Until<'_>,
    ) -> Result<RawOut, HostError> {
        until.check()?;
        let timeout = until.left(timeout);
        let ended = || until.check().is_err() || self.expired.load(Ordering::SeqCst);
        let Target::Ssh(conn) = &self.target else {
            let mut cmd = self.command(false);
            cmd.arg(cmdline);
            let Captured {
                status, out, err, ..
            } = run_with_timeout(cmd, stdin, timeout, 4 << 20, false, ended)
                .map_err(|e| HostError::Failed(format!("starting container command: {e}")))?;
            let code =
                status.ok_or_else(|| HostError::Failed("container command timed out".into()))?;
            // A workspace's Git config, hooks and helpers can write arbitrary
            // diagnostics. Preserve the stderr indicator used for path filters.
            return Ok(RawOut {
                ok: code == 0,
                code: Some(code),
                stdout: out,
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
            .run(cmdline, stdin, timeout, ended)
            .map_err(|e| HostError::Failed(format!("running ssh: {e}")))?;
        // Once `until` has ended the command, the fence below only notes the start.
        let over = status.is_none().then(|| until.check().err()).flatten();
        if startup_missing && over.is_none() {
            return Err(HostError::Failed(self.fence_windows_failure(
                start,
                bootstrap_failure(status),
                until,
            )));
        }
        if stdin.is_some()
            && self.dialect == Dialect::PowerShell
            && matches!(status, None | Some(SSH_FAILED))
            && let Some(start) = start
        {
            self.fence_windows_starts(Some(start), until)?;
        }
        if let Some(e) = over {
            return Err(e);
        }
        let lost = match status {
            // A command that never ended: the connection, unless the remote answers.
            None => (!conn.answers_until(until)).then(|| format!("no answer within {timeout:?}")),
            Some(SSH_FAILED) => conn.lost_until(g, until).then(|| last_line(&err)),
            Some(_) => None,
        };
        if let Some(why) = lost {
            // Not where `until` ended the question.
            until.check()?;
            conn.mark_down(why.clone());
            self.kick.notify_one();
            return Err(HostError::Unreachable(why));
        }
        match status {
            None => Err(HostError::Failed(format!(
                "a remote command took longer than {timeout:?}"
            ))),
            Some(code) => Ok(RawOut {
                ok: code == 0,
                code: Some(code),
                stdout: out,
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

    fn transfer_stopped(&self) -> impl Fn() -> bool + '_ {
        let stop = super::build_stop().stop;
        move || self.expired.load(Ordering::SeqCst) || stop.is_cancelled()
    }

    fn copy_file(&self, conn: &Conn, local: &Path, remote: &str) -> Result<(), HostError> {
        let stopped = self.transfer_stopped();
        if stopped() {
            return Err(HostError::Failed("ended".into()));
        }
        // Closing scp doesn't prove the remote SFTP writer has exited.
        // Give it a private, never reused path outside every checkout.
        // Only a successful transfer may start the recorded installation.
        let nonce = super::launch::new_nonce().map_err(|e| HostError::Failed(e.to_string()))?;
        let stage = format!("{}/upload-{nonce}", self.work_dir);
        let generation = conn.generation();
        let mut cmd = Command::new(conn.program.with_file_name("scp"));
        cmd.arg("-s")
            .arg("-B")
            .args(conn.opts())
            .arg("-S")
            .arg(&conn.program)
            .arg("--")
            .arg(local)
            .arg(format!("{}:{stage}", conn.alias()));
        let Captured { status, err, .. } =
            run_with_timeout(cmd, None, GIT_TIMEOUT, 64 << 10, false, &stopped)
                .map_err(|e| HostError::Failed(format!("transferring artifact: {e}")))?;
        // An expired build must not block on a fresh connection probe.
        if stopped() {
            return Err(HostError::Failed("ended".into()));
        }
        if status == Some(0) {
            let (from, to) = (self.dialect.quote(&stage), self.dialect.quote(remote));
            let install = match self.dialect {
                Dialect::Posix => format!("mv -f -- {from} {to}"),
                Dialect::PowerShell => format!(
                    "Move-Item -LiteralPath {from} -Destination {to} -Force -ErrorAction Stop"
                ),
            };
            let out = self.exec_recorded("upload", &[remote.into()], &install, GIT_TIMEOUT)?;
            return if out.ok {
                Ok(())
            } else {
                Err(HostError::Failed(format!(
                    "installing artifact: {}",
                    failure(&out)
                )))
            };
        }
        let why = match status {
            Some(code) => {
                let detail = crate::redact::single_line(&last_line(&err), 220);
                format!("transferring artifact (exit {code}): {detail}")
            }
            None => format!("transferring artifact took longer than {GIT_TIMEOUT:?}"),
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

    /// End the orphans that `pick` takes. `Ok` is proof that they have ended.
    fn settle_those(&self, pick: impl Fn(&Orphan) -> bool) -> Result<(), HostError> {
        self.fence_windows_starts(None, Until::default())?;
        let _settling = self
            .settling_orphans
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut unproven = None;
        // They stay listed while they are killed: a second caller must not read an
        // empty list. A command still running here is not among them.
        let mut orphans = self.orphans().clone();
        // A lost one is listed here before its file is let go, so none is missed.
        for lost in self.lost()? {
            if !orphans.contains(&lost) {
                orphans.push(lost);
            }
        }
        orphans.retain(pick);
        // Settle running commands before removing scratch directories they may still write.
        let (scratches, writers): (Vec<_>, Vec<_>) = orphans
            .into_iter()
            .partition(|o| matches!(o, Orphan::StepScratch(_)));
        for orphan in writers {
            match self.kill_orphan(&orphan) {
                Ok(()) => {
                    self.orphans().retain(|o| *o != orphan);
                    if let Orphan::Recorded { owner, nonce, .. } = &orphan
                        && let Err(error) = self.journal.forget(*owner, nonce)
                    {
                        tracing::warn!(%nonce, %error, "an ended command stays noted as lost");
                    }
                }
                Err(e) => {
                    unproven.get_or_insert(e);
                }
            }
        }
        for orphan in scratches {
            let Orphan::StepScratch(path) = &orphan else {
                unreachable!()
            };
            let busy =
                self.orphans().iter().any(|o| {
                    !matches!(o, Orphan::StepScratch(_)) && o.touches(Some(path.as_str()))
                }) || self.lost()?.iter().any(|o| o.touches(Some(path.as_str())));
            if busy {
                unproven.get_or_insert_with(|| {
                    HostError::Failed(format!("scratch {path} still has unsettled writers"))
                });
                continue;
            }
            match self.kill_orphan(&orphan) {
                Ok(()) => {
                    self.orphans().retain(|o| *o != orphan);
                }
                Err(e) => {
                    unproven.get_or_insert(e);
                }
            }
        }
        unproven.map_or(Ok(()), Err)
    }

    fn orphans(&self) -> std::sync::MutexGuard<'_, Vec<Orphan>> {
        self.orphans.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The lost commands of every process that uses this proxy root.
    fn lost(&self) -> Result<Vec<Orphan>, HostError> {
        let lost = self.journal.lost();
        lost.map_err(|e| HostError::Failed(format!("reading the lost remote commands: {e}")))
    }

    /// Whether a command of a former owner has ended. Once a higher marker is there it can
    /// no longer start, and its record goes only when its session is proven empty: by its
    /// own wrapper, its owner's kill or the takeover. A takeover still at work proves
    /// nothing.
    fn former_ended(
        &self,
        owner: OwnerMarker,
        nonce: &str,
        runner_tmp: Option<&str>,
    ) -> Result<(), HostError> {
        let script = remote_owner::former_record(&self.work_dir, owner, nonce, runner_tmp);
        let out = self.exec(&script, SHORT)?;
        let highest = out.stdout.trim().strip_prefix("gone ");
        if out.ok && highest.and_then(OwnerMarker::parse) > Some(owner) {
            return Ok(());
        }
        Err(HostError::Failed(format!(
            "the remote's next owner has not ended command {nonce} yet"
        )))
    }

    fn kill_orphan(&self, orphan: &Orphan) -> Result<(), HostError> {
        self.reachable()?;
        match orphan {
            Orphan::Pid {
                pid,
                runner_tmp,
                recipe_end,
            } => {
                // The stderr reader can report completion while this orphan is queued.
                if recipe_end.get().is_none() {
                    self.exec_line(&self.dialect.kill_tree(*pid), SHORT)?;
                }
                // Retire the PID before doing anything that may fail and be retried.
                let scratch = Orphan::StepScratch(runner_tmp.clone());
                {
                    let mut orphans = self.orphans();
                    orphans.retain(|queued| queued != orphan);
                    orphans.push(scratch.clone());
                }
                self.remove_until(runner_tmp, &Cancel::default())?;
                self.orphans().retain(|queued| *queued != scratch);
                Ok(())
            }
            Orphan::StepScratch(path) => self.remove_until(path, &Cancel::default()),
            Orphan::Recorded {
                owner,
                nonce,
                runner_tmp,
                ..
            } => {
                let runner_tmp = runner_tmp.as_deref();
                match self.owner() {
                    Some(mine) if mine > *owner => self.former_ended(*owner, nonce, runner_tmp),
                    _ => self.kill_recorded_nonce(*owner, nonce, runner_tmp),
                }
            }
        }
    }

    fn end_unrecorded_step(
        &self,
        pid: u32,
        runner_tmp: &str,
        recipe_end: &Arc<OnceLock<(Instant, i32)>>,
    ) {
        let _settling = self
            .settling_orphans
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let orphan = Orphan::Pid {
            pid,
            runner_tmp: runner_tmp.into(),
            recipe_end: recipe_end.clone(),
        };
        self.orphans().push(orphan.clone());
        if let Err(error) = self.kill_orphan(&orphan) {
            tracing::warn!(?error, "remote step cleanup is pending");
        }
    }

    /// Stream remote file `from` into local `to`, at most `budget` bytes: a file that
    /// grows past it is cut off and dropped. Returns the bytes written.
    /// The reader runs on a thread of its own, so `timeout` and `cancel` end a transfer
    /// that stalls: the session is killed and reaped, and the reader sees its pipe close.
    fn fetch(
        &self,
        from: &str,
        to: &Path,
        budget: u64,
        timeout: Duration,
        cancel: &Cancel,
    ) -> Result<u64, Unfetched> {
        let here = |e: std::io::Error| Unfetched::Host(e.to_string());
        let cmdline = self.dialect.command(&self.dialect.cat(from));
        let cmdline = cmdline.map_err(Unfetched::Host)?;
        let mut c = self.command(false);
        c.arg(&cmdline)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut file = std::fs::File::create(to).map_err(here)?;
        let mut child = c.spawn().map_err(here)?;
        let mut out = child.stdout.take().expect("its output is piped");
        let (tx, rx) = std::sync::mpsc::channel::<Result<u64, Unfetched>>();
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 64 << 10];
            let mut n = 0u64;
            let res = loop {
                match out.read(&mut buf) {
                    Ok(0) => break Ok(n),
                    Ok(k) => {
                        n += k as u64;
                        if n > budget {
                            break Err(Unfetched::Grew);
                        }
                        if let Err(e) = file.write_all(&buf[..k]) {
                            break Err(here(e));
                        }
                    }
                    Err(e) => break Err(here(e)),
                }
            };
            let _ = tx.send(res);
        });
        let deadline = Instant::now() + timeout;
        let read = loop {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(r) => break r,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    break Err(Unfetched::Host("its reader ended".into()));
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            }
            if cancel.is_cancelled() || Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                // The session's pipe is closed now and the reader ends with it; it is not
                // waited for long, in case something else still holds the pipe.
                let _ = rx.recv_timeout(Duration::from_secs(1));
                return Err(Unfetched::Host(format!("not copied within {timeout:?}")));
            }
        };
        if read.is_err() {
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
        let n = read?;
        match status {
            Some(status) if status.success() => Ok(n),
            Some(status) if status.code() == Some(UNREADABLE) => Err(Unfetched::Unreadable),
            Some(status) => Err(Unfetched::Host(format!("the remote copy ended: {status}"))),
            None => Err(Unfetched::Host("the remote copy did not end".into())),
        }
    }

    /// Git in `cwd` for as long as a fetch of main may take. It may write in `clone` too.
    fn fetch_until(
        &self,
        cwd: &str,
        args: &[&str],
        clone: Option<&str>,
        cancel: &Cancel,
    ) -> Result<Out, HostError> {
        let script = self.dialect.git(cwd, args);
        let limit = self.waits.get().fetch_main;
        let out = self.exec_until(
            "git",
            &[cwd.to_owned()],
            clone,
            (&script, None),
            limit,
            cancel,
        );
        if cancel.is_cancelled() {
            // The caller can hold the lock of the fetch until this returns.
            self.settle(Some(cwd))?;
        }
        out
    }

    fn is_absolute(&self, p: &str) -> bool {
        p.starts_with('/') || p.starts_with('\\') || p.as_bytes().get(1) == Some(&b':')
    }

    fn cargo_cache_dir(&self) -> String {
        format!("{}/cargo-cache/{}", self.work_dir, self.platform)
    }
}

impl Ssh {
    fn exists(&self, path: &str) -> Result<bool, HostError> {
        Ok(self.exec(&self.dialect.exists(path), SHORT)?.ok)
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
    pub(crate) fn remove(&self, path: &str) -> Result<(), HostError> {
        self.remove_until(path, &super::build_stop().stop)
    }

    fn remove_until(&self, path: &str, cancel: &Cancel) -> Result<(), HostError> {
        let o = self.exec_until(
            "remove",
            &[path.to_string()],
            None,
            (&self.dialect.remove(path), None),
            FILE_TREE_TIMEOUT,
            cancel,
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

    /// Remove a temporary remote directory independently of the current build's stop,
    /// retaining it for settlement if any writer in `dir` is still running or removal fails.
    pub(super) fn clean_scratch(&self, dir: &str, unreachable: bool) {
        let scratch = Orphan::StepScratch(dir.to_owned());
        {
            let mut orphans = self.orphans();
            if !orphans.contains(&scratch) {
                orphans.push(scratch);
            }
        }
        if !unreachable && let Err(error) = self.settle(Some(dir)) {
            tracing::warn!(%dir, ?error, "remote scratch cleanup is pending");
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

/// The result of a step whose setup failed: none of its command has run.
fn not_set_up(e: HostError, until: Until<'_>) -> StepRun {
    let mut r = StepRun::default();
    match e {
        HostError::Unreachable(_) => r.unreachable = true,
        HostError::Failed(_) if until.stopped() => r.stopped = true,
        HostError::Failed(_) if until.expired() => r.limit = Some("time"),
        HostError::Failed(why) => r.error = Some(why),
    }
    r
}

/// Start the command of a step, once its setup is done. The time is looked at under the
/// locks of the launch, since the wait for them is setup too, and `start` gets what is left
/// of `most`. `Err`: the result of a step that did not start.
fn launch_in_time<T, F: Fn() + Send + 'static>(
    cancel: &Cancel,
    until: Until<'_>,
    most: Duration,
    start: impl FnOnce(Duration) -> Result<(T, F), Box<StepRun>>,
) -> Result<(T, super::Hook), Box<StepRun>> {
    let launched = cancel.launch(|| {
        // Not `check`, which looks at the cancel: this launch holds its lock.
        if until.expired() {
            return Err(Box::new(StepRun {
                limit: Some("time"),
                ..Default::default()
            }));
        }
        start(until.left(most))
    })?;
    launched.ok_or_else(|| {
        Box::new(StepRun {
            stopped: true,
            ..Default::default()
        })
    })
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
        let roots = [cwd.to_owned()];
        self.exec_recorded("git", &roots, &self.dialect.git(cwd, args), GIT_TIMEOUT)
    }

    fn git_bytes(&self, cwd: &str, args: &[&str]) -> Result<RawOut, HostError> {
        let roots = [cwd.to_owned()];
        self.exec_recorded_bytes("git", &roots, &self.dialect.git(cwd, args), GIT_TIMEOUT)
    }

    fn git_input(
        &self,
        cwd: &str,
        args: &[&str],
        lines: super::Lines<'_>,
    ) -> Result<Out, HostError> {
        let script = lines.shell(&self.dialect.git(cwd, args));
        let text = format!("{}\n", lines.text().trim_end_matches('\n'));
        self.exec_fed("git", &[cwd.to_owned()], (&script, &text), GIT_TIMEOUT)
    }

    fn git_until(&self, cwd: &str, args: &[&str], cancel: &Cancel) -> Result<Out, HostError> {
        self.fetch_until(cwd, args, None, cancel)
    }

    fn fetch_main(&self, src: &str, _repo: &str, cancel: &Cancel) -> Result<(), HostError> {
        let find = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
        let found = self.git(src, &find)?;
        let clone = found.stdout.trim_end();
        if !found.ok || clone.is_empty() {
            return Err(HostError::Failed("cannot find the shared clone".into()));
        }
        // A lost fetch in another worktree, or of a `build shell`, writes the same refs, and
        // its caller has given the lock of the fetch back.
        self.settle(Some(clone))?;
        let fetched = self.fetch_until(src, super::FETCH_MAIN, Some(clone), cancel)?;
        if fetched.ok {
            Ok(())
        } else {
            Err(HostError::Failed("cannot fetch origin/main".into()))
        }
    }

    fn prepare(&self, _: &Checkout) -> Result<Workspace, Prep> {
        Err(Prep::NotRun("tree owns remote checkouts".into()))
    }

    fn stage_git(
        &self,
        ws: &Workspace,
        dep: &crate::recipe::GitDependency,
        url: &str,
    ) -> Result<String, HostError> {
        super::stage_git(self, |path| self.mkdirs(path), ws, dep, url)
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
                .args(
                    ["TMPDIR", "TMP", "TEMP"]
                        .map(|key| format!("{key}={}", step.scratch.as_deref().unwrap_or(&ws.tmp))),
                )
                .args(["/bin/sh", "-c", &step.script]);
            let cap = crate::cap::CapSpec::new(step.mem_bytes)
                .with_time(step.time)
                .with_address_limit(step.address_limit);
            let run = || -> std::io::Result<StepRun> {
                let mut launch = super::launch::Launcher::unrecorded().start("step", &[], &[])?;
                launch.step_temp(Path::new(&ws.tmp))?;
                Ok(launch.run(&cmd, cap, log, cancel))
            };
            return run().unwrap_or_else(|e| StepRun {
                error: Some(format!("starting the step: {e}")),
                ..Default::default()
            });
        };
        let started = Instant::now();
        let mut r = StepRun::default();
        if let Err(HostError::Unreachable(_)) = self.reachable() {
            r.unreachable = true;
            return r;
        }
        if self.dialect != Dialect::Posix {
            r.error = Some("remote cap needs a POSIX shell".into());
            return r;
        }
        // The step's own stop and time limit hold from here, also for the copy of the helper.
        let until = Until {
            deadline: started.checked_add(step.time),
            ..Until::stop(cancel)
        };
        if let Err(e) = self.fence_windows_starts(None, until) {
            return not_set_up(e, until);
        }
        let nonce = match super::launch::new_nonce() {
            Ok(n) => n,
            Err(e) => {
                r.error = Some(format!("generating remote record nonce: {e}"));
                return r;
            }
        };
        let (mut helper, mut step_roots) = (None, Vec::new());
        let recorded = if self.recorded.is_some() {
            let owner = match self.require_owner() {
                Ok((_, owner)) => owner,
                Err(HostError::Failed(e)) | Err(HostError::Unreachable(e)) => {
                    r.error = Some(e);
                    return r;
                }
            };
            helper = match self.helper(until) {
                Ok(h) => h,
                Err(e) => return not_set_up(e, until),
            };
            step_roots = match &ws.job {
                Some(job) => vec![job.clone()],
                None => [&ws.src, &ws.build, &ws.tmp]
                    .into_iter()
                    .filter(|p| !p.is_empty())
                    .map(|p| (*p).to_string())
                    .collect(),
            };
            Some((owner, nonce.as_str()))
        } else {
            None
        };
        let file = match std::fs::File::create(log) {
            Ok(f) => Arc::new(Mutex::new(f)),
            Err(e) => {
                r.error = Some(format!("{}: {e}", log.display()));
                return r;
            }
        };
        let generation = conn.generation();
        let stop = Arc::new(AtomicBool::new(false));
        let s2 = stop.clone();
        let failed = |why: String| {
            Box::new(StepRun {
                error: Some(why),
                ..Default::default()
            })
        };
        let runner_tmp = format!("{}/{}", ws.tmp, super::record::runner_name(&nonce));
        step_roots.push(runner_tmp.clone());
        let mut tracked = recorded.as_ref().map(|(owner, nonce)| {
            self.track(
                *owner,
                nonce,
                Some(step_roots.clone()),
                None,
                Some(&runner_tmp),
            )
        });
        let launched = launch_in_time(cancel, until, step.time, |time| {
            let payload = self.capped_step(ws, step, time);
            let (cmdline, stdin_bytes) = match &recorded {
                Some((owner, nonce)) => remote_owner::recorded_command(
                    self.dialect,
                    &self.work_dir,
                    *owner,
                    helper.as_deref(),
                    nonce,
                    "step",
                    &step_roots,
                    &payload,
                    self.grace_secs(),
                )
                .map(|cmd| (cmd.cmdline, cmd.stdin)),
                None => {
                    let gate = "echo \"hgl-ai-pid $$\" || exit 1\n\
                                IFS= read -r permit && [ \"$permit\" = go ] || exit 1\n";
                    // Apply the existing limit to the step, excluding the scratch wrapper.
                    self.dialect
                        .command(&format!("echo \"hgl-ai-pid $$\"\n{payload}"))
                        .map(|_| {
                            let setup = remote_owner::step_runner_setup(&runner_tmp);
                            let payload = self.dialect.quote(&payload);
                            let cleanup = self.dialect.remove(&runner_tmp);
                            let ended = remote_owner::report_step_end(&nonce);
                            let cleaned = remote_owner::report_step_cleaned(&nonce);
                            let wrapper = format!(
                                "{gate}({setup}/bin/sh -c {payload})\nrc=$?\n{ended}\
                                 if ({cleanup}) >/dev/null 2>&1; then\n{cleaned}fi\nexit \"$rc\""
                            );
                            (format!("sh -c {}", self.dialect.quote(&wrapper)), None)
                        })
                }
            }
            .map_err(failed)?;
            let ack = (self.dialect == Dialect::PowerShell && stdin_bytes.is_some())
                .then(|| Arc::new(OnceLock::new()));
            let mut c = if ack.is_some() {
                conn.powershell_stdin_command()
            } else {
                self.command(false)
            };
            c.arg(&cmdline)
                .stdin(if stdin_bytes.is_some() || recorded.is_none() {
                    Stdio::piped()
                } else {
                    Stdio::null()
                })
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            if let Some(tracked) = &mut tracked
                && let Some(orphan) = &tracked.orphan
            {
                tracked.entry = self
                    .journal
                    .begin(orphan)
                    .map_err(|e| failed(format!("noting a remote step: {e}")))?;
            }
            let child = c.spawn().map_err(|e| failed(format!("running ssh: {e}")))?;
            let stop = move || s2.store(true, Ordering::SeqCst);
            Ok(((child, stdin_bytes, ack), stop))
        });
        let ((mut child, stdin_bytes, ack), _hook) = match launched {
            Ok(launched) => launched,
            Err(run) => {
                if let Some(tracked) = &mut tracked {
                    tracked.ended();
                }
                return *run;
            }
        };
        let transport_started = Instant::now();
        let mut gate = if recorded.is_none() {
            child.stdin.take()
        } else {
            None
        };
        if let (Some(data), Some(mut w)) = (stdin_bytes, child.stdin.take()) {
            std::thread::spawn(move || {
                let _ = w.write_all(&data);
            });
        }
        let pid = Arc::new(OnceLock::new());
        let recipe_end = Arc::new(OnceLock::new());
        let ended_marker = remote_owner::step_end_prefix(&nonce);
        let cleaned_marker = remote_owner::step_cleaned_marker(&nonce);
        let stderr_tail = Arc::new(Mutex::new(Vec::<u8>::new()));
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        if let Some(out) = child.stdout.take() {
            let (file, pid, done) = (file.clone(), pid.clone(), done_tx.clone());
            let strip_pid = recorded.is_none();
            std::thread::spawn(move || {
                if strip_pid {
                    let mut rd = BufReader::new(out);
                    let mut first = Vec::new();
                    let remote_pid = if rd.read_until(b'\n', &mut first).is_ok() {
                        match first.strip_prefix(PID_MARK) {
                            Some(rest) if first.ends_with(b"\n") => String::from_utf8_lossy(rest)
                                .trim()
                                .parse::<u32>()
                                .ok()
                                .filter(|&n| n != 0),
                            _ => {
                                let _ = file.lock().map(|mut f| f.write_all(&first));
                                None
                            }
                        }
                    } else {
                        None
                    };
                    let _ = pid.set(remote_pid);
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
            let timing = recipe_end.clone();
            let marker = ended_marker.clone();
            std::thread::spawn(move || {
                copy_with_tail(err, &file, &tail, ack.as_deref(), &marker, &timing);
                let _ = done.send(());
            });
        }
        drop(done_tx);
        // Allow cap to deliver its own timeout and reap the command.
        let deadline = started + step.time + Duration::from_secs(10);
        let startup_deadline = started + PS_BOOTSTRAP_TIMEOUT.min(step.time);
        let mut startup_timed_out = false;
        let mut killing: Option<Instant> = None;
        let mut unrecorded_pid = None;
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
            // After cap reports its exit, only the wrapper's cleanup remains.
            if killing.is_none()
                && let Some((ended, _)) = recipe_end.get()
            {
                if now.saturating_duration_since(*ended) >= SHORT {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(50));
                continue;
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
            // Only the supervising thread can open the gate. If the PID is lost
            // or arrives after a stop, closing stdin prevents remote launch.
            if (killing.is_some() || stop.load(Ordering::SeqCst)) && gate.is_some() {
                drop(gate.take());
            }
            if let Some(remote_pid) = pid.get()
                && let Some(mut gate) = gate.take()
                && let Some(remote_pid) = remote_pid
            {
                // The SSH transport was already spawned, but the remote recipe starts here.
                match launch_in_time(cancel, until, step.time, |_| {
                    gate.write_all(b"go\n")
                        .map_err(|e| failed(format!("releasing the remote step: {e}")))?;
                    Ok((*remote_pid, || {}))
                }) {
                    Ok((pid, _permit)) => unrecorded_pid = Some(pid),
                    Err(run) => {
                        r.stopped = run.stopped;
                        r.limit = run.limit;
                        r.error = run.error;
                        killing = Some(Instant::now());
                    }
                }
            }
            if killing.is_some() && !remote_killed && recipe_end.get().is_none() {
                if let (Some((owner, nonce)), Some(tracked)) = (&recorded, &mut tracked) {
                    match self.kill_recorded_nonce(*owner, nonce, Some(&runner_tmp)) {
                        Ok(()) => tracked.ended(),
                        // It stays tracked: the checkout is not freed before it is gone.
                        Err(HostError::Failed(why) | HostError::Unreachable(why)) => {
                            tracing::warn!(nonce = %nonce, "guarded remote kill failed: {why}");
                        }
                    }
                    remote_killed = true;
                } else if let Some(pid) = unrecorded_pid {
                    self.end_unrecorded_step(pid, &runner_tmp, &recipe_end);
                    remote_killed = true;
                }
            }
            if let Some(k) = killing
                && now >= k + KILL_GRACE
            {
                let _ = child.kill();
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        drop(gate);
        let transport_end = Instant::now();
        r.ended = Some(chrono::Utc::now());
        // Ask at once whether the session dropped, before the remote can come back. A stop
        // ends the question: the step is stopped, its command stays tracked, and nothing
        // is known of the connection.
        let asked = Until::stop(cancel);
        let lost =
            killing.is_none() && status == Some(SSH_FAILED) && conn.lost_until(generation, asked);
        let stopped_asking = lost && asked.stopped();
        let dropped = lost && !stopped_asking;
        if dropped {
            conn.mark_down("the connection dropped during a step");
            self.kick.notify_one();
        }
        // The readers end with the session; a session that dropped may leave the remote
        // writing, so they get `waits.step_output`.
        let output_wait = self.waits.get().step_output;
        let wait_until = Instant::now() + output_wait;
        let output_open = (0..2).any(|_| {
            let left = wait_until.saturating_duration_since(Instant::now());
            done_rx.recv_timeout(left).is_err()
        });
        let tail = String::from_utf8_lossy(&stderr_tail.lock().unwrap_or_else(|e| e.into_inner()))
            .into_owned();
        let (tail, cleaned) = match tail.strip_suffix(&cleaned_marker) {
            Some(tail) => (tail, true),
            None => (tail.as_str(), false),
        };
        let tail = tail
            .rsplit_once(&ended_marker)
            .filter(|(_, code)| {
                code.strip_suffix('\n')
                    .is_some_and(|code| code.parse::<u8>().is_ok())
            })
            .map_or(tail, |(report, _)| report);
        let completion = recipe_end.get().copied();
        if remote_killed && unrecorded_pid.is_some() && completion.is_some() {
            let _settling = self
                .settling_orphans
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            // A kill that failed before the completion arrived may have queued a PID.
            self.orphans().retain_mut(|orphan| match orphan {
                Orphan::Pid {
                    runner_tmp: path, ..
                } if path == &runner_tmp => {
                    *orphan = Orphan::StepScratch(runner_tmp.clone());
                    !cleaned
                }
                Orphan::StepScratch(path) if path == &runner_tmp => !cleaned,
                _ => true,
            });
        }
        if !remote_killed {
            if let Some(tracked) = &mut tracked {
                if self.dialect == Dialect::PowerShell && killing.is_none() {
                    tracked.answered(status);
                } else if cleaned {
                    tracked.ended();
                }
            } else if !cleaned && let Some(pid) = unrecorded_pid {
                if completion.is_some()
                    || (killing.is_none() && status.is_some_and(|code| code < 128))
                {
                    self.orphans().push(Orphan::StepScratch(runner_tmp.clone()));
                } else {
                    self.end_unrecorded_step(pid, &runner_tmp, &recipe_end);
                }
            }
        }
        let cut_off = if output_open {
            format!(
                "; its output was still open after {}s (waits.step_output)",
                output_wait.as_secs()
            )
        } else {
            String::new()
        };
        // The deadline includes setup, but step timing begins at the payload's
        // acknowledgement when the transport provides one. Discard a late
        // acknowledgement that arrived while draining a timed-out session.
        r.launched = match ack.as_deref() {
            None => Some(transport_started),
            Some(_) if startup_timed_out => None,
            Some(ack) => ack.get().copied(),
        };
        r.wall = r.launched.map_or(Duration::ZERO, |at| {
            completion
                .map_or(transport_end, |(ended, _)| ended)
                .saturating_duration_since(at)
        });
        r.exit = Some(status.unwrap_or(128 + 9));
        let start = recorded.as_ref().map(|(owner, nonce)| (*owner, *nonce));
        let startup_missing = r.launched.is_none();
        let completed = completion.and_then(|(_, code)| {
            completed_remote_step(&r, step.mem_bytes, killing.is_some(), code, tail)
        });
        if let Some(completed) = completed {
            r = completed;
        } else if startup_missing {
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
                self.fence_windows_failure(start, why, Until::default())
            ));
        } else if killing.is_some() {
            r.exit = Some(if r.limit.is_some() { 124 } else { 143 });
        } else if lost && completion.is_none() {
            if stopped_asking {
                r.stopped = true;
                r.exit = Some(143);
            } else {
                r.unreachable = true;
            }
        } else if let Some(why) = remote_owner::parse_fenced(status, tail) {
            r.error = Some(format!("remote ownership lost: {why}"));
        } else if let Some(code) = completion.map(|(_, code)| code).or(status) {
            r.cap = Some(step.mem_bytes);
            if let Err(e) = super::launch::remote_reply(&mut r, code, tail.as_bytes()) {
                r.error = Some(format!("remote cap: {e}{cut_off}"));
                r.unreachable = true;
            }
        }
        if ack.is_some()
            && matches!(status, None | Some(SSH_FAILED))
            && !startup_missing
            && let Some(start) = start
            && let Err(HostError::Failed(e) | HostError::Unreachable(e)) =
                self.fence_windows_starts(Some(start), Until::default())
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
    ) -> super::Collected {
        let mut out = super::Collected::default();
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
            let dest = &target.place(dir);
            let listed = loop {
                let why = match self.exec(&self.dialect.list(dir, pat), SHORT) {
                    // Any other code is that of a directory that is not there.
                    Ok(o) if o.code != Some(SSH_FAILED) => break Ok(o),
                    Ok(o) => last_line(o.stderr.as_bytes()),
                    Err(HostError::Failed(why) | HostError::Unreachable(why)) => why,
                };
                if !target.again.again(cancel) {
                    break Err(why);
                }
            };
            if cancel.is_cancelled() {
                return out;
            }
            let o = match listed {
                Ok(o) => o,
                Err(why) => {
                    out.lose(pat, format!("could not be listed: {why}"));
                    continue;
                }
            };
            for line in o.stdout.lines().map(str::trim).filter(|l| !l.is_empty()) {
                if cancel.is_cancelled() {
                    return out;
                }
                // What the listing matched and does not offer as a file.
                let (irregular, line) = match line.strip_prefix("! ") {
                    Some(path) => (true, format!("0 - {path}")),
                    None => (false, line.to_owned()),
                };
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
                if name.contains(['\n', '\r']) || dest.to_string_lossy().contains(['\n', '\r']) {
                    out.leave(name, "has a line break in its name");
                    continue;
                }
                if irregular {
                    out.leave(name, super::NOT_REGULAR);
                    continue;
                }
                let source = format!("{dir}/{name}");
                let f = source.as_str();
                if !target.seen.insert((f.into(), format!("{size}:{version}"))) {
                    continue;
                }
                if let Some(why) = target.taken(Path::new(f), &dest.join(name)) {
                    out.leave(name, why);
                    continue;
                }
                if target.keeps(&dest.join(name)) {
                    continue;
                }
                let budget = match target.room(size) {
                    Ok(budget) => budget,
                    Err(why) => {
                        out.leave(name, why);
                        continue;
                    }
                };
                let name = f.rsplit(['/', '\\']).next().unwrap_or(f).to_string();
                if !matches!(
                    Path::new(&name).components().collect::<Vec<_>>().as_slice(),
                    [std::path::Component::Normal(_)]
                ) {
                    continue;
                }
                let to = dest.join(&name);
                let copy = || {
                    use std::os::unix::fs::PermissionsExt;
                    let here = |e: std::io::Error| Unfetched::Host(e.to_string());
                    let tmp = std::fs::create_dir_all(dest)
                        .and_then(|()| tempfile::NamedTempFile::new_in(dest))
                        .map_err(here)?;
                    let n = self.fetch(f, tmp.path(), budget, ARTIFACT_TIMEOUT, cancel)?;
                    if n != size {
                        return Ok(None);
                    }
                    let mode = if version.starts_with("x:") {
                        0o755
                    } else {
                        0o644
                    };
                    tmp.as_file()
                        .set_permissions(std::fs::Permissions::from_mode(mode))
                        .map_err(here)?;
                    tmp.persist(&to).map_err(|e| here(e.error))?;
                    Ok(Some(n))
                };
                let copied = loop {
                    match copy() {
                        Err(Unfetched::Host(_)) if target.again.again(cancel) => {}
                        copied => break copied,
                    }
                };
                match copied {
                    Ok(Some(n)) => {
                        target.again.copied();
                        target.spent.add(n, Path::new(f), &to);
                        out.files.push(to);
                    }
                    _ if cancel.is_cancelled() => return out,
                    Ok(None) => out.leave(&name, "changed while it was copied"),
                    Err(Unfetched::Grew) => {
                        out.leave(&name, "grew over the limit while it was copied");
                    }
                    Err(Unfetched::Unreadable) => out.leave(&name, "could not be opened"),
                    Err(Unfetched::Host(why)) => out.lose(&name, why),
                }
            }
        }
        out
    }

    fn cleanup(&self, ws: &Workspace) -> Result<(), HostError> {
        self.settle(ws.job.as_deref())?;
        if let Some(dir) = &ws.job {
            if ws.tmp.starts_with(&format!("{dir}/tmp/")) {
                self.remove(&ws.tmp)?;
            }
            if ws.build == format!("{dir}/build") {
                self.remove(&format!("{}/ccache", ws.build))?;
            } else if ws.build.starts_with(&format!("{dir}/build/")) {
                self.remove(&ws.build)?;
            }
        }
        Ok(())
    }

    fn settle(&self, dir: Option<&str>) -> Result<(), HostError> {
        self.settle_those(|orphan| orphan.touches(dir))
    }

    fn settle_outside(&self, others: &[String]) -> Result<(), HostError> {
        self.settle_those(|orphan| orphan.leaves(others))
    }

    fn settle_tree(&self) -> Result<(), HostError> {
        self.settle_those(|orphan| matches!(orphan, Orphan::Recorded { roots: None, .. }))
    }

    fn unsettled(&self) -> bool {
        !self.orphans().is_empty() || self.lost().map_or(true, |lost| !lost.is_empty())
    }

    fn set_owner(&self, locks: i128, generation: u64) -> Result<(), HostError> {
        let Some(rec) = &self.recorded else {
            return Ok(());
        };
        let marker = OwnerMarker::from_lease(locks, generation).map_err(HostError::Failed)?;
        *rec.owner.lock().unwrap_or_else(|e| e.into_inner()) = Some(marker);
        rec.superseded.store(false, Ordering::SeqCst);
        Ok(())
    }

    fn last_owner(&self) -> Result<Option<u128>, HostError> {
        if self.recorded.is_none() {
            return Ok(None);
        }
        self.reachable()?;
        Ok(self.highest_marker()?.map(|marker| marker.locks))
    }

    fn superseded(&self) -> bool {
        let rec = self.recorded.as_ref();
        rec.is_some_and(|rec| rec.superseded.load(Ordering::SeqCst))
    }

    fn adopt_owner(
        &self,
        locks: i128,
        generation: u64,
        _root_generation: u64,
    ) -> Result<(), HostError> {
        let Some(rec) = &self.recorded else {
            return Ok(());
        };
        self.reachable()?;
        let marker = OwnerMarker::from_lease(locks, generation).map_err(HostError::Failed)?;
        *rec.owner.lock().unwrap_or_else(|e| e.into_inner()) = Some(marker);
        rec.superseded.store(false, Ordering::SeqCst);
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

        // Drain every lower owner before releasing its trees.
        let mut total_records = 0usize;
        let mut total_killed = 0usize;
        let mut lower_dirs: BTreeSet<String> = BTreeSet::new();
        let mut drained = false;
        for _ in 0..64 {
            let list_cmd = remote_owner::list_records(self.dialect, &self.work_dir, owner);
            let list_out = run("listing remote records", list_cmd, SHORT)?;
            let mut work: Vec<(String, String)> = Vec::new();
            for line in listed_records(&list_out)? {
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
                    work.push((m.to_string(), file.to_string()));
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
                // A power loss can leave a record empty or cut off. Its name still has the
                // nonce, which names its Job Object or the processes that carry it.
                let torn = parsed.is_none();
                let runner_tmp = parsed
                    .as_ref()
                    .and_then(|record| {
                        remote_owner::step_runner_path(&record.what, stem, &record.roots)
                    })
                    .map(str::to_owned);
                let container = match parsed {
                    Some(record) => record.container,
                    None if !crate::container::valid_nonce(stem) => {
                        return Err(HostError::Failed(format!(
                            "cannot drain malformed remote record {rec_path}"
                        )));
                    }
                    None if self.dialect == Dialect::PowerShell => RemoteContainer::JobObject {
                        name: format!("{}{stem}", remote_owner::JOB_OBJECT_PREFIX),
                    },
                    None => RemoteContainer::Session {
                        sid: 0,
                        leader: None,
                    },
                };
                match container {
                    RemoteContainer::JobObject { name } if self.dialect == Dialect::PowerShell => {
                        let kill_cmd = remote_owner::guarded_kill_job_object(
                            &self.work_dir,
                            owner,
                            &name,
                            self.grace_secs(),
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
                            return Err(HostError::Failed(format!(
                                "the former remote job of {rec_path} did not empty"
                            )));
                        }
                    }
                    RemoteContainer::Session { sid, leader } if self.dialect == Dialect::Posix => {
                        let program = helper.as_deref().unwrap_or("");
                        let kill_cmd = if torn {
                            remote_owner::guarded_kill_nonce(&self.work_dir, owner, program, stem)
                        } else {
                            remote_owner::guarded_kill_session(
                                &self.work_dir,
                                owner,
                                program,
                                sid,
                                leader.as_deref(),
                                stem,
                                self.grace_secs(),
                            )
                        };
                        let kill_out = run("draining remote POSIX session", kill_cmd, SHORT)?;
                        if !kill_out.ok {
                            return Err(HostError::Failed(format!(
                                "draining the former remote session of {rec_path}: {}",
                                failure(&kill_out)
                            )));
                        }
                        match remote_owner::parse_kv_usize(&kill_out.stdout, "left") {
                            Some(0) => {}
                            left => {
                                return Err(HostError::Failed(format!(
                                    "the former remote session of {rec_path} did not empty \
                                     ({} processes left)",
                                    left.map_or("unknown".into(), |n| n.to_string())
                                )));
                            }
                        }
                        total_killed +=
                            remote_owner::parse_kv_usize(&kill_out.stdout, "killed").unwrap_or(0);
                        let rm = remote_owner::remove_file_guarded(
                            self.dialect,
                            &self.work_dir,
                            owner,
                            &rec_path,
                        );
                        if let Some(path) = runner_tmp {
                            self.remove(&path)?;
                        }
                        let _ = run("removing remote session record", rm, SHORT)?;
                    }
                    _ => {
                        return Err(HostError::Failed(format!(
                            "unknown remote container in {rec_path}"
                        )));
                    }
                }
            }
        }
        if !drained {
            return Err(HostError::Failed(
                "lower remote owner records kept arriving during takeover".into(),
            ));
        }

        rec.cancelled_starts
            .lock()
            .pending
            .retain(|(marker, _)| *marker >= owner);
        {
            let step = "creating remote Cargo cache root";
            let root = self.cargo_cache_dir();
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
        for m in &lower_dirs {
            let rdir = format!("{}/records/{m}", self.work_dir);
            let rd = remote_owner::rmdir_empty_guarded(self.dialect, &self.work_dir, owner, &rdir);
            let _ = run("removing remote record directory", rd, SHORT)?;
            let mfile = format!("{}/owner/{m}", self.work_dir);
            let rm = remote_owner::remove_file_guarded(self.dialect, &self.work_dir, owner, &mfile);
            let _ = run("removing former remote owner marker", rm, SHORT)?;
        }
        Ok(Takeover {
            replaced: false,
            generation: None,
            records: total_records,
            killed: total_killed,
            live: 0,
        })
    }

    fn clean_all(&self, _: &BTreeSet<String>) -> Result<(), HostError> {
        self.reachable()?;
        self.settle(None)?;
        if self.recorded.is_some() {
            self.verify_owner()?;
        }
        Ok(())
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

/// Apply a cap result even if it arrived while the transport was being stopped.
fn completed_remote_step(
    run: &StepRun,
    memory: u64,
    killing: bool,
    code: i32,
    report: &str,
) -> Option<StepRun> {
    let mut completed = run.clone();
    completed.cap = Some(memory);
    completed.error = None;
    completed.limit = None;
    completed.stopped = false;
    super::launch::remote_reply(&mut completed, code, report.as_bytes()).ok()?;
    // Cap's acknowledgement of our own stop is not an independent recipe result.
    (!(killing && completed.stopped)).then_some(completed)
}

/// Like [`copy`], also retaining the last 2 KiB in `tail` so `run_step` can inspect
/// stderr for [`remote_owner::FENCED_MARK`].
fn copy_with_tail(
    r: impl Read,
    file: &Mutex<std::fs::File>,
    tail: &Mutex<Vec<u8>>,
    ack: Option<&OnceLock<Instant>>,
    ended_marker: &str,
    recipe_end: &OnceLock<(Instant, i32)>,
) {
    const KEEP: usize = 65538;
    pump_output(r, ack, |chunk| {
        if let Ok(mut f) = file.lock() {
            let _ = f.write_all(chunk);
        }
        if let Ok(mut t) = tail.lock() {
            let chunk = &chunk[chunk.len().saturating_sub(KEEP)..];
            let excess = (t.len() + chunk.len()).saturating_sub(KEEP);
            t.drain(..excess);
            t.extend_from_slice(chunk);
            if recipe_end.get().is_none() {
                let overlap = chunk.len() + ended_marker.len() + 4;
                let suffix = &t[t.len().saturating_sub(overlap)..];
                if let Some(start) = suffix
                    .windows(ended_marker.len())
                    .position(|window| window == ended_marker.as_bytes())
                    && let Some(end) = suffix[start..].iter().position(|&byte| byte == b'\n')
                    && let Ok(code) =
                        std::str::from_utf8(&suffix[start + ended_marker.len()..start + end])
                    && let Ok(code) = code.parse::<u8>()
                {
                    let _ = recipe_end.set((Instant::now(), i32::from(code)));
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    mod short {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/support/short.rs"
        ));
    }

    use super::*;

    #[test]
    fn a_completed_recipe_result_replaces_a_provisional_timeout() {
        let run = StepRun {
            limit: Some("time"),
            ..StepRun::default()
        };
        let report = "{\"cap\":\"result\",\"status\":23,\"command_status\":23,\"memory_limit\":false,\"time_limit\":false,\"stopped\":false}\n";
        let completed = completed_remote_step(&run, 1024, true, 23, report).unwrap();
        assert_eq!(
            (completed.exit, completed.limit, completed.stopped),
            (Some(23), None, false)
        );
        let stopped = "{\"cap\":\"result\",\"status\":143,\"command_status\":143,\"memory_limit\":false,\"time_limit\":false,\"stopped\":true}\n";
        assert!(completed_remote_step(&run, 1024, true, 143, stopped).is_none());
    }

    impl Conn {
        // The fixture uses a regular file for its control channel, so no
        // socket path limit or runtime directory is needed.
        pub(crate) fn scripted_master(program: PathBuf, dir: &Path) -> Arc<Self> {
            let mut conn = Self::direct("win1", "peer", program, dir, Dialect::Posix).unwrap();
            let c = Arc::get_mut(&mut conn).unwrap();
            c.owned = true;
            c.socket = dir.join("control");
            conn
        }
    }

    #[test]
    fn tracked_names_are_data_and_collection_checks_links() {
        let name = "suite 'a'; example";
        let d = Dialect::Posix;
        let command = d.list("/w/src", name);
        assert!(command.contains(&format!("pattern={}", d.quote(name))));
        assert!(command.contains("[ -L \"$f\" ]") && command.contains("pwd -P"));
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

    crate::integration_items!("src_exec_ssh_tests.rs");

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
        // A sandboxed test binds no named socket (hgl-ai#3001): the address fits, and its
        // directory takes the file.
        std::os::unix::net::SocketAddr::from_pathname(&first).unwrap();
        std::fs::File::create_new(&first).unwrap();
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
    fn a_stopped_transfer_ends_without_launching_another_copy() {
        let tmp = tempfile::tempdir().unwrap();
        let conn = Conn::direct("r", "host", "ssh".into(), tmp.path(), Dialect::Posix).unwrap();
        let ssh = Ssh::new(
            Platform::Linux,
            Dialect::Posix,
            "/work",
            BTreeMap::new(),
            conn.clone(),
        );
        let build = crate::exec::BuildStop::default();
        crate::exec::BUILD_STOP.sync_scope(build.clone(), || {
            let stopped = ssh.transfer_stopped();
            assert!(!stopped());
            build.stop.cancel();
            assert!(stopped());
            assert!(matches!(ssh.copy_file(&conn, tmp.path(), "dest"), Err(HostError::Failed(s)) if s == "ended"));
            assert!(matches!(ssh.upload_tree(tmp.path(), "dest"), Err(HostError::Failed(s)) if s == "ended"));
        });
    }

    #[test]
    fn recorded_ssh_binds_owner() {
        let tmp = tempfile::tempdir().unwrap();
        let conn = Conn::direct("r", "host", "ssh".into(), tmp.path(), Dialect::Posix).unwrap();
        let plain = Ssh::new(
            Platform::Windows,
            Dialect::Posix,
            "/remote/work",
            BTreeMap::new(),
            conn.clone(),
        );
        assert_eq!(plain.owner(), None);

        let rec = Ssh::new(
            Platform::Windows,
            Dialect::Posix,
            "/remote/work",
            BTreeMap::new(),
            conn,
        )
        .recorded();
        assert_eq!(rec.owner(), None);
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

    const NONCE: &str = "0123456789abcdef0123456789abcdef";

    fn windows(program: PathBuf, state: &Path) -> Ssh {
        let alias = state.to_str().unwrap();
        let dir = state.join("proxy");
        let conn = Conn::direct("win1", alias, program, &dir, Dialect::PowerShell).unwrap();
        let sdk = BTreeMap::new();
        let ssh = Ssh::new(Platform::Windows, Dialect::PowerShell, "C:/w", sdk, conn).recorded();
        ssh.set_owner(1, 1).unwrap();
        let start = (ssh.owner().unwrap(), NONCE.to_owned());
        let starts = &ssh.recorded.as_ref().unwrap().cancelled_starts;
        starts.lock().pending.push(start);
        ssh
    }

    fn assert_stopped_with_its_fence_pending(ssh: &Ssh, out: Result<Out, HostError>) {
        assert!(
            matches!(&out, Err(HostError::Failed(why)) if why == "stopped"),
            "{out:?}"
        );
        let starts = &ssh.recorded.as_ref().unwrap().cancelled_starts;
        let pending = [(ssh.owner().unwrap(), NONCE.to_owned())];
        assert_eq!(starts.lock().pending, pending);
    }

    /// Another command fences the start, and does not end. The wait is without a limit.
    #[test]
    fn a_stop_ends_the_wait_for_another_commands_windows_fence() {
        let tmp = tempfile::tempdir().unwrap();
        let ssh = windows("ssh".into(), tmp.path());
        let starts = ssh.recorded.as_ref().unwrap().cancelled_starts.clone();
        let _other = starts.turn(Until::default()).unwrap();
        let (tell, told) = std::sync::mpsc::channel();
        starts.lock().waits = Some(tell.clone());
        let cancel = Cancel::default();
        let command = || ssh.exec_until("git", &[], None, ("exit 0", None), GIT_TIMEOUT, &cancel);
        let (waited, out) = std::thread::scope(|s| {
            let command = s.spawn(move || {
                let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(command));
                // The first word if it ends without a wait, also by a panic.
                let _ = tell.send(false);
                out.unwrap()
            });
            let waited = told.recv().unwrap();
            // The waiter gives the lock up only as it begins to wait.
            drop(starts.lock());
            cancel.cancel();
            (waited, command.join().unwrap())
        });
        assert!(waited, "{out:?}");
        assert_stopped_with_its_fence_pending(&ssh, out);
    }

    /// BUILD-19: every mutating remote operation (`mkdirs`, `remove`, `git`) runs through
    /// `exec_recorded`, never directly through unguarded `self.exec(...)`.
    #[test]
    fn every_mutating_remote_operation_uses_the_recorded_launcher() {
        let src = include_str!("ssh.rs");
        let prod = src.split("#[cfg(test)]\nmod tests {").next().unwrap();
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
        assert!(prod.contains("self.exec_recorded_bytes(\"git\""));
        assert!(prod.contains("self.exec_recorded(\n            \"mkdirs\""));
        assert!(prod.contains("self.exec_until(\n            \"remove\""));
        assert!(prod.contains("remote_owner::recorded_command("));
        assert!(prod.contains("self.kill_recorded_nonce("));
    }
}
