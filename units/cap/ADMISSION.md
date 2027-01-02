# When a cap starts

On Linux, and on macOS when `shares_dir` is set in `[cap]` of the host file, a cap starts
only when the host can hold it (hgl-ai#3177; from v2's `crates/cap/src/admission.rs` of
hgl-ai#3065). On Linux, new (v2) shares are abstract Unix sockets under `hgl-ai-cap2/`,
and new caps also read legacy `hgl-ai-cap/` shares during a roll. On macOS, new shares are
`.share` `flock` lock files in `shares_dir`, and new caps also read legacy `.lock` shares
while sharing `gate.lock`; when `shares_dir` is unset, macOS does no host-wide admission.

Two counting rules are available under `[cap] count`:

- **`count = "size"` (default)**: the sizes of all running caps, of every user, and its
  own, each counted at `count_percent`, are at most `total_gib`, and available memory
  (`MemAvailable` on Linux, Activity Monitor available memory on macOS) is at least
  `reserve_gib` plus `start_percent` of its size, rounded up to a byte. Waiting caps start
  oldest first, holding later ones back for `block_for`.
- **`count = "held"`**: a run has a limit (`SIZE`) and an expectation (`--expect`, else
  `count_percent` of `SIZE`, capped at `SIZE`). Each running cap counts what it holds now
  (or its full expectation before its first sample), plus `growth_percent` of all running
  caps' remaining growth and at least `growth_largest_percent` of the largest single
  remaining growth. A cap starts when that count plus its expectation is at most
  `min(total_gib, RAM - reserve_gib)`, and available memory less `reserve_gib` less
  held-back regrowth (and unsampled expectations) is at least its expectation. Alone on
  the host (no running caps), a cap starts with `alone_percent` of its expectation
  available beyond `reserve_gib`, and ends 125 after `alone_wait` without that. Order is
  lower `--rank` first, then oldest, holding later ones back for `block_for`; runs
  expecting at most `small_mib` skip the wait line. A run that grows past its expectation
  goes on and counts what it holds (only `SIZE` stops it). Unknown future share versions
  and legacy v1 shares count at their whole limit.

Running shares sample and publish what they hold (excluding reclaimable page cache)
whenever it moves by `held_step_mib`, and report their peak in `held_peak_bytes`.
`hgl-ai cap health` reports both the `size` and `held` sums side by side in its `shares`
check before and after switching `count`. Else a cap waits, outside `--time`, and emits
`{"cap":"waiting"}` records on stderr (`cmd.cap.run.v3`). `[cap]` of the host file, read
again at each check:

| Key | Default | |
| --- | --- | --- |
| `count` | `"size"` | counting rule: `"size"` (legacy) or `"held"` |
| `total_gib` | 400 | what all running caps may hold together (`min(total_gib, RAM - reserve_gib)` under `"held"`) |
| `count_percent` | 40 | share of `SIZE` counted under `"size"`, and default expectation when `--expect` is omitted (1 to 100) |
| `reserve_gib` | 20 | what must stay available when a cap starts |
| `start_percent` | 25 | under `"size"`, additional share of `SIZE` that must be available |
| `growth_percent` | 25 | under `"held"`, share of running caps' remaining growth held back (0 to 100) |
| `growth_largest_percent` | 100 | under `"held"`, minimum share of the largest single remaining growth held back (0 to 100) |
| `small_mib` | 1024 | under `"held"`, expectation ceiling in MiB that skips the wait line (`0` disables) |
| `alone_percent` | 50 | under `"held"`, share of expectation available beyond `reserve_gib` to start alone (1 to 100) |
| `alone_wait` | `"30m"` | under `"held"`, how long a cap waits alone for available memory before ending 125 |
| `block_for` | `"300s"` | how long a waiting cap keeps later ones from starting; `"0"` not at all |
| `recheck` | `"2s"` | time between two checks, at most: a waiting cap also checks before each report |
| `report_every` | `"1m"` | how often a waiting cap says so, also where `recheck` is longer |
| `slice_wait` | `"1s"` | how long the last processes may take before the cap's slice is left to them |
| `held_step_mib` | 64 | MiB held memory must move before a running share updates its name |
| `shares_dir` | unset | macOS only: absolute path of the directory for lock-file shares; unset disables admission on macOS |

With room for the cap, it checks again after 50 ms for each cap ahead still blocking it,
at most `recheck`. If the total or available memory falls short, it waits for `recheck`.
In either case an earlier report (or the `alone_wait` deadline under `"held"`) brings the
check forward. For this adjustment the cap counts at least 50 ms until the report or
deadline, even if it is already due.

A cap refused by the admission rule (never fits, `alone_wait` expired, loose cap with no
room, or confined sandbox with no outer share) ends with status 125 and a
`{"cap":"result","admitted":false}` line; a host that cannot be read or a signal during
the wait ends with status 125 and an error line (`cmd.cap.run.v3`).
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
