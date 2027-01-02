# When a cap starts

On Linux, and on macOS when `shares_dir` is set in `[cap]` of the host file, a cap starts
only when the host can hold it (hgl-ai#3177; from v2's `crates/cap/src/admission.rs` of
hgl-ai#3065). On Linux, shares are abstract Unix sockets whose names match v2's so the
caps of both count together. On macOS, shares and the gate are `flock` lock files in
`shares_dir`; when `shares_dir` is unset, macOS does no host-wide admission.

The sizes of all running caps, of every user, and its own, each counted at
`count_percent`, are at most `total_gib`, and available memory (`MemAvailable` on Linux,
Activity Monitor available memory on macOS) is at least `reserve_gib` plus `start_percent`
of its size, rounded up to a byte.
What other caps hold is never read. Else it waits, outside `--time`, and says for what in
plain lines on stderr. `[cap]` of the host file, read again at each check:

| Key | Default | |
| --- | --- | --- |
| `total_gib` | 400 | what all running caps may hold together, |
| `count_percent` | 40 | each counted at this part of its size, 1 to 100: 99 of 100 turns stay under 40% of their limit |
| `reserve_gib` | 20 | what must be available when a cap starts, beside |
| `start_percent` | 25 | this part of its size |
| `block_for` | `"300s"` | how long a waiting cap keeps later ones from starting; `"0"` not at all |
| `recheck` | `"2s"` | time between two checks, at most: a waiting cap also checks before each report |
| `report_every` | `"1m"` | how often a waiting cap says so, also where `recheck` is longer |
| `slice_wait` | `"1s"` | how long the last processes may take before the cap's slice is left to them |
| `shares_dir` | unset | macOS only: absolute path of the directory for lock-file shares; unset disables admission on macOS |

With room for the cap, it checks again after 50 ms for each older cap still blocking it,
at most `recheck`. If the total or available memory falls short, it waits for `recheck`.
In either case an earlier report brings the check forward. For this adjustment the cap
counts at least 50 ms until the report, even if it is already due.

A cap that can never fit, a host that cannot be read and a signal during the wait end with
status 125 and an error line; nothing ran (`cmd.cap.run.v2`).
A cap inside a cap takes no share: on Linux the outer one's slice, which has its limit,
holds them all. Where the outer one has no slice (including unconfined runs on macOS), the
inner one takes a share at once or is refused (125). In a sandbox it can take none: on
Linux it runs only if its cgroup is in the slice of a cap with a share, else it is refused,
also where some other memory limit holds it; on macOS inside Seatbelt, the outer cap
carries its admission state into the Seatbelt profile (whether it holds a share or
`shares_dir` was unset on the host), so nested caps keep unset behavior when off, run
under the outer share when held (even across `env -i`), and fail closed when confined
without either. A step that the pool of v2's builder admitted (`HGL_AI_STEP_POOLED`) asks
for nothing, as in v2.
