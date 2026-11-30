# Single-user mode probe (spike, macOS)

For hgl-ai#404 section 9: can the stack run under the owner's own uid on a
Mac, with the Seatbelt profile as the only boundary? Nothing in the product
uses these files.

The owner runs `probe-macos.sh` as themselves, without root. It starts the
role profiles from `../seatbelt`, with `single-user.sb` appended, and runs
every probe twice: once outside the profile as a baseline, once inside. It
prints PASS, FAIL or SKIP per probe, never file content or a value, and
removes its canaries and scratch on exit. The script's header lists what it
touches.

`inner.sh` runs the probes; `lib.sh` builds the list and judges the results.

Validation: not yet run on macOS. Only the script's flow was exercised, on
Linux, with a stand-in for `sandbox-exec`.
