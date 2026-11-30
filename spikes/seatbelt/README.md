# Seatbelt spike profiles

Profiles for the macOS Seatbelt spike (hgl-ai#404). Parsed and run on macOS
27.2 by `sandbox-exec`; the results are in the issue, one comment per section.
Nothing in the product uses them.

A profile is assembled from parts, in this order:

1. `common.sb`: deny by default, then what any process needs.
2. One role: `role-builder-step.sb` or `role-seat.sb`.
3. Generated: read-only toolchain roots from `HGL_SB_TOOLS`.
4. One network part: `net-local.sb`, `net-proxy.sb` or `net-seat.sb`.
5. `deny-last.sb`: the denials no earlier part may override.

`run-sandboxed.sh ROLE NET -- COMMAND...` assembles the parts and starts
`/usr/bin/sandbox-exec`. Every path comes in as a parameter, so no profile
names a user, a home or a host. The command gets its own `HOME`.

Things the checks showed (details in hgl-ai#404):

- Test every deny. Under deny-default, a later `(deny ... (remote ip
  "localhost:22"))` does not override an earlier `remote ip` allow; `remote
  tcp` does. Host filters other than `*` and `localhost` do not parse.
- No sandboxed process can exec a setuid binary (`ps`, `sudo`), whatever the
  profile says. List processes with libproc, not `ps`.
- `sandbox-exec -n NAME` (the built-in profiles) is SIGKILLed on this macOS.
- Denials are logged only where an admin can read them. `sbcheck.c` is a
  doctor probe without side effects: `cc -o sbcheck sbcheck.c`, run it through
  the launcher with canary paths as arguments; exit 0 means sandboxed, the
  canaries unreadable and `lsopen` denied.
