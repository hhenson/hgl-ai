# cap

Moved from v2 at `96f595fd1f04a002f9e6fa3b825232375ef8ba10` (#2404).
The supervisor, process table, container and file limits come from `crates/cap`.
The CLI comes from `crates/hgl-ai`, size formatting from `crates/output`, and
macOS profile assembly from `crates/seatbelt` and `crates/seats/src/seatbelt.rs`.
The builder keeps the remote helper, fetch and cache layout. There is no hub client.

Cap has no rules record to follow, so the `cap` fields in `doc.rules.v2` have
no effect on this command (#7615). The administrator's `[cap]` host settings
and the built-in defaults still govern [Linux admission](ADMISSION.md),
[author CPU weight and refresh](PROCESSORS.md), Linux socket calls and macOS
process census. The command's internal sampling, cleanup and bounded-read
limits are compiled in. Cap operates under the calling login's existing OS
privileges and sandbox constraints.

```
hgl-ai cap SIZE [--expect SIZE] [--rank N] [--time DUR] [--kill-after DUR]
    [--no-address-limit] [--soft SIZE] [--soft-time DUR] [--profile NAME]
    [--writable DIR]... [--readable DIR]... [--grant-read FILE]...
    [--sockets DIR] [--terminal] [--slice-record PATH] [--dry-run [--json]]
    -- CMD...
hgl-ai cap health [--json] [--host-file PATH] [--profile NAME]
```

With `--dry-run`, `hgl-ai cap` validates all flags, limits, command lookup, and
sandbox profile/path combinations (including `--sockets`, `--terminal`,
`--writable`, `--readable`, `--grant-read`, prospective scratch overlap, and macOS nested
Seatbelt/fetch-path preflight checks) using the same rules as a real run,
resolves the effective cap method, limits (noting when `RLIMIT_AS` applies vs
serves only as the `rlimit` fallback under `scope`), non-destructive admission
mode, sandbox plan (reporting both `--terminal` and effective terminal access),
and lossless command argv/paths without acquiring admission locks or spawning
any child process, and prints a readable summary on stdout (or a JSON object
with `--json`, encoding any non-UTF-8 bytes as `{"utf8_lossy": "...", "bytes_hex": "..."}`),
exiting `0` on a valid plan and non-zero on invalid flags, a missing command, or
refused sandbox combinations.

`hgl-ai cap health` checks `[cap]` host settings (`--host-file`, falling back to
`HGL_AI_HOST_FILE` or the default host file), the enforcement method prerequisites
(Linux executable `systemd-run` and nonblocking user systemd bus probe, reporting
unconfirmed `scope` or busy bus without a launch probe, or `rlimit`; macOS
`rlimit`), platform sandbox readiness (Linux Landlock ABI 6, seccomp kernel
configuration and NULL `SYS_seccomp` prerequisite probe, and `--sockets` kernel
`PIDFD_THREAD` vs enclosing context availability; macOS Seatbelt), and active host
admission `shares` (reporting both `size` and `held` sums side by side, or `admission=off`
on macOS when `shares_dir` is unset) without spawning external commands. When `--profile NAME` is passed, it also derives a `profile`
check from the collected sandbox probe—reporting whether that profile (such as
`seat`, `build`, `fetch`, or `source`) can run on the current host and failing
when required prerequisites are missing (including Landlock ABI 6, seccomp, and
the metadata seccomp listener for `source` on Linux, warning when `AF_UNIX`
restrictions leave its metadata socketpair unconfirmed, or failing on an
already-confined macOS process where nested Seatbelt profiles are refused). With `--json` it prints a
`health.v1` object on stdout; without it, human-readable check lines. It exits `0`
when no check fails and `1` otherwise.

`cmd.cap.run.v3` (also read by `cmd.cap.run.v2` clients when admitted) uses stderr.
Waiting for host admission emits JSON `waiting` lines, and each soft threshold emits
one JSON `soft` warning. A run ends with one JSON `result` including `admitted`,
`waited_ms`, the command status, limit flags, and measured `peak_bytes` and
`held_peak_bytes` when available. A launch or usage error ends with an error
line instead. The child inherits stdin, stdout and stderr.
Soft warnings are queued in order. A slow stderr reader can delay the result
after cleanup. While the command runs, limits and signal forwarding continue
even if stderr blocks or a write fails.

On Linux, and on macOS when `[cap] shares_dir` is set, a cap may wait until the host has
room for it. Refusal by the admission rule ends with status 125 and a
`{"cap":"result","admitted":false}` line, while an unreadable host or a signal during
the wait ends with status 125 and an error line; in either case nothing ran:
[When a cap starts](ADMISSION.md).

All runs of author turns together have one share of the processors, below the builder's.
`author_cpu_weight` in `[cap]` of the host file sets it, also for runs that have started:
[How author runs share the processors](PROCESSORS.md).

`--slice-record PATH` (Linux, hgl-ai#6111) tells the caller the control group of the run
before the command starts. Cap makes the slice, writes `PATH` and only then starts the
command in it: `{"slice":NAME,"cgroup":PATH,"boot_id":ID}`, the cgroup as below
`/sys/fs/cgroup`. The file is written whole or not at all, and replaces what `PATH` names,
also a link. A link in the directories before it is refused, so a caller resolves its path
first. With the flag the command runs in that slice or not at all. If the slice
cannot be made, its cgroup cannot be read, the record cannot be written or the scope fails
first, cap ends with status 1 and an error line that says which and ends with
`; the command did not run`. The flag does not go with `--dry-run`, and macOS refuses it.

`slice_record::SliceRecord` of the library reads the file. `state` gives `Empty` (no such
cgroup, no process in it, or another boot), `Populated` or `Unknown` with the reason. `end`
kills all that is in the group and waits for it to be empty, up to a given time. While cap
itself runs, `Empty` can also mean that the command is still to start. Once cap has ended
or was killed it is final: a scope that is not there by then does not come.

With no profile, no directory, no `--grant-read` and no `--terminal` the run is unsandboxed.
Profiles are `seat`, `implementor`, `reviewer`, `test-writer`, `debugger`,
`build`, `test`, `fetch` and `source`. Directories, `--grant-read` or `--terminal` alone select `seat`.
The caller supplies the writable tree first and the binding's directory
second. A reviewer can omit the test tree and grant only its session.
`seat-codex run` can read the login's regular `auth.json` file only when
the selected binding under `sessions/` links directly to it by absolute path.
`seat-agy run` keeps the original `HOME` for the adaptor. The binding's
absolute links under `.gemini/antigravity-cli/` select only the matching
regular files there under `HOME`. These are `antigravity-oauth-token` or
`antigravity-oauth-token-unified` with its optional `-session` file.
The CLI uses the binding as its home. Other seat adaptors use the
`seat-codex` link check for `.credentials.json`. The adaptor's
`--cwd` and `--binding` add read access only, in either split or `=VALUE`
form. A sandboxed child gets a private directory for `TMPDIR` and
`CLAUDE_CODE_TMPDIR`.

In the `reviewer` profile, when `--cwd` (for a `seat-*` adaptor) or `--readable`
names one or more linked Git worktrees whose regular `.git` files have validated
two-way registrations under `<work_root>/clones/<repo>/worktrees/<entry>` (with
each checkout under `<work_root>` and outside `clones/`, bound to the pinned
checkout directory descriptor with no symlink components in `.git`,
`commondir`, or reverse `gitdir`), cap grants read-only access only to the
allowlisted non-credential entries inside each checkout's worktree folder
(`worktrees/<entry>/{index,shallow,logs,modules,refs}` when present as regular
files/directories) and its shared store's
`objects`, `refs`, `info`, `packed-refs`, `HEAD` and `shallow` so `git`
inspection commands (`git log`, `git diff`, `git show`, `git status`) work.
The shared `<common>/config` file is never granted on either host: cap reads
it once (`O_NOFOLLOW`) and synthesizes a credential-free projection containing
only strictly validated `[core]` and `[extensions]` boolean/enum literals
(omitting `[remote]`, `[http]`, `[credential]`, `[include]`, comments and
subsections; failing closed on non-bare repos, invalid setting values or
unsupported format extensions). A read-only `git` shim (`hgl-ai cap-git`,
prepended to `PATH` and used when the capped command itself is `git`) scopes
each checkout's projected `GIT_DIR` and `GIT_WORK_TREE` only to `git` commands
targeting that checkout, leaving normal Git discovery untouched for other
directories, standalone repositories and submodules. A `--writable` directory
that overlaps a registered clone store, worktree metadata or `clones/.locks` is
refused before exec, even if Git grants fail closed. Never granted: `clones/`,
`clones/.locks`, `<common>/config`, `worktrees/<entry>` itself or
non-allowlisted worktree files such as `FETCH_HEAD` and `config.worktree`,
other worktrees, other clones, credentials or any write. Other profiles do not
add these grants.
- On Linux (Landlock), `--cwd` and `--readable` checkouts, allowlisted
  `worktrees/<entry>/{logs,modules,refs}` subdirectories, `objects`, `refs`,
  `info` (when present) and the private read-only Git view
  are granted as read-only directory descriptors, and existing regular
  `worktrees/<entry>/{index,shallow}` and `<common>/{packed-refs,HEAD,shallow}`
  files are pinned read-only by file descriptor (`O_NOFOLLOW`) at launch; a
  metadata file created or atomically replaced afterwards gets a new inode
  outside the ruleset, while absent files return `ENOENT`.
- On macOS (Seatbelt), allowlisted `worktrees/<entry>/{logs,modules,refs}`
  subdirectories (when present), `objects`, `refs`, `info` and the
  private read-only Git view are granted as read-only canonical subpaths,
  existing regular `worktrees/<entry>/{index,shallow}` as read-only literal
  paths, and `<common>/{packed-refs,HEAD,shallow}` as read-only literal paths
  when regular or absent at launch (never symlinks), so absent optional files
  return `ENOENT` rather than `EPERM`; `clones/.locks` is also explicitly denied
  after all grants, and `<common>/config`, `worktrees/<entry>` itself, and
  non-allowlisted worktree files such as `FETCH_HEAD` stay denied even if
  replaced concurrently.

`--readable` grants a directory to read and never write, in every profile. A
readable directory that is or is inside a writable one is refused. A step may
write a build directory inside its readable source. For fetch each readable
directory is a checkout, and no writable grant may overlap it. A writable
directory is writable wherever it stands. Neither flag accepts a link.
Directories are compared by identity, not by name. Linux grants the ones it
compared, even if a parent is replaced meanwhile.

`--grant-read FILE` grants one regular file to read and never write, repeatable
and in every profile, and alone selects the `seat` sandbox (hgl-ai#8208). `FILE`
must be an absolute path without `.` or `..` components; a relative path is
refused. It grants only that file—no parent directory and no sibling file. A
missing `FILE` gives no grant and the run proceeds, unless an existing ancestor
is inside a `--writable` directory. A file that is a symbolic link, reached
through one, not a regular file, has another hard link (`st_nlink != 1`), is
owned by another account, or is inside a `--writable` directory is refused
before exec. On Linux the file is pinned by `O_PATH` descriptor at validation
time; on macOS it is granted by canonical literal path.

`unit_places` in `[cap]` of the host file is the absolute path, with no link in it, of the
directory with the units' protected places, where root and deploy's helper alone write
(hgl-ai#7333). A run of every profile but `fetch` and `source` can then read and start
what is in `PLACES/UNIT/bin`. It gets nothing else there, neither `stage` nor `private`
nor a list of the units. Cap reads the setting and the places at each start. It leaves
out names that begin with a dot, links, and a directory that is not root's or the
account's own or that group or others can write, on macOS also one with an ACL. Without
the setting, or where the places cannot be listed, the run starts without these grants.
So does a cap with a profile inside a sandboxed run: such a run starts no program from a
place. A bad value fails `cap health`. On macOS the grant is by path, and the run can
also read the metadata of the directories above each `bin` (hgl-ai#7986).

`source` is for the listing and extraction of a recipe source (hgl-ai#3097). The
caller names the run directory with `--writable`. The run writes there and in its
private scratch only, reads nothing else of a home, and has no network, loopback
included: on Linux the filter below refuses `socket` and `socketpair` for every
family, so `--sockets` is refused, and on macOS Seatbelt denies `network*`. The
memory and time limits are those of any run.

A `source` run changes a file's mode and times only below those same directories
(hgl-ai#3573). Landlock does not restrict such changes, so on Linux the filter hands
`chmod`, `fchmod`, `fchmodat`, `fchmodat2` and `utimensat` to cap, outside the sandbox.
Cap pins the file, checks that it is below one of the directories and makes the change
itself. A path whose last part is a link is refused unless the call changes the link
itself. So is a path through a process's entries in `/proc` other than the caller's own
`self/fd` and `self/cwd`, as for `--sockets`. Everything else that changes metadata is refused, inside the directories too:
owners, extended attributes, the older `utime` calls, all such 32-bit calls, and every
`ioctl` but a few that ask about terminals and pipes. The other profiles on Linux
do not restrict metadata.

Linux requires Landlock ABI 6 (Linux 6.12) for filesystem grants and the signal scope.
On an older kernel a sandboxed command does not start. Cap grants read access
to the resolver file even when the system keeps it outside `/etc`.

On Linux a sandboxed run, in every profile, can signal only its own processes and those
of a sandbox inside it (hgl-ai#3067). A signal to any other process of the account, cap
and its scope reporter included, fails with `EPERM`, so a `pkill` by pattern in one
turn leaves the other turns alone. Cap itself still signals the whole tree. The macOS
profiles allow a signal to the same sandbox only. A run with no sandbox has no such limit.

On Linux a sandboxed run, in every profile, has no named Unix socket until
hgl-ai#3096, neither the login's nor one of its own. Otherwise it could ask the
user's systemd or another daemon to start a process outside the sandbox and the
cap (hgl-ai#3001). A seccomp filter refuses `socket(AF_UNIX)`, datagram
`socketpair` and `io_uring_setup` with an error. Stream and seqpacket pairs and
the network stay, except in `source`. Where the filter cannot be installed, the
command does not start. The filter does not stop a command from using a socket
it was given, so the command inherits standard input, output and error and no
other descriptor. A caller must not give it a datagram or listening Unix socket
as one of those. The command enters its scope first; the hidden `cap-step` then
applies the sandbox and becomes the command. A cap inside a sandboxed run cannot
reach systemd, so it uses `rlimit`: its size is then also an address-space limit
on each process, which can refuse a program that a scope would run. Pass
`--no-address-limit` for a program that reserves far more than it uses. The
outer scope still holds the whole tree.

The filter closes named sockets only. In every profile that has loopback or the
network, so all but `source`, a run reaches any TCP service it can connect to, also
one that runs outside its sandbox and cap. What such an outside service starts is
outside them too; a server that the run starts itself stays inside with its children.
That is accepted (hgl-ai#3894) and left to the operator: run no service on such a host
that starts what a client names. The builder's rule is the case of a compiler cache server
([Compiler cache](../builder/docs/cache.md#compiler-cache)). On macOS the profiles'
port rules, below, still hold.

`--sockets DIR` gives a sandboxed run on Linux named Unix sockets below that one
directory, which must be a writable one or inside one (hgl-ai#3463). Without the flag
nothing above changes. A filter cannot read an address, so it hands `bind`, `connect`
and each `sendto` with an address to cap, outside the sandbox. Cap copies the address
once, pins the directory and the socket, checks that they are below `DIR` and makes the
call itself on the run's socket. The run cannot change what was checked. A path that
leads out, a link to a socket and an abstract name are refused. Calls on network sockets
are made the same way, unchecked. In such a run:

- `sendmsg` and `sendmmsg` are refused on every socket, since their address is out of
  the filter's reach. The C library's resolver uses `sendmmsg`: names outside
  `/etc/hosts` may not resolve.
- 32-bit programs still have no named socket, and `bind`, `connect` and `sendto` are
  refused to them on every socket, network ones included: cap serves native calls only.
- `SO_PASSCRED` and `SO_PASSPIDFD` can be turned on only for a Unix socket that has a
  name. For an unnamed one the kernel would pick an abstract name.
- `getsockname` of a bound socket gives the last part of its path, and the peer of a
  connection sees cap's process number.
- A cap inside it can start no run that asks, and no `source` run.
- A call that waits, such as a `connect` to a full listener, holds a thread of cap and up
  to the socket's send buffer, outside the run's memory limit. `socket_calls` (128) in
  `[cap]` of the host file is how many cap holds at once. One more fails with `EAGAIN`,
  and the `text` of the result gives the count of such calls and the value in force. The
  file is read at the start and again whenever the known limit is reached, so a lower
  value holds in a running run only from then on. A bad value keeps the last good one.

The flag needs Linux 6.9. On an older kernel the command does not start.

The directory should be new and the run's own: a socket that another process put there
can be reached. A move within the run's writable directories can bring one there too.

`--terminal` lets a sandboxed run on Linux open a pseudo-terminal, as a debugger does for
the program it starts (hgl-ai#3633). It grants reading and writing `/dev/ptmx` and what is
below `/dev/pts`, without listing it, and not `/dev/tty`. Landlock cannot limit this to the
run's own terminal: **the run reaches every terminal of its account**, and can read what is
typed there and write to it. So nobody should log in as the tester's account while such a
step runs. Other accounts' terminals stay closed by their file mode. `source` and `fetch`
refuse the flag. On macOS it adds no terminal rights, since the other profiles have them
already. Alone it selects the `seat` sandbox there too.

On Linux a seat's resolved host file (an explicit `--host-file`, `HGL_AI_HOST_FILE`,
or the default) is copied at turn start into a private per-run read-only file
granted in the sandbox, and the child gets `HGL_AI_HOST_FILE` (and any explicit
`--host-file` flag) pointing at that snapshot. Cap adds no Landlock grant for the
live host file itself (it stays readable only if another grant such as `--cwd` or
`--readable` covers its directory), so replacing `host.toml` atomically never breaks
a running turn. Snapshotting requires a regular file of at most 4 MiB and refuses
to start if the snapshot directory (under `TMPDIR`) overlaps any writable grant.

On macOS, roles can set `HGL_AI_RUN_GROUPS` to the absolute path of the
task’s `.run.groups` file. Cap checks the sibling `.run.lock` against
`HGL_AI_RUN` and takes `.run.register` exclusively without waiting. Before
exec, the new session leader adds its group alongside the supervisor’s.
A busy lock, stale record or failed update stops the launch. The command
receives no groups variable or sandbox grant for the record.

macOS uses Seatbelt and a per-run process marker. The child gets private
scratch and, except for `seat-agy run`, a temporary home. Seat adaptors receive the granted
host file through `HGL_AI_HOST_FILE`. Build and test allow loopback except
outbound TCP to SSH and the default egress proxy port (3128). The Seatbelt
fetch profile also denies `.git`, after every grant, and uses a private writable cache.
Seatbelt profiles cannot nest. When already confined, cap refuses a new
profile or writable grant before starting the command.
Every profile denies the keychains and the start of `/usr/bin/security`. Under seat-claude's
profile, `security add-generic-password` opened a dialog on the screen and waited, for an
account without a login keychain (hgl-ai#6561). It was not reproduced under cap's profiles.

On macOS cap adds the single-user rules (`profiles/single-user.sb`, for a seat also
`single-user-seat.sb`) to every profile when `single-user` in its `HOME` is a directory,
which only the single-user install makes (hgl-ai#5423). It adds none only when that `HOME`
is there and has no such entry. No `HOME`, one that cannot be read, or a `single-user`
that is a link or a file is an error, and the command does not start. The rules deny
`/bin/launchctl`, the account's preferences and all process information. A seat then
connects on loopback to one port only: that of `HGL_AI_NOTE_ENDPOINT`, its turn's bridge,
or 443 without it. An endpoint that is not a loopback address is an error.

No profile grants the account's own Darwin temporary directory. A compiler run in one
step from source to program keeps its intermediate objects in `TMPDIR`, if it is the real
one of Xcode or the Command Line Tools. `/usr/bin/cc` and Apple's other starters of that
kind set `TMPDIR` back to the account's directory, so there such a run is refused
(hgl-ai#6440). The builder and the tester put the real tools before `/usr/bin` on `PATH`.
For the seat profiles, `implementor` and the like, cap does so itself and sets
`SDKROOT` unless the caller has (hgl-ai#7300). It takes the directory of `DEVELOPER_DIR`,
else the one that `xcode-select` chose, else Apple's default. It grants nothing for it: with
its links resolved the directory must be in `/Applications/Xcode.app` or in the system's
`Library/Developer`, which every profile lets a run read. Without such a one, as with an
Xcode of another name, the run starts unchanged. A command that names `/usr/bin/cc`, or a
login shell that puts `/usr/bin` first, still gets Apple's starter.

Cap counts and limits such a run as any other, since it is itself outside the rules. A
plain cap inside the run cannot read its processes. Its result, time limit and stop work as
elsewhere, but its memory limit does not act and it reports no peak: the outer limit holds.
When its command ends it signals what is left of the command's process group. A process
that left the group stays until the outer cap drains the run.

On macOS, while a sandboxed command runs, a process count that a fork or an exit made
incomplete is a lower bound: the memory limit applies to what it saw. Two settings in
`[cap]` of the host file govern such counts. `census_limit` (`"60s"`, `"0"` never) stops
the command that long after its start or its last complete count. `census_retries` (8)
incomplete counts in a row are repeated after 50 ms, the next ones after the ordinary
500 ms. The file is read again at each such count, a bad value keeps the last good ones,
and the error of a stopped command names the values in force.
Once the command itself has exited, its result is lost only when at least eight counts
in a row were incomplete and 15 s have passed since the exit or the last complete count.

A process list that fails is an error, never an empty list, and sends no signal of its
own. While a session drains it is read again for up to 2 s. If the last list fails, so
that it cannot show the processes gone, the wait for the command is an error. So it is
when a process of the session is still there 2 s after KILL.
On Linux with rlimit, while the leader remains alive, cap keeps sending KILL and
holds its share. Every KILL grace period (2 s) it reports the PID, time
since KILL and last inspection error on stderr. A full warning queue
can skip these progress reports.

Run `sh ci/v3-gate.sh cap` from the repository root. The integration tier
checks actual stderr against the schema, releases a blocked child after its
warnings, checks tree shutdown and tries forbidden writes. Scope tests require
user systemd. Set `HGL_AI_OOM_TESTS=1` for v2's optional over-limit cases.
Inside a macOS builder the tests check the generated grants and refusal of
nested launches. The same tests exercise live grants on an unconfined Mac.

`tests.toml` runs `tests/hgl_ai_cap` and `tests/contracts` from the normal pack.
`integration.toml` builds the command tests and the cases that start a process
or read live OS state. Run them with `sh ci/v3-gate.sh --integration cap`.
