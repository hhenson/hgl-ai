# Seatbelt spike profiles

Drafts for the macOS Seatbelt spike. Written from documentation and reasoning;
not yet parsed by `sandbox-exec`. Nothing in the product uses them.

A profile is assembled from parts, in this order (the last matching rule wins):

1. `common.sb`: deny by default, then what any process needs.
2. One role: `role-builder-step.sb` or `role-seat.sb`.
3. One network part: `net-local.sb`, `net-proxy.sb` or `net-seat.sb`.
4. `deny-last.sb`: the denials no earlier part may override.

`run-sandboxed.sh ROLE NET -- COMMAND...` assembles the parts and starts
`/usr/bin/sandbox-exec`. Every path comes in as a parameter, so no profile
names a user, a home or a host. Parameters must be real paths (`/private/tmp`,
not `/tmp`).
