//! Remote executor ownership over SSH (docs/build.md §2b, BUILD-19, hgl-ai#779).
//!
//! Ownership of a remote `work_dir` is the highest marker `owner/<locks>.<generation>`,
//! made by exclusive create at takeover. Every recorded remote command writes its record
//! under `records/<locks>.<generation>/<nonce>.json` inside its container (a named Job
//! Object on PowerShell, a new session on POSIX `sh`), then reads the highest marker, and
//! exits with [`FENCED_EXIT`] ([`FENCED_MARK`]) unless that marker is its own.
//!
//! Order makes this safe without a remote lock: a command records before it checks, and a
//! takeover creates its marker before it lists the records of lower markers. A command
//! that passed its check was recorded before the marker and is seen by the takeover; one
//! that checks after exits without running its payload.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};

use super::remote_helper::ARG;
use super::ssh::{Dialect, MAX_COMMAND, encode_ps};

/// Exit code of a guarded remote command refused because a higher owner marker exists.
pub const FENCED_EXIT: i32 = 77;
/// Stderr sentinel accompanying [`FENCED_EXIT`].
pub const FENCED_MARK: &str = "hgl-ai-fenced:";
/// Exit code when exclusive marker create finds an existing marker belonging to another
/// process instance.
pub const OWNER_EXISTS_EXIT: i32 = 78;
/// Stderr sentinel accompanying [`OWNER_EXISTS_EXIT`].
pub const OWNER_EXISTS_MARK: &str = "hgl-ai-owner-exists:";
/// Prefix of a Windows named Job Object created for a recorded remote command.
pub const JOB_OBJECT_PREFIX: &str = r"Local\hgl-ai-";
/// Environment variable carrying the recorded command's nonce on the remote.
pub const NONCE_ENV: &str = crate::container::NONCE_ENV;
/// A recorded command's exit when something it started would not end: its record stays.
/// It is ssh's own code for a lost session, which proves no end either.
pub const UNPROVEN_EXIT: i32 = 255;

/// A remote owner marker: `owner/<locks>.<generation>`, ordered numerically by
/// `(locks, generation)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OwnerMarker {
    pub locks: u128,
    pub generation: u64,
}

impl OwnerMarker {
    pub fn from_lease(locks: i128, generation: u64) -> Result<Self, String> {
        let locks = u128::try_from(locks)
            .map_err(|_| format!("invalid lock bucket identity {locks}: must be non-negative"))?;
        Ok(Self { locks, generation })
    }

    pub fn file_name(&self) -> String {
        format!("{}.{}", self.locks, self.generation)
    }

    /// Parse a canonical `<locks>.<generation>` marker name (no leading zeros except `0`).
    pub fn parse(name: &str) -> Option<Self> {
        let (l, g) = name.split_once('.')?;
        if g.contains('.') || !canonical_uint(l) || !canonical_uint(g) {
            return None;
        }
        Some(Self {
            locks: l.parse().ok()?,
            generation: g.parse().ok()?,
        })
    }
}

fn canonical_uint(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) && (s == "0" || !s.starts_with('0'))
}

/// What holds a recorded remote command's descendants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RemoteContainer {
    /// A Windows named Job Object (`Local\hgl-ai-<nonce>`), which proves itself empty.
    JobObject { name: String },
    /// A POSIX session led by the command's wrapper (`sid == $$`) with its leader start
    /// token; proves nothing once a descendant can leave the session.
    Session {
        sid: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        leader: Option<String>,
    },
}

/// One recorded remote command (`work_dir/records/<owner>/<nonce>.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteRecord {
    pub nonce: String,
    pub what: String,
    pub owner: String,
    pub container: RemoteContainer,
    pub roots: Vec<String>,
}

/// A remote command line and optional stdin payload (used for PowerShell scripts so long
/// recorded scripts never exceed `cmd.exe`'s [`MAX_COMMAND`] limit).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteCmd {
    pub cmdline: String,
    pub stdin: Option<Vec<u8>>,
}

/// Whether a fenced command names a higher owner than `own`. Without one the marker could
/// not be read, which says nothing about a takeover.
pub fn superseded(own: OwnerMarker, code: Option<i32>, stderr: &str) -> bool {
    parse_fenced(code, stderr)
        .and_then(|why| OwnerMarker::parse(why.strip_prefix("owner ")?.split_once(" != ")?.0))
        .is_some_and(|highest| highest > own)
}

/// If a command exited because the remote owner marker moved past ours, return the reason.
pub fn parse_fenced(code: Option<i32>, stderr: &str) -> Option<String> {
    if code != Some(FENCED_EXIT) {
        return None;
    }
    stderr
        .lines()
        .map(str::trim)
        .rfind(|l| l.contains(FENCED_MARK))
        .map(|l| {
            l.split_once(FENCED_MARK)
                .map(|(_, rest)| rest.trim())
                .filter(|r| !r.is_empty())
                .unwrap_or("superseded by a higher owner marker")
                .to_string()
        })
}

/// If exclusive marker creation failed because the same marker already existed for another
/// process instance, return the reason.
pub fn parse_owner_exists(code: Option<i32>, stderr: &str) -> Option<String> {
    if code != Some(OWNER_EXISTS_EXIT) {
        return None;
    }
    stderr
        .lines()
        .map(str::trim)
        .rfind(|l| l.contains(OWNER_EXISTS_MARK))
        .map(|l| l.to_string())
}

/// Parse a `key=value` token from a helper command's stdout.
pub fn parse_kv_usize(stdout: &str, key: &str) -> Option<usize> {
    let prefix = format!("{key}=");
    stdout
        .split_whitespace()
        .find_map(|tok| tok.strip_prefix(&prefix)?.parse().ok())
}

pub(super) const PS_STDIN_ACK: &str = "hgl-ai-powershell-stdin-received";

/// Read PowerShell's `$input` and transport UTF-8 as base64 so the host code page
/// cannot alter the script. Only the bootstrap counts toward [`MAX_COMMAND`].
fn ps_stdin_cmd(script: String) -> Result<RemoteCmd, String> {
    let bootstrap = format!(
        "\
$ProgressPreference = 'SilentlyContinue'; \
try {{ \
  $bytes = [Convert]::FromBase64String((@($input) -join '')); \
  if ($bytes.Length -ne {size}) {{ throw 'incomplete PowerShell stdin script' }}; \
  $body = [ScriptBlock]::Create([Text.Encoding]::UTF8.GetString($bytes)); \
}} catch {{ [Console]::Error.WriteLine('could not read the PowerShell stdin script'); exit 1 }}; \
[Console]::Error.WriteLine('{PS_STDIN_ACK}'); \
[Console]::Error.Flush(); \
$global:LASTEXITCODE = 0; \
& $body; \
if ($LASTEXITCODE) {{ exit $LASTEXITCODE }} elseif (-not $?) {{ exit 1 }} else {{ exit 0 }}",
        size = script.len(),
    );
    let cmdline = format!(
        "powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -EncodedCommand {}",
        encode_ps(&bootstrap)
    );
    if cmdline.len() > MAX_COMMAND {
        return Err(format!(
            "PowerShell bootstrap is {} bytes; limit is {MAX_COMMAND}",
            cmdline.len()
        ));
    }
    let mut stdin = STANDARD.encode(script.as_bytes()).into_bytes();
    stdin.push(b'\n');
    Ok(RemoteCmd {
        cmdline,
        stdin: Some(stdin),
    })
}

/// The staged remote helper a POSIX command runs; required there.
fn posix_helper(helper: Option<&str>) -> Result<&str, String> {
    helper
        .filter(|h| !h.is_empty())
        .ok_or_else(|| "the remote helper is not staged".to_string())
}

fn posix_checked(cmdline: String) -> Result<RemoteCmd, String> {
    if cmdline.len() > MAX_COMMAND {
        return Err(format!(
            "the command is {} bytes for the remote shell; the limit is {MAX_COMMAND}",
            cmdline.len()
        ));
    }
    Ok(RemoteCmd {
        cmdline,
        stdin: None,
    })
}

/// POSIX shell function `hgl_hi DIR`: prints the highest canonical `<locks>.<generation>`
/// regular file in `DIR` (compared numerically without integer overflow or float loss), or
/// nothing if `DIR` is absent or empty.
const POSIX_HIGHEST_FN: &str = r#"hgl_hi() {
  [ -d "$1" ] || return 0
  (cd "$1" 2>/dev/null || exit 0
   for f in *; do
     [ -f "$f" ] && [ ! -L "$f" ] && printf '%s\n' "$f"
   done) | LC_ALL=C awk -F. '
    NF==2 && $1 ~ /^(0|[1-9][0-9]*)$/ && $2 ~ /^(0|[1-9][0-9]*)$/ {
      l=$1; g=$2
      if (!h || length(l)>length(bl) || (length(l)==length(bl) && ("x" l > "x" bl || (l==bl && (length(g)>length(bg) || (length(g)==length(bg) && "x" g > "x" bg)))))) {
        h=1; bl=l; bg=g; b=$0
      }
    }
    END { if (h) print b }
  '
}
"#;

/// POSIX shell functions that take the names in a directory from `find`, as they are: `ls`
/// may quote them. `hgl_list DIR TEST...` prints the path of each entry that passes, and
/// succeeds only if it could read all of `DIR`. `hgl_absent DIR NAME` succeeds only if such
/// a listing does not have `NAME`, which holds no pattern character.
const POSIX_LIST_FNS: &str = r#"hgl_list() {
  hgl_dir=$1
  shift
  find "$hgl_dir/." ! -name . -prune "$@" -print 2>/dev/null
}
hgl_absent() {
  hgl_found=$(hgl_list "$1" -name "$2") && [ -z "$hgl_found" ]
}
"#;

/// PowerShell function `Get-HglHighestOwner`: returns the highest canonical
/// `<locks>.<generation>` regular file in `odir`, compared numerically without overflow,
/// or `''` if absent or empty.
const PS_HIGHEST_FN: &str = r#"function Get-HglHighestOwner($odir) {
  if (!(Test-Path -LiteralPath $odir -PathType Container)) { return '' }
  $best = ''; $bl = ''; $bg = ''
  foreach ($f in @(Get-ChildItem -LiteralPath $odir -File -Force -ErrorAction SilentlyContinue)) {
    if ($f.Attributes -band [IO.FileAttributes]::ReparsePoint) { continue }
    if ($f.Name -match '^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$') {
      $l = $Matches[1]; $g = $Matches[2]
      $gt = ($best -eq '') -or ($l.Length -gt $bl.Length) -or (
        ($l.Length -eq $bl.Length) -and (
          ([string]::CompareOrdinal($l, $bl) -gt 0) -or (
            ($l -eq $bl) -and (
              ($g.Length -gt $bg.Length) -or (($g.Length -eq $bg.Length) -and ([string]::CompareOrdinal($g, $bg) -gt 0))
            )
          )
        )
      )
      if ($gt) { $best = $f.Name; $bl = $l; $bg = $g }
    }
  }
  return $best
}
"#;

/// C# 5.0 (PowerShell 5.1 & 7 compatible) Win32 named Job Object helper:
/// - `CreateAndJoin(name)`: creates `Local\hgl-ai-<nonce>` with
///   `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` (and no breakaway flags) and assigns the
///   current process to it.
/// - `DrainOthers(hJob, selfPid, graceMs)`: terminates every other PID in `hJob` and
///   returns `true` only when `ActiveProcesses <= 1`.
/// - `TerminateAndProveEmpty(name, graceMs)`: opens the named Job Object, terminates it,
///   and returns `"empty=1 killed=<n>"` only when `ActiveProcesses == 0` (or
///   `ERROR_FILE_NOT_FOUND`, meaning all handles already closed under
///   `KILL_ON_JOB_CLOSE`).
const PS_JOB_OBJECT_CS: &str = r#"try { [void][HglJob] } catch {
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
using System.Threading;
public static class HglJob {
  const uint JOB_OBJECT_ALL_ACCESS = 0x1F001F;
  const uint JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE = 0x2000;
  const uint PROCESS_TERMINATE = 0x0001;
  const int JobObjectBasicAccountingInformation = 1;
  const int JobObjectBasicProcessIdList = 3;
  const int JobObjectExtendedLimitInformation = 9;
  const int ERROR_FILE_NOT_FOUND = 2;

  [StructLayout(LayoutKind.Sequential)]
  struct BASIC_LIMIT {
    public long PerProcessUserTimeLimit;
    public long PerJobUserTimeLimit;
    public uint LimitFlags;
    public UIntPtr MinimumWorkingSetSize;
    public UIntPtr MaximumWorkingSetSize;
    public uint ActiveProcessLimit;
    public UIntPtr Affinity;
    public uint PriorityClass;
    public uint SchedulingClass;
  }
  [StructLayout(LayoutKind.Sequential)]
  struct IO_COUNTERS {
    public ulong ReadOperationCount;
    public ulong WriteOperationCount;
    public ulong OtherOperationCount;
    public ulong ReadTransferCount;
    public ulong WriteTransferCount;
    public ulong OtherTransferCount;
  }
  [StructLayout(LayoutKind.Sequential)]
  struct EXTENDED_LIMIT {
    public BASIC_LIMIT BasicLimitInformation;
    public IO_COUNTERS IoInfo;
    public UIntPtr ProcessMemoryLimit;
    public UIntPtr JobMemoryLimit;
    public UIntPtr PeakProcessMemoryUsed;
    public UIntPtr PeakJobMemoryUsed;
  }
  [StructLayout(LayoutKind.Sequential)]
  struct BASIC_ACCOUNTING {
    public long TotalUserTime;
    public long TotalKernelTime;
    public long ThisPeriodTotalUserTime;
    public long ThisPeriodTotalKernelTime;
    public uint TotalPageFaultCount;
    public uint TotalProcesses;
    public uint ActiveProcesses;
    public uint TotalTerminatedProcesses;
  }

  [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
  static extern IntPtr CreateJobObjectW(IntPtr attr, string name);
  [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
  static extern IntPtr OpenJobObjectW(uint access, bool inherit, string name);
  [DllImport("kernel32.dll", SetLastError = true)]
  static extern bool SetInformationJobObject(IntPtr hJob, int cls, IntPtr info, uint len);
  [DllImport("kernel32.dll", SetLastError = true)]
  static extern bool AssignProcessToJobObject(IntPtr hJob, IntPtr hProc);
  [DllImport("kernel32.dll", SetLastError = true)]
  static extern bool QueryInformationJobObject(IntPtr hJob, int cls, IntPtr info, uint len, out uint ret);
  [DllImport("kernel32.dll", SetLastError = true)]
  static extern bool TerminateJobObject(IntPtr hJob, uint code);
  [DllImport("kernel32.dll")]
  static extern IntPtr GetCurrentProcess();
  [DllImport("kernel32.dll", SetLastError = true)]
  static extern IntPtr OpenProcess(uint access, bool inherit, uint pid);
  [DllImport("kernel32.dll", SetLastError = true)]
  static extern bool TerminateProcess(IntPtr hProc, uint code);
  [DllImport("kernel32.dll", SetLastError = true)]
  public static extern bool CloseHandle(IntPtr h);

  public static IntPtr CreateAndJoin(string name) {
    IntPtr h = CreateJobObjectW(IntPtr.Zero, name);
    if (h == IntPtr.Zero) throw new Exception("CreateJobObjectW failed: " + Marshal.GetLastWin32Error());
    EXTENDED_LIMIT lim = new EXTENDED_LIMIT();
    lim.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    int sz = Marshal.SizeOf(typeof(EXTENDED_LIMIT));
    IntPtr buf = Marshal.AllocHGlobal(sz);
    try {
      Marshal.StructureToPtr(lim, buf, false);
      if (!SetInformationJobObject(h, JobObjectExtendedLimitInformation, buf, (uint)sz)) {
        int e = Marshal.GetLastWin32Error();
        CloseHandle(h);
        throw new Exception("SetInformationJobObject failed: " + e);
      }
    } finally { Marshal.FreeHGlobal(buf); }
    if (!AssignProcessToJobObject(h, GetCurrentProcess())) {
      int e = Marshal.GetLastWin32Error();
      CloseHandle(h);
      throw new Exception("AssignProcessToJobObject failed: " + e);
    }
    return h;
  }

  public static uint ActiveCount(IntPtr hJob) {
    int sz = Marshal.SizeOf(typeof(BASIC_ACCOUNTING));
    IntPtr buf = Marshal.AllocHGlobal(sz);
    try {
      uint ret;
      if (!QueryInformationJobObject(hJob, JobObjectBasicAccountingInformation, buf, (uint)sz, out ret))
        return uint.MaxValue;
      BASIC_ACCOUNTING acc = (BASIC_ACCOUNTING)Marshal.PtrToStructure(buf, typeof(BASIC_ACCOUNTING));
      return acc.ActiveProcesses;
    } finally { Marshal.FreeHGlobal(buf); }
  }

  public static bool DrainOthers(IntPtr hJob, uint selfPid, int graceMs) {
    int end = Environment.TickCount + graceMs;
    IntPtr buf = Marshal.AllocHGlobal(8192);
    try {
      while (true) {
        uint active = ActiveCount(hJob);
        if (active <= 1) return true;
        uint ret;
        if (QueryInformationJobObject(hJob, JobObjectBasicProcessIdList, buf, 8192, out ret)) {
          int count = Marshal.ReadInt32(buf, 4);
          int step = IntPtr.Size;
          for (int i = 0; i < count; i++) {
            uint pid = (uint)Marshal.ReadIntPtr(buf, 8 + i * step).ToInt64();
            if (pid != 0 && pid != selfPid) {
              IntPtr hp = OpenProcess(PROCESS_TERMINATE, false, pid);
              if (hp != IntPtr.Zero) { TerminateProcess(hp, 1); CloseHandle(hp); }
            }
          }
        }
        if ((Environment.TickCount - end) >= 0) return ActiveCount(hJob) <= 1;
        Thread.Sleep(50);
      }
    } finally { Marshal.FreeHGlobal(buf); }
  }

  public static string TerminateAndProveEmpty(string name, int graceMs) {
    IntPtr h = OpenJobObjectW(JOB_OBJECT_ALL_ACCESS, false, name);
    if (h == IntPtr.Zero) {
      int e = Marshal.GetLastWin32Error();
      if (e == ERROR_FILE_NOT_FOUND) return "empty=1 killed=0";
      return "empty=0 killed=0";
    }
    try {
      uint before = ActiveCount(h);
      if (before == uint.MaxValue) before = 0;
      TerminateJobObject(h, 1);
      int end = Environment.TickCount + graceMs;
      while (ActiveCount(h) > 0 && (Environment.TickCount - end) < 0) {
        Thread.Sleep(50);
      }
      uint left = ActiveCount(h);
      return (left == 0 ? "empty=1" : "empty=0") + " killed=" + before.ToString();
    } finally { CloseHandle(h); }
  }
}
'@
}
"#;

/// Exclusively create `work_dir/owner/<owner>` containing `instance_id`, then verify
/// `<owner>` is the highest marker in `work_dir/owner`.
pub fn create_owner_marker(
    dialect: Dialect,
    work_dir: &str,
    owner: OwnerMarker,
    instance_id: &str,
) -> Result<RemoteCmd, String> {
    let own = owner.file_name();
    let odir = format!("{work_dir}/owner");
    match dialect {
        Dialect::Posix => {
            let script = format!(
                "{POSIX_HIGHEST_FN}\
odir={odir_q}\n\
own={own_q}\n\
inst={inst_q}\n\
mkdir -p \"$odir\" || exit 1\n\
m=\"$odir/$own\"\n\
if (umask 077; set -C; printf '%s\\n' \"$inst\" > \"$m\") 2>/dev/null; then\n\
  :\n\
elif [ -f \"$m\" ] && [ ! -L \"$m\" ] && [ \"$(cat \"$m\" 2>/dev/null)\" = \"$inst\" ]; then\n\
  :\n\
else\n\
  printf '{OWNER_EXISTS_MARK} %s\\n' \"$own\" >&2\n\
  exit {OWNER_EXISTS_EXIT}\n\
fi\n\
hi=$(hgl_hi \"$odir\")\n\
if [ \"$hi\" != \"$own\" ]; then\n\
  printf '{FENCED_MARK} owner %s != %s\\n' \"$hi\" \"$own\" >&2\n\
  exit {FENCED_EXIT}\n\
fi\n",
                odir_q = dialect.quote(&odir),
                own_q = dialect.quote(&own),
                inst_q = dialect.quote(instance_id),
            );
            posix_checked(dialect.command(&script)?)
        }
        Dialect::PowerShell => {
            let script = format!(
                "{PS_HIGHEST_FN}\
$odir = {odir_q}\n\
$own = {own_q}\n\
$inst = {inst_q}\n\
New-Item -ItemType Directory -Force -Path $odir | Out-Null\n\
$m = Join-Path $odir $own\n\
$created = $false\n\
try {{\n\
  $fs = [IO.File]::Open($m, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::Read)\n\
  try {{\n\
    $b = [Text.Encoding]::UTF8.GetBytes(\"$inst`n\")\n\
    $fs.Write($b, 0, $b.Length)\n\
    $created = $true\n\
  }} finally {{ $fs.Close() }}\n\
}} catch [IO.IOException] {{\n\
  $it = Get-Item -LiteralPath $m -Force -ErrorAction SilentlyContinue\n\
  if ($it -and -not $it.PSIsContainer -and -not ($it.Attributes -band [IO.FileAttributes]::ReparsePoint)) {{\n\
    $cur = (Get-Content -LiteralPath $m -Raw -ErrorAction SilentlyContinue)\n\
    if ($null -ne $cur -and $cur.Trim() -eq $inst) {{ $created = $true }}\n\
  }}\n\
}}\n\
if (-not $created) {{\n\
  [Console]::Error.WriteLine('{OWNER_EXISTS_MARK} ' + $own)\n\
  exit {OWNER_EXISTS_EXIT}\n\
}}\n\
$hi = Get-HglHighestOwner $odir\n\
if ($hi -ne $own) {{\n\
  [Console]::Error.WriteLine('{FENCED_MARK} owner ' + $hi + ' != ' + $own)\n\
  exit {FENCED_EXIT}\n\
}}\n\
exit 0\n",
                odir_q = dialect.quote(&odir),
                own_q = dialect.quote(&own),
                inst_q = dialect.quote(instance_id),
            );
            ps_stdin_cmd(script)
        }
    }
}

pub(super) fn step_runner_setup(path: &str) -> String {
    let path = Dialect::Posix.quote(path);
    format!(
        "mkdir -m 700 -- {path} || exit 1\n\
         TMPDIR=$(cd {path} && pwd -P) || exit 1\n\
         export TMPDIR TMP=\"$TMPDIR\" TEMP=\"$TMPDIR\"\n"
    )
}

pub(super) fn step_end_prefix(nonce: &str) -> String {
    format!("hgl-ai-step-ended {nonce} ")
}

pub(super) fn report_step_end(nonce: &str) -> String {
    format!(
        "printf '%s%s\\n' {} \"$rc\" >&2\n",
        Dialect::Posix.quote(&step_end_prefix(nonce))
    )
}

pub(super) fn step_cleaned_marker(nonce: &str) -> String {
    format!("hgl-ai-step-cleaned {nonce}\n")
}

pub(super) fn report_step_cleaned(nonce: &str) -> String {
    format!(
        "printf '%s\\n' {} >&2\n",
        Dialect::Posix.quote(step_cleaned_marker(nonce).trim_end()),
    )
}

pub(super) fn step_runner_path<'a>(
    what: &str,
    nonce: &str,
    roots: &'a [String],
) -> Option<&'a str> {
    if what != "step" {
        return None;
    }
    let name = super::record::runner_name(nonce);
    roots
        .iter()
        .find(|path| std::path::Path::new(path).file_name() == Some(name.as_ref()))
        .map(String::as_str)
}

/// Build a recorded remote command: enters its container (on POSIX `sh` a session the
/// staged remote helper `helper` starts, [`super::remote_helper`]; a named Job Object on
/// PowerShell), writes `records/<owner>/<nonce>.json`, verifies
/// `highest(owner/) == owner` (exiting [`FENCED_EXIT`] without running `payload` if not),
/// runs `payload` and drains leftovers in its container. A step's runner scratch must be
/// removed before forgetting its record. Setup and cleanup live outside the payload budget.
#[allow(clippy::too_many_arguments)]
pub fn recorded_command(
    dialect: Dialect,
    work_dir: &str,
    owner: OwnerMarker,
    helper: Option<&str>,
    nonce: &str,
    what: &str,
    roots: &[String],
    payload: &str,
    grace_secs: u64,
) -> Result<RemoteCmd, String> {
    if !crate::container::valid_nonce(nonce) {
        return Err("a remote record's nonce is 32 hexadecimal digits".into());
    }
    let own = owner.file_name();
    let roots_json =
        serde_json::to_string(roots).map_err(|e| format!("encoding record roots: {e}"))?;
    match dialect {
        Dialect::Posix => {
            // Single-level quoting: the helper starts a new session (`sid = $$`) running
            // INNER with positional arguments, without nested quote escaping.
            let helper = posix_helper(helper)?;
            let (run, ended, cleanup, confirmed) = match step_runner_path(what, nonce, roots) {
                Some(path) => (
                    format!("({}/bin/sh -c \"$1\")", step_runner_setup(path)),
                    report_step_end(nonce),
                    format!(
                        "if [ \"$(hgl_hi \"$odir\")\" != \"$3\" ] || \
                         ! ({}) >/dev/null 2>&1; then exit \"$rc\"; fi\n",
                        dialect.remove(path),
                    ),
                    report_step_cleaned(nonce),
                ),
                None => (
                    "/bin/sh -c \"$1\"".into(),
                    String::new(),
                    String::new(),
                    String::new(),
                ),
            };
            let inner = format!(
                "{POSIX_HIGHEST_FN}\
odir=\"$2/owner\"\n\
rdir=\"$2/records/$3\"\n\
rec=\"$rdir/$4.json\"\n\
part=\"$rdir/$4.part\"\n\
mkdir -p \"$rdir\" || exit 1\n\
ldr=$(\"$7\" {ARG} token \"$$\" 2>/dev/null)\n\
printf '{{\"nonce\":\"%s\",\"what\":\"%s\",\"owner\":\"%s\",\"container\":{{\"kind\":\"session\",\"sid\":%s,\"leader\":\"%s\"}},\"roots\":%s}}\\n' \"$4\" \"$5\" \"$3\" \"$$\" \"$ldr\" \"$6\" > \"$part\" && \"$7\" {ARG} sync \"$part\" && mv \"$part\" \"$rec\" || {{ rm -f \"$part\"; exit 1; }}\n\
hi=$(hgl_hi \"$odir\")\n\
if [ \"$hi\" != \"$3\" ]; then\n\
  rm -f \"$rec\"\n\
  printf '{FENCED_MARK} owner %s != %s\\n' \"$hi\" \"$3\" >&2\n\
  exit {FENCED_EXIT}\n\
fi\n\
if [ -e \"$rec.cancel.part\" ]; then\n\
  rm -f \"$rec\" \"$rec.cancel.part\"\n\
  exit 1\n\
fi\n\
{run}\n\
rc=$?\n\
{ended}\"$7\" {ARG} drain \"$$\" {grace_secs} \"$4\" >/dev/null 2>&1 || exit {UNPROVEN_EXIT}\n\
{cleanup}rm -f \"$rec\" && {{\n\
{confirmed}:\n\
}}\n\
exit $rc\n"
            );
            // The limit is on the payload alone, so that a longer wrapper refuses no recipe
            // that ran before. A POSIX system takes far more in one argument.
            let payload = dialect.quote(payload);
            if payload.len() > MAX_COMMAND {
                return Err(format!(
                    "the command is {} bytes for the remote shell; the limit is {MAX_COMMAND}",
                    payload.len()
                ));
            }
            let cmdline = format!(
                "{} {ARG} session {nonce} /bin/sh -c {} hgl {payload} {} {} {} {} {} {}",
                dialect.quote(helper),
                dialect.quote(&inner),
                dialect.quote(work_dir),
                dialect.quote(&own),
                dialect.quote(nonce),
                dialect.quote(what),
                dialect.quote(&roots_json),
                dialect.quote(helper),
            );
            Ok(RemoteCmd {
                cmdline,
                stdin: None,
            })
        }
        Dialect::PowerShell => {
            let job_name = format!("{JOB_OBJECT_PREFIX}{nonce}");
            let record = RemoteRecord {
                nonce: nonce.to_string(),
                what: what.to_string(),
                owner: own.clone(),
                container: RemoteContainer::JobObject {
                    name: job_name.clone(),
                },
                roots: roots.to_vec(),
            };
            let record_json =
                serde_json::to_string(&record).map_err(|e| format!("encoding record: {e}"))?;
            let grace_ms = grace_secs * 1000;
            // This PowerShell process is in the job. Keep its kill-on-close handle
            // until process exit so the host can flush output and return the status.
            let script = format!(
                "{PS_HIGHEST_FN}{PS_JOB_OBJECT_CS}\
$odir = {odir_q}\n\
$rdir = {rdir_q}\n\
$rec = {rec_q}\n\
$part = {part_q}\n\
$own = {own_q}\n\
$jobName = {job_q}\n\
$env:{NONCE_ENV} = {nonce_q}\n\
$hJob = [HglJob]::CreateAndJoin($jobName)\n\
$rc = 0\n\
$ranPayload = $false\n\
try {{\n\
  New-Item -ItemType Directory -Force -Path $rdir | Out-Null\n\
  [IO.File]::WriteAllText($part, {json_q}, (New-Object Text.UTF8Encoding $false))\n\
  if (Test-Path -LiteralPath $rec) {{ [IO.File]::Delete($rec) }}\n\
  [IO.File]::Move($part, $rec)\n\
  $hi = Get-HglHighestOwner $odir\n\
  if ($hi -ne $own) {{\n\
    try {{ [IO.File]::Delete($rec) }} catch {{}}\n\
    [Console]::Error.WriteLine('{FENCED_MARK} owner ' + $hi + ' != ' + $own)\n\
    $rc = {FENCED_EXIT}\n\
  }} elseif (Test-Path -LiteralPath ($rec + '.cancel.part') -ErrorAction Stop) {{\n\
    [IO.File]::Delete($rec)\n\
    $rc = 1\n\
  }} else {{\n\
    $ranPayload = $true\n\
    try {{\n\
      $global:LASTEXITCODE = 0\n\
      & ([ScriptBlock]::Create({payload_q}))\n\
      if ($null -ne $LASTEXITCODE -and $LASTEXITCODE -ne 0) {{ $rc = [int]$LASTEXITCODE }}\n\
      elseif (-not $?) {{ $rc = 1 }}\n\
      else {{ $rc = 0 }}\n\
    }} catch {{\n\
      [Console]::Error.WriteLine($_.Exception.Message)\n\
      $rc = 1\n\
    }}\n\
  }}\n\
}} finally {{\n\
  if ($ranPayload -and [HglJob]::DrainOthers($hJob, [uint32]$PID, {grace_ms})) {{\n\
    try {{ [IO.File]::Delete($rec) }} catch {{}}\n\
  }}\n\
  try {{ [IO.File]::Delete($part) }} catch {{}}\n\
}}\n\
exit $rc\n",
                odir_q = dialect.quote(&format!("{work_dir}/owner")),
                rdir_q = dialect.quote(&format!("{work_dir}/records/{own}")),
                rec_q = dialect.quote(&format!("{work_dir}/records/{own}/{nonce}.json")),
                part_q = dialect.quote(&format!("{work_dir}/records/{own}/{nonce}.part")),
                own_q = dialect.quote(&own),
                job_q = dialect.quote(&job_name),
                nonce_q = dialect.quote(nonce),
                json_q = dialect.quote(&record_json),
                payload_q = dialect.quote(payload),
            );
            ps_stdin_cmd(script)
        }
    }
}

/// Print the highest owner marker in `work_dir/owner`, or nothing without one. It needs no
/// marker of its own.
pub fn highest_owner(dialect: Dialect, work_dir: &str) -> Result<RemoteCmd, String> {
    let odir = dialect.quote(&format!("{work_dir}/owner"));
    match dialect {
        Dialect::Posix => {
            posix_checked(dialect.command(&format!("{POSIX_HIGHEST_FN}hgl_hi {odir}\n"))?)
        }
        Dialect::PowerShell => ps_stdin_cmd(format!(
            "{PS_HIGHEST_FN}Write-Output (Get-HglHighestOwner {odir})\nexit 0\n"
        )),
    }
}

const POSIX_PATH_ABSENT: &str = r#"hgl_path_absent() {
  path=$1
  while [ -n "$path" ]; do
    case $path in */*) parent="${path%/*}" ;; *) parent=. ;; esac
    hgl_absent "${parent:-/}" "${path##*/}" && return 0
    [ "$parent" != . ] || break
    path=$parent
  done
  return 1
}
"#;

pub(super) fn step_scratch_absent(path: &str) -> String {
    format!(
        "{POSIX_LIST_FNS}{POSIX_PATH_ABSENT}hgl_path_absent {}",
        Dialect::Posix.quote(path),
    )
}

/// Print `gone HIGHEST` if the record of the POSIX command `nonce` of `owner` is proven not
/// to be there, else `kept HIGHEST`. The marker is read first: a command that records after
/// a higher one is there runs nothing. Only a whole listing without the name is proof: of
/// the record's directory, or of one above it where that is gone too.
pub(super) fn former_record(
    work_dir: &str,
    owner: OwnerMarker,
    nonce: &str,
    runner_tmp: Option<&str>,
) -> String {
    let q = |s: &str| Dialect::Posix.quote(s);
    let scratch_absent = runner_tmp.map_or_else(
        || "true".into(),
        |path| format!("hgl_path_absent {}", q(path)),
    );
    format!(
        "{POSIX_HIGHEST_FN}\
{POSIX_LIST_FNS}\
{POSIX_PATH_ABSENT}\
work={work}\n\
own={own}\n\
hi=$(hgl_hi \"$work/owner\")\n\
if {{ hgl_absent \"$work/records/$own\" {nonce}.json ||\n\
  hgl_absent \"$work/records\" \"$own\" || hgl_absent \"$work\" records; }} && {scratch_absent}; then\n\
  echo \"gone $hi\"\n\
else\n\
  echo \"kept $hi\"\n\
fi\n",
        work = q(work_dir),
        own = q(&owner.file_name()),
    )
}

/// Guard a control or cleanup script with the highest-owner check: exits [`FENCED_EXIT`]
/// ([`FENCED_MARK`]) without running `body` unless `owner` is the highest marker in
/// `work_dir/owner`.
pub fn guarded_script(
    dialect: Dialect,
    work_dir: &str,
    owner: OwnerMarker,
    body: &str,
) -> Result<RemoteCmd, String> {
    let own = owner.file_name();
    let odir = format!("{work_dir}/owner");
    match dialect {
        Dialect::Posix => {
            let script = format!(
                "{POSIX_HIGHEST_FN}\
hi=$(hgl_hi {odir_q})\n\
if [ \"$hi\" != {own_q} ]; then\n\
  printf '{FENCED_MARK} owner %s != %s\\n' \"$hi\" {own_q} >&2\n\
  exit {FENCED_EXIT}\n\
fi\n\
{body}\n",
                odir_q = dialect.quote(&odir),
                own_q = dialect.quote(&own),
            );
            posix_checked(dialect.command(&script)?)
        }
        Dialect::PowerShell => {
            let script = format!(
                "{PS_HIGHEST_FN}\
$hi = Get-HglHighestOwner {odir_q}\n\
if ($hi -ne {own_q}) {{\n\
  [Console]::Error.WriteLine('{FENCED_MARK} owner ' + $hi + ' != ' + {own_q})\n\
  exit {FENCED_EXIT}\n\
}}\n\
{body}\n",
                odir_q = dialect.quote(&odir),
                own_q = dialect.quote(&own),
            );
            ps_stdin_cmd(script)
        }
    }
}

/// Guarded kill of a POSIX session recorded by a former holder (or our own cancelled step)
/// through the staged remote helper `helper` (`kill`, [`super::remote_helper`]). Prints
/// `killed=<n> left=<n>`.
pub fn guarded_kill_session(
    work_dir: &str,
    owner: OwnerMarker,
    helper: &str,
    sid: u32,
    leader: Option<&str>,
    nonce: &str,
    grace_secs: u64,
) -> Result<RemoteCmd, String> {
    let d = Dialect::Posix;
    let helper = posix_helper(Some(helper))?;
    let own = owner.file_name();
    let odir = format!("{work_dir}/owner");
    let wrapper = format!(
        "{POSIX_HIGHEST_FN}\
hi=$(hgl_hi \"$2\")\n\
if [ \"$hi\" != \"$3\" ]; then\n\
  printf '{FENCED_MARK} owner %s != %s\\n' \"$hi\" \"$3\" >&2\n\
  exit {FENCED_EXIT}\n\
fi\n\
exec \"$1\" {ARG} kill \"$4\" \"$5\" \"$6\" \"$7\"\n"
    );
    let cmdline = format!(
        "sh -c {} hgl {} {} {} {} {} {} {}",
        d.quote(&wrapper),
        d.quote(helper),
        d.quote(&odir),
        d.quote(&own),
        d.quote(&sid.to_string()),
        d.quote(leader.unwrap_or("")),
        d.quote(nonce),
        d.quote(&grace_secs.to_string()),
    );
    posix_checked(cmdline)
}

/// Guarded kill of every process that carries `nonce`, for a former holder's POSIX record
/// that is empty or cut off (`kill-nonce`, [`super::remote_helper`]). Prints
/// `killed=<n> left=<n>`.
pub fn guarded_kill_nonce(
    work_dir: &str,
    owner: OwnerMarker,
    helper: &str,
    nonce: &str,
) -> Result<RemoteCmd, String> {
    let d = Dialect::Posix;
    let helper = posix_helper(Some(helper))?;
    let body = format!(
        "exec {} {ARG} kill-nonce {}",
        d.quote(helper),
        d.quote(nonce)
    );
    guarded_script(d, work_dir, owner, &body)
}

/// Guarded kill of a Windows named Job Object recorded by a former holder (or our own
/// cancelled step). Prints `empty=<1|0> killed=<n>`.
pub fn guarded_kill_job_object(
    work_dir: &str,
    owner: OwnerMarker,
    job_name: &str,
    grace_secs: u64,
) -> Result<RemoteCmd, String> {
    let d = Dialect::PowerShell;
    let grace_ms = grace_secs * 1000;
    let body = format!(
        "{PS_JOB_OBJECT_CS}\
Write-Output ([HglJob]::TerminateAndProveEmpty({name}, {grace_ms}))\n\
exit 0",
        name = d.quote(job_name),
    );
    guarded_script(d, work_dir, owner, &body)
}

/// Guarded kill of our own recorded command identified by `nonce` (used on step cancel,
/// timeout, or orphan cleanup): checks the owner marker FIRST, reads
/// `records/<owner>/<nonce>.json` (printing `missing=1` if there is none), kills its
/// container on proof (on POSIX through the staged remote helper `helper`), and removes
/// scratch and the record when empty (`empty=1`). On POSIX it first leaves a cancellation file, which
/// a command that records later obeys: `missing=1` proves that it ended or never runs.
pub fn guarded_kill_own_record(
    dialect: Dialect,
    work_dir: &str,
    owner: OwnerMarker,
    helper: Option<&str>,
    nonce: &str,
    grace_secs: u64,
    runner_tmp: Option<&str>,
) -> Result<RemoteCmd, String> {
    let own = owner.file_name();
    let rec = format!("{work_dir}/records/{own}/{nonce}.json");
    match dialect {
        Dialect::Posix => {
            let helper = posix_helper(helper)?;
            let odir = format!("{work_dir}/owner");
            let cleanup = runner_tmp.map_or_else(
                || ":".into(),
                |path| {
                    format!(
                        "[ \"$(hgl_hi \"$2\")\" = \"$3\" ] && ({})",
                        dialect.remove(path),
                    )
                },
            );
            let wrapper = format!(
                "{POSIX_HIGHEST_FN}\
hi=$(hgl_hi \"$2\")\n\
if [ \"$hi\" != \"$3\" ]; then\n\
  printf '{FENCED_MARK} owner %s != %s\\n' \"$hi\" \"$3\" >&2\n\
  exit {FENCED_EXIT}\n\
fi\n\
mkdir -p \"${{4%/*}}\" && : > \"$4.cancel.part\" || exit 1\n\
if [ ! -f \"$4\" ]; then\n\
  echo 'missing=1 empty=0 killed=0'\n\
  exit 0\n\
fi\n\
out=$(\"$1\" {ARG} kill-record \"$4\" \"$5\") || exit 1\n\
empty=0\n\
case \" $out \" in *' left=0 '*)\n\
  {{ {cleanup}; }} && rm -f \"$4\" \"$4.cancel.part\" || exit 1\n\
  empty=1 ;;\n\
esac\n\
printf 'missing=0 empty=%s %s\\n' \"$empty\" \"$out\"\n"
            );
            let cmdline = format!(
                "sh -c {} hgl {} {} {} {} {}",
                dialect.quote(&wrapper),
                dialect.quote(helper),
                dialect.quote(&odir),
                dialect.quote(&own),
                dialect.quote(&rec),
                dialect.quote(&grace_secs.to_string()),
            );
            posix_checked(cmdline)
        }
        Dialect::PowerShell => kill_windows_record(work_dir, owner, nonce, grace_secs, true),
    }
}

/// Cancel before a Windows bootstrap could have received stdin. If its record has
/// not arrived, the cancellation file fences a late payload under the same owner.
pub(super) fn cancel_windows_start(
    work_dir: &str,
    owner: OwnerMarker,
    nonce: &str,
    grace_secs: u64,
) -> Result<RemoteCmd, String> {
    kill_windows_record(work_dir, owner, nonce, grace_secs, true)
}

fn kill_windows_record(
    work_dir: &str,
    owner: OwnerMarker,
    nonce: &str,
    grace_secs: u64,
    cancel_start: bool,
) -> Result<RemoteCmd, String> {
    let rec = format!(
        "{work_dir}/records/{owner}/{nonce}.json",
        owner = owner.file_name()
    );
    let grace_ms = grace_secs * 1000;
    // Publish the fence before testing for a record. A wrapper that missed the
    // fence has already published its record and joined the named Job Object.
    // Older builders already remove .part files after fencing a former owner.
    let fence = if cancel_start {
        "$ErrorActionPreference = 'Stop'\n\
         New-Item -ItemType Directory -Force -Path (Split-Path -Parent $rec) | Out-Null\n\
         [IO.File]::WriteAllText(($rec + '.cancel.part'), '')\n"
    } else {
        ""
    };
    let body = format!(
        "{PS_JOB_OBJECT_CS}\
$rec = {rec_q}\n\
{fence}\
if (!(Test-Path -LiteralPath $rec -PathType Leaf)) {{\n\
  Write-Output 'missing=1 empty=0 killed=0'\n\
  exit 0\n\
}}\n\
$r = Get-Content -LiteralPath $rec -Raw | ConvertFrom-Json\n\
$name = $r.container.name\n\
$res = [HglJob]::TerminateAndProveEmpty($name, {grace_ms})\n\
if ($res -match 'empty=1') {{ try {{ [IO.File]::Delete($rec) }} catch {{}} }}\n\
Write-Output ('missing=0 ' + $res)\n\
exit 0",
        rec_q = Dialect::PowerShell.quote(&rec),
    );
    guarded_script(Dialect::PowerShell, work_dir, owner, &body)
}

/// Guarded listing of all `<marker>/<file>` entries under `work_dir/records/`. On POSIX it
/// fails if it could not read all of them. An entry that goes meanwhile can fail a listing,
/// so each has a second try. [`whole_listing`] reads the answer.
pub fn list_records(
    dialect: Dialect,
    work_dir: &str,
    owner: OwnerMarker,
) -> Result<RemoteCmd, String> {
    let rdir = format!("{work_dir}/records");
    let body = match dialect {
        Dialect::Posix => format!(
            "{POSIX_LIST_FNS}\
rdir={rdir_q}\n\
hgl_dirs() {{ hgl_list \"$rdir\" -type d ! -name '.*'; }}\n\
hgl_files() {{ hgl_list \"$rdir/$m\" -type f ! -name '.*'; }}\n\
hgl_unread() {{ echo \"cannot read $1\" >&2; exit 1; }}\n\
IFS='\n'\n\
set -f\n\
dirs=$(hgl_dirs) || dirs=$(hgl_dirs) || {{\n\
  hgl_absent {work_q} records && echo {LISTED} && exit 0\n\
  hgl_unread \"$rdir\"\n\
}}\n\
for d in $dirs; do\n\
  m=${{d##*/}}\n\
  files=$(hgl_files) || files=$(hgl_files) || {{\n\
    hgl_absent \"$rdir\" \"$m\" && continue\n\
    hgl_unread \"$rdir/$m\"\n\
  }}\n\
  printf 'DIR %s\\n' \"$m\"\n\
  for f in $files; do printf 'FILE %s %s\\n' \"$m\" \"${{f##*/}}\"; done\n\
done\n\
echo {LISTED}\n\
exit 0",
            work_q = dialect.quote(work_dir),
            rdir_q = dialect.quote(&rdir),
        ),
        Dialect::PowerShell => format!(
            "$rdir = {rdir_q}\n\
if (!(Test-Path -LiteralPath $rdir -PathType Container)) {{ Write-Output '{LISTED}'; exit 0 }}\n\
foreach ($d in @(Get-ChildItem -LiteralPath $rdir -Directory -Force -ErrorAction SilentlyContinue)) {{\n\
  if ($d.Attributes -band [IO.FileAttributes]::ReparsePoint) {{ continue }}\n\
  Write-Output ('DIR ' + $d.Name)\n\
  foreach ($f in @(Get-ChildItem -LiteralPath $d.FullName -File -Force -ErrorAction SilentlyContinue)) {{\n\
    if ($f.Attributes -band [IO.FileAttributes]::ReparsePoint) {{ continue }}\n\
    Write-Output ('FILE ' + $d.Name + ' ' + $f.Name)\n\
  }}\n\
}}\n\
Write-Output '{LISTED}'\n\
exit 0",
            rdir_q = dialect.quote(&rdir),
        ),
    };
    guarded_script(dialect, work_dir, owner, &body)
}

/// The last line of a listing.
const LISTED: &str = "END";

/// The lines of an answer to [`list_records`], if all of it came: a command can succeed and
/// its output still be cut off on the way.
pub fn whole_listing(stdout: &str) -> Result<std::str::Lines<'_>, String> {
    let entries = stdout.trim_end().strip_suffix(LISTED);
    match entries.filter(|entries| entries.is_empty() || entries.ends_with('\n')) {
        Some(entries) => Ok(entries.lines()),
        None => Err("the answer is not complete".into()),
    }
}

/// Guarded read of a single record file (bounded to 64 KiB).
pub fn read_record_file(
    dialect: Dialect,
    work_dir: &str,
    owner: OwnerMarker,
    marker: &str,
    file: &str,
) -> Result<RemoteCmd, String> {
    let path = format!("{work_dir}/records/{marker}/{file}");
    let body = match dialect {
        Dialect::Posix => format!("head -c 65536 {}", dialect.quote(&path)),
        Dialect::PowerShell => format!(
            "$p = {}\n\
if (!(Test-Path -LiteralPath $p -PathType Leaf)) {{ exit 1 }}\n\
$b = [IO.File]::ReadAllBytes($p)\n\
$n = [Math]::Min($b.Length, 65536)\n\
[Console]::Out.Write([Text.Encoding]::UTF8.GetString($b, 0, $n))\n\
exit 0",
            dialect.quote(&path)
        ),
    };
    guarded_script(dialect, work_dir, owner, &body)
}

/// Guarded removal of a single file (ignoring NotFound) or empty directory.
pub fn remove_file_guarded(
    dialect: Dialect,
    work_dir: &str,
    owner: OwnerMarker,
    path: &str,
) -> Result<RemoteCmd, String> {
    let body = match dialect {
        Dialect::Posix => format!("rm -f {}", dialect.quote(path)),
        Dialect::PowerShell => format!(
            "$p = {}\n\
if (Test-Path -LiteralPath $p -PathType Leaf) {{ [IO.File]::Delete($p) }}\n\
exit 0",
            dialect.quote(path)
        ),
    };
    guarded_script(dialect, work_dir, owner, &body)
}

/// Guarded removal of an empty directory (ignoring NotFound / non-empty).
pub fn rmdir_empty_guarded(
    dialect: Dialect,
    work_dir: &str,
    owner: OwnerMarker,
    path: &str,
) -> Result<RemoteCmd, String> {
    let body = match dialect {
        Dialect::Posix => format!("rmdir {} 2>/dev/null || true", dialect.quote(path)),
        Dialect::PowerShell => format!(
            "$p = {}\n\
if (Test-Path -LiteralPath $p -PathType Container) {{ try {{ [IO.Directory]::Delete($p, $false) }} catch {{}} }}\n\
exit 0",
            dialect.quote(path)
        ),
    };
    guarded_script(dialect, work_dir, owner, &body)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GRACE_SECS: u64 = 12;

    const NONCE: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn owner_marker_parses_and_orders_numerically() {
        let a = OwnerMarker::parse("99.999").unwrap();
        let b = OwnerMarker::parse("100.9").unwrap();
        let c = OwnerMarker::parse("100.10").unwrap();
        let d = OwnerMarker::parse("1796652487123456789.1").unwrap();
        let e = OwnerMarker::parse("1796652487123456789.18446744073709551615").unwrap();
        assert!(a < b && b < c && c < d && d < e);
        assert_eq!(c.file_name(), "100.10");
        assert_eq!(OwnerMarker::from_lease(100, 10).unwrap(), c);
        assert!(OwnerMarker::from_lease(-1, 1).is_err());

        for bad in [
            "", "100", "100.", ".1", "01.1", "1.01", "1.2.3", "a.1", "1.b", "-1.1",
        ] {
            assert_eq!(OwnerMarker::parse(bad), None, "should reject {bad:?}");
        }
        assert_eq!(
            OwnerMarker::parse("0.0"),
            Some(OwnerMarker {
                locks: 0,
                generation: 0
            })
        );
    }

    #[test]
    fn remote_record_round_trips_both_containers() {
        let ps = RemoteRecord {
            nonce: NONCE.into(),
            what: "step".into(),
            owner: "100.2".into(),
            container: RemoteContainer::JobObject {
                name: format!("{JOB_OBJECT_PREFIX}{NONCE}"),
            },
            roots: vec!["C:/w/jobs.1/j1".into()],
        };
        let back: RemoteRecord =
            serde_json::from_str(&serde_json::to_string(&ps).unwrap()).unwrap();
        assert_eq!(back, ps);

        let sh = RemoteRecord {
            nonce: NONCE.into(),
            what: "git".into(),
            owner: "100.2".into(),
            container: RemoteContainer::Session {
                sid: 4242,
                leader: Some("p:12345".into()),
            },
            roots: vec!["/w/clone.2".into()],
        };
        let back: RemoteRecord =
            serde_json::from_str(&serde_json::to_string(&sh).unwrap()).unwrap();
        assert_eq!(back, sh);
    }

    const HELPER: &str = "/remote/work/bin/hgl-ai-helper-0123456789abcdef";

    #[test]
    fn posix_recorded_command_records_before_checking_owner_and_fits_budget() {
        let own = OwnerMarker {
            locks: 1796652487123456789,
            generation: 42,
        };
        let cmd = recorded_command(
            Dialect::Posix,
            "/remote/work",
            own,
            Some(HELPER),
            NONCE,
            "git",
            &["/remote/work/clone.2".into()],
            "git -C '/remote/work/clone.2/demo' 'fetch' 'origin'",
            GRACE_SECS,
        )
        .unwrap();
        assert!(cmd.stdin.is_none());
        assert!(
            cmd.cmdline.len() <= MAX_COMMAND,
            "len={}",
            cmd.cmdline.len()
        );
        // The staged helper leads the session that runs the wrapper.
        assert!(
            cmd.cmdline.starts_with(&format!(
                "'{HELPER}' __remote-helper session {NONCE} /bin/sh -c "
            )),
            "{}",
            cmd.cmdline
        );
        let token = cmd.cmdline.find("__remote-helper token \"$$\"").unwrap();
        let rec_write = cmd.cmdline.find("mv \"$part\" \"$rec\"").unwrap();
        let owner_check = cmd.cmdline.find("hi=$(hgl_hi \"$odir\")").unwrap();
        let payload_run = cmd.cmdline.find("/bin/sh -c \"$1\"").unwrap();
        let drain = cmd.cmdline.find("__remote-helper drain \"$$\" 12").unwrap();
        let rec_rm = cmd.cmdline.rfind("rm -f \"$rec\"").unwrap();
        assert!(
            token < rec_write
                && rec_write < owner_check
                && owner_check < payload_run
                && payload_run < drain
                && drain < rec_rm,
            "order: token -> record -> check -> payload -> drain -> remove"
        );
        assert!(cmd.cmdline.ends_with(&format!(" '{HELPER}'")));
    }

    /// hgl-ai#3209: neither the wrapper nor a long path takes room from the payload.
    #[test]
    fn a_posix_payload_has_the_whole_limit() {
        let own = OwnerMarker {
            locks: u128::MAX,
            generation: u64::MAX,
        };
        let work = format!("/{}", "w".repeat(1000));
        let runner = format!("{work}/{}", super::super::record::runner_name(NONCE));
        let command = |payload: &str| {
            recorded_command(
                Dialect::Posix,
                &work,
                own,
                Some(HELPER),
                NONCE,
                "step",
                &[work.clone(), runner.clone()],
                payload,
                GRACE_SECS,
            )
        };
        // Two quotes around it.
        let most = "x".repeat(MAX_COMMAND - 2);
        assert!(command(&most).unwrap().cmdline.contains(&most));
        let why = command(&format!("{most}x")).unwrap_err();
        assert!(why.contains("the limit is 8000"), "{why}");
    }

    /// hgl-ai#1445: no POSIX command needs Perl or Python on the remote, and none is
    /// built before the helper is staged.
    #[test]
    fn posix_commands_run_no_interpreter_and_need_the_staged_helper() {
        let own = OwnerMarker {
            locks: 7,
            generation: 1,
        };
        let w = "/remote/work";
        let roots = [w.to_string()];
        for cmd in [
            recorded_command(
                Dialect::Posix,
                w,
                own,
                Some(HELPER),
                NONCE,
                "step",
                &roots,
                "x",
                GRACE_SECS,
            ),
            guarded_kill_session(w, own, HELPER, 4242, Some("p:1"), NONCE, GRACE_SECS),
            guarded_kill_own_record(
                Dialect::Posix,
                w,
                own,
                Some(HELPER),
                NONCE,
                GRACE_SECS,
                None,
            ),
            create_owner_marker(Dialect::Posix, w, own, NONCE),
            guarded_script(Dialect::Posix, w, own, "exit 0"),
        ] {
            let line = cmd.unwrap().cmdline;
            for word in ["perl", "python", "ctypes", "POSIX::"] {
                assert!(!line.contains(word), "{word} in {line}");
            }
        }
        let ks = guarded_kill_session(w, own, HELPER, 4242, None, NONCE, 5)
            .unwrap()
            .cmdline;
        let check = ks.find("hi=$(hgl_hi \"$2\")").unwrap();
        assert!(check < ks.find("__remote-helper kill \"$4\"").unwrap());
        let kr = guarded_kill_own_record(Dialect::Posix, w, own, Some(HELPER), NONCE, 5, None)
            .unwrap()
            .cmdline;
        let check = kr.find("hi=$(hgl_hi \"$2\")").unwrap();
        assert!(check < kr.find("__remote-helper kill-record \"$4\"").unwrap());

        for helper in [None, Some("")] {
            let err = recorded_command(
                Dialect::Posix,
                w,
                own,
                helper,
                NONCE,
                "s",
                &roots,
                "x",
                GRACE_SECS,
            );
            assert_eq!(err.unwrap_err(), "the remote helper is not staged");
            assert!(
                guarded_kill_own_record(Dialect::Posix, w, own, helper, NONCE, 5, None).is_err()
            );
        }
        assert!(guarded_kill_session(w, own, "", 4242, None, NONCE, 5).is_err());
        // PowerShell needs no helper.
        assert!(
            recorded_command(
                Dialect::PowerShell,
                w,
                own,
                None,
                NONCE,
                "s",
                &roots,
                "x",
                GRACE_SECS
            )
            .is_ok()
        );
        assert!(guarded_kill_own_record(Dialect::PowerShell, w, own, None, NONCE, 5, None).is_ok());
    }

    #[test]
    fn powershell_stdin_round_trips_a_large_unicode_script() {
        // The same payload used for the Windows SSH check in hgl-ai#1408.
        let script = format!(
            "# {}\n[Console]::WriteLine([Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes('café – 東京 😀')))\nexit 37\n",
            "x".repeat(5120)
        );
        assert!(script.len() > 4096);
        let cmd = ps_stdin_cmd(script.clone()).unwrap();
        assert!(cmd.cmdline.len() <= MAX_COMMAND);
        assert_eq!(decode_ps_stdin(&cmd), script);
    }

    fn decode_ps_stdin(cmd: &RemoteCmd) -> String {
        let stdin = cmd.stdin.as_deref().unwrap().strip_suffix(b"\n").unwrap();
        String::from_utf8(STANDARD.decode(stdin).unwrap()).unwrap()
    }

    #[test]
    fn powershell_scripts_use_job_object_exclusive_create_and_csharp5_syntax() {
        let own = OwnerMarker {
            locks: 1796652487123456789,
            generation: 42,
        };
        // Bootstrap fits well under MAX_COMMAND regardless of script size.
        let mk = create_owner_marker(Dialect::PowerShell, "C:/w", own, NONCE).unwrap();
        assert!(mk.cmdline.len() <= MAX_COMMAND, "len={}", mk.cmdline.len());
        let mk_script = decode_ps_stdin(&mk);
        assert!(mk_script.contains("[IO.FileMode]::CreateNew"));
        assert!(mk_script.contains("Get-HglHighestOwner"));
        assert!(mk_script.contains("CompareOrdinal"));
        assert!(mk_script.contains(FENCED_MARK));
        assert!(mk_script.contains(OWNER_EXISTS_MARK));

        let rec = recorded_command(
            Dialect::PowerShell,
            "C:/w",
            own,
            None,
            NONCE,
            "step",
            &["C:/w/jobs.1/a".into()],
            "cargo test --workspace",
            GRACE_SECS,
        )
        .unwrap();
        assert!(rec.cmdline.len() <= MAX_COMMAND);
        let s = decode_ps_stdin(&rec);
        let job_join = s.find("[HglJob]::CreateAndJoin($jobName)").unwrap();
        let rec_move = s.find("[IO.File]::Move($part, $rec)").unwrap();
        let owner_check = s.find("$hi = Get-HglHighestOwner $odir").unwrap();
        let cancel_check = s
            .find("Test-Path -LiteralPath ($rec + '.cancel.part')")
            .unwrap();
        let payload_run = s.find("cargo test --workspace").unwrap();
        let drain = s.find("[HglJob]::DrainOthers($hJob").unwrap();
        assert!(
            job_join < rec_move
                && rec_move < owner_check
                && owner_check < cancel_check
                && cancel_check < payload_run
                && payload_run < drain
        );
        assert!(s.contains("[uint32]$PID, 12000)"));
        // Named Job Object sets KILL_ON_JOB_CLOSE and never allows breakaway.
        assert!(s.contains("JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE = 0x2000"));
        assert!(!s.contains("BREAKAWAY"));
        assert!(!s.contains("[HglJob]::CloseHandle($hJob)"));
        assert!(s.ends_with("exit $rc\n"));
        assert!(s.contains("(New-Object Text.UTF8Encoding $false)"));
        assert!(s.contains(r"Local\\hgl-ai-0123456789abcdef0123456789abcdef"));

        let cancel =
            decode_ps_stdin(&cancel_windows_start("C:/w", own, NONCE, GRACE_SECS).unwrap());
        let owner_check = cancel
            .find("$hi = Get-HglHighestOwner 'C:/w/owner'")
            .unwrap();
        let publish = cancel
            .find("[IO.File]::WriteAllText(($rec + '.cancel.part')")
            .unwrap();
        let check_record = cancel
            .find("Test-Path -LiteralPath $rec -PathType Leaf")
            .unwrap();
        assert!(owner_check < publish && publish < check_record);

        // Guarded kill checks owner marker before touching the Job Object.
        let kill = guarded_kill_job_object("C:/w", own, &format!("{JOB_OBJECT_PREFIX}{NONCE}"), 5)
            .unwrap();
        let ks = decode_ps_stdin(&kill);
        assert!(
            ks.find("Get-HglHighestOwner").unwrap() < ks.find("TerminateAndProveEmpty").unwrap()
        );
        assert!(ks.contains("OpenJobObjectW"));
        assert!(ks.contains("TerminateJobObject"));
        assert!(ks.contains("QueryInformationJobObject"));
        assert!(ks.contains("ERROR_FILE_NOT_FOUND = 2"));

        // C# 5.0 compatibility (PowerShell 5.1): no C# 6+ syntax in PS_JOB_OBJECT_CS.
        assert!(!PS_JOB_OBJECT_CS.contains("=>"));
        assert!(!PS_JOB_OBJECT_CS.contains("$\""));
        assert!(!PS_JOB_OBJECT_CS.contains("?."));
        // `out uint` appears only in the P/Invoke extern signature, never inline at call sites.
        assert_eq!(PS_JOB_OBJECT_CS.matches("out uint ").count(), 1);
    }

    #[test]
    fn parse_fenced_requires_both_exit_code_and_marker() {
        assert_eq!(
            parse_fenced(Some(FENCED_EXIT), "hgl-ai-fenced: owner 100.2 != 100.1\n"),
            Some("owner 100.2 != 100.1".into())
        );
        assert_eq!(parse_fenced(Some(FENCED_EXIT), "unrelated exit 77\n"), None);
        assert_eq!(
            parse_fenced(Some(1), "hgl-ai-fenced: owner 100.2 != 100.1\n"),
            None
        );
    }

    #[test]
    fn only_a_higher_owner_supersedes() {
        let own = OwnerMarker {
            locks: 100,
            generation: 2,
        };
        let says = |highest: &str| {
            let line = format!("{FENCED_MARK} owner {highest} != 100.2\n");
            superseded(own, Some(FENCED_EXIT), &line)
        };
        assert!(says("100.3") && says("101.1"));
        // An owner directory that is empty or cannot be read, and a lower marker.
        assert!(!says("") && !says("100.1") && !says("other"));
        assert!(!superseded(
            own,
            Some(1),
            "hgl-ai-fenced: owner 101.1 != 100.2\n"
        ));
    }

    #[test]
    fn a_listing_that_was_cut_off_is_not_an_empty_one() {
        let lines = |s| whole_listing(s).map(|lines| lines.collect::<Vec<_>>());
        assert!(lines("END\n").unwrap().is_empty());
        assert_eq!(
            lines("DIR 1.1\r\nFILE 1.1 a.json\r\nEND\r\n").unwrap(),
            ["DIR 1.1", "FILE 1.1 a.json"]
        );
        for cut in [
            "",
            "DIR 1.1\n",
            "DIR 1.1\nFILE 1.1 a.json\n",
            "FILE 1.1 END\n",
        ] {
            assert!(lines(cut).is_err(), "{cut:?}");
        }
    }

    #[test]
    fn every_helper_command_fits_max_command_for_both_dialects() {
        let own = OwnerMarker {
            locks: 1796652487123456789,
            generation: 42,
        };
        let work = "/work/example/long/path/remote";
        for d in [Dialect::Posix, Dialect::PowerShell] {
            for cmd in [
                create_owner_marker(d, work, own, NONCE).unwrap(),
                recorded_command(
                    d,
                    work,
                    own,
                    Some(HELPER),
                    NONCE,
                    "step",
                    &[work.into()],
                    "echo hi",
                    GRACE_SECS,
                )
                .unwrap(),
                guarded_script(d, work, own, "exit 0").unwrap(),
                guarded_kill_own_record(d, work, own, Some(HELPER), NONCE, GRACE_SECS, None)
                    .unwrap(),
                highest_owner(d, work).unwrap(),
                list_records(d, work, own).unwrap(),
                read_record_file(
                    d,
                    work,
                    own,
                    "100.1",
                    "0123456789abcdef0123456789abcdef.json",
                )
                .unwrap(),
                remove_file_guarded(d, work, own, "/w/owner/100.1").unwrap(),
                rmdir_empty_guarded(d, work, own, "/w/records/100.1").unwrap(),
            ] {
                assert!(
                    cmd.cmdline.len() <= MAX_COMMAND,
                    "{d:?} exceeded MAX_COMMAND: {}",
                    cmd.cmdline.len()
                );
            }
        }
        let ks = guarded_kill_session(work, own, HELPER, 4242, Some("p:123456"), NONCE, GRACE_SECS)
            .unwrap();
        assert!(ks.cmdline.len() <= MAX_COMMAND, "len={}", ks.cmdline.len());
        let kj = guarded_kill_job_object(
            work,
            own,
            &format!("{JOB_OBJECT_PREFIX}{NONCE}"),
            GRACE_SECS,
        )
        .unwrap();
        assert!(kj.cmdline.len() <= MAX_COMMAND, "len={}", kj.cmdline.len());
    }
}
