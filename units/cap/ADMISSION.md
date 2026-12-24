# When a cap starts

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
status 125 and an error line; nothing ran (`cmd.cap.run.v2`).
A cap inside a cap takes no share: the outer one's slice, which has its limit, holds them
all. Where the outer one has no slice, the inner one takes a share at once or is refused
(125). In a sandbox it can take none, so there it is refused. One in a sandbox that cannot
tell its outer cap, as after `env -i`, runs only in a scope with a memory limit, which then
holds it. A step that the pool of v2's builder admitted (`HGL_AI_STEP_POOLED`) asks for
nothing, as in v2.
