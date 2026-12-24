# cap

Moved from v2 at `96f595fd1f04a002f9e6fa3b825232375ef8ba10` (#2404).
The supervisor, process table, container and file limits come from `crates/cap`.
The CLI comes from `crates/hgl-ai`, size formatting from `crates/output`, and
macOS profile assembly from `crates/seatbelt` and `crates/seats/src/seatbelt.rs`.
The builder keeps the remote helper, fetch and cache layout. There is no hub client.

```
hgl-ai cap SIZE [--time DUR] [--kill-after DUR] [--no-address-limit]
    [--soft SIZE] [--soft-time DUR] [--profile NAME] [--writable DIR]...
    [--readable DIR]... [--sockets DIR] -- CMD...
```

`cmd.cap.run.v1` uses stderr. Each soft threshold emits one JSON warning.
A run ends with one JSON result including the command status, limit flags
and measured peak when available. A launch or usage error ends with an error
line instead. The child inherits stdin, stdout and stderr.

On Linux a cap starts only when the host can hold it (hgl-ai#3177; from v2's
`crates/cap/src/admission.rs` of hgl-ai#3065, whose names it shares, so the caps of both
count together). The sizes of all running caps, of every user, and its own are at most
`total_gib`, and `MemAvailable` is at least `reserve_gib` plus `start_percent` of its size.
What other caps hold is never read. Else it waits, outside `--time`, and says for what in
plain lines on stderr. `[cap]` of the host file, read again at each check:

| Key | Default | |
| --- | --- | --- |
| `total_gib` | 400 | what all running caps may ask for together |
| `reserve_gib` | 20 | what must be available when a cap starts, beside |
| `start_percent` | 25 | this part of its size |
| `block_for` | `"300s"` | how long a waiting cap keeps later ones from starting; `"0"` not at all |
| `recheck` | `"2s"` | time between two checks |
| `report_every` | `"1m"` | how often a waiting cap says so |
| `slice_wait` | `"1s"` | how long the last processes may take before the cap's slice is left to them |

A cap that can never fit, a host that cannot be read and a signal during the wait end with
status 125 and an error line; nothing ran. `cmd.cap.run.v1` does not know that status yet.
A cap inside a cap takes no share: the outer one's slice, which has its limit, holds them
all. Where the outer one has no slice, the inner one takes a share at once or is refused
(125). In a sandbox it can take none, so there it is refused. One in a sandbox that cannot
tell its outer cap, as after `env -i`, runs: the outer cap still holds and stops its tree.

With no profile and no directory the run is unsandboxed.
Profiles are `seat`, `implementor`, `reviewer`, `test-writer`, `debugger`,
`build`, `test`, `fetch` and `source`. Directories alone select `seat`.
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

`--readable` grants a directory to read and never write, in every profile. A
readable directory that is or is inside a writable one is refused. A step may
write a build directory inside its readable source. For fetch each readable
directory is a checkout, and no writable grant may overlap it. A writable
directory is writable wherever it stands. Neither flag accepts a link.
Directories are compared by identity, not by name. Linux grants the ones it
compared, even if a parent is replaced meanwhile.

`source` is for the listing and extraction of a recipe source (hgl-ai#3097). The
caller names the run directory with `--writable`. The run writes there and in its
private scratch only, reads nothing else of a home, and has no network, loopback
included: on Linux the filter below refuses `socket` and `socketpair` for every
family, so `--sockets` is refused, and on macOS Seatbelt denies `network*`. The
memory and time limits are those of any run.

Linux requires Landlock ABI 3 for filesystem grants. It grants read access
to the resolver file even when the system keeps it outside `/etc`.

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
([Compiler cache](../builder/README.md#compiler-cache)). On macOS the profiles'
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
- 32-bit programs still have no named socket.
- `getsockname` of a bound socket gives the last part of its path, and the peer of a
  connection sees cap's process number.
- A cap inside it can start no run that asks.

The directory should be new and the run's own: a socket that another process put there
can be reached. A move within the run's writable directories can bring one there too.

On Linux a seat's explicit `--host-file` is the one host file granted, and the
child gets `HGL_AI_HOST_FILE` naming it, so a command the seat runs reads the same
file. The default stays denied. Without the flag the environment is unchanged.

macOS uses Seatbelt and a per-run process marker. The child gets private
scratch and, except for `seat-agy run`, a temporary home. Seat adaptors receive the granted
host file through `HGL_AI_HOST_FILE`. Build and test allow loopback except
outbound TCP to SSH and the default egress proxy port (3128). The Seatbelt
fetch profile also denies `.git`, after every grant, and uses a private writable cache.
Seatbelt profiles cannot nest. When already confined, cap refuses a new
profile or writable grant before starting the command.

On macOS, while a sandboxed command runs, a process count that a fork or an exit made
incomplete is a lower bound: the memory limit applies to what it saw. Two settings in
`[cap]` of the host file govern such counts. `census_limit` (`"60s"`, `"0"` never) stops
the command that long after its start or its last complete count. `census_retries` (8)
incomplete counts in a row are repeated after 50 ms, the next ones after the ordinary
500 ms. The file is read again at each such count, a bad value keeps the last good ones,
and the error of a stopped command names the values in force.

Run `sh ci/v3-gate.sh cap` from the repository root. The integration tier
checks actual stderr against the schema, releases a blocked child after its
warnings, checks tree shutdown and tries forbidden writes. Scope tests require
user systemd. Set `HGL_AI_OOM_TESTS=1` for v2's optional over-limit cases.
Inside a macOS builder the tests check the generated grants and refusal of
nested launches. The same tests exercise live grants on an unconfined Mac.

`tests.toml` runs `tests/hgl_ai_cap`, `tests/contracts`, `tests/cap` and
`tests/integration` from an extracted pack, with `bin/hgl-ai` beside `tests/`.
The test programs embed the contracts (`build.rs`) and `unit.toml`, so they need
no checkout or compiler. Library cases that start a process or read live OS state
(the process table, sessions, cgroups or this process's limits) are behind the
integration feature in a module named `integration`: the unit and integration
steps select them by it.
