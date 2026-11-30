# Single-user mode probes (spike)

For hgl-ai#404 (macOS) and hgl-ai#386 (Linux): can the stack run under the
owner's own uid, with the sandbox as the only boundary? Nothing in the product
uses these files.

The owner runs one script per platform, as themselves, without root:

- `probe-macos.sh`: the Seatbelt role profiles from `../seatbelt`, plus
  `single-user.sb`.
- `probe-linux.sh`: rootless Podman, and bubblewrap with and without the
  network. `probe-linux.sh selftest` runs the probes in a sandbox that hides
  nothing, to show that they can fail.

Each script runs every probe twice: once outside the sandbox as a baseline,
once inside. It prints PASS, FAIL or SKIP per probe, never file content or a
value, and removes its canaries and scratch on exit. The header of each script
lists what it touches.

`inner.sh` runs the probes; `lib.sh` builds the list and judges the results;
`helper.pl` holds the Linux socket and process probes.

Validation: `probe-linux.sh` was run on Ubuntu 26.04 (Podman 5.7.0, bubblewrap
0.11.1) as a service user with a desktop session. `probe-macos.sh` and
`single-user.sb` have not run on macOS; only the script's flow was exercised,
on Linux, with a stand-in for `sandbox-exec`.
