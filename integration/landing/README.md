# Landing integration test

`sh integration/landing/run.sh` builds the lander, the forge and the tester
programs and runs one test (hgl-ai#3358, hgl-ai#3614): the first two land two tasks
of two units on a live Forgejo and hub. It needs cargo, git, tar, sqlite3, forgejo and
nats-server on `PATH`, and Linux. It starts its own servers and needs no credential.

It is an integration test of two units, so it is in neither unit's suite and
not in the `v3` step of every build. The periodic tier runs it (hgl-ai#3362).
In v3 it is the release test of the unit `repository`: the root `recipe.toml`
packs the test, the two programs and each `contracts/*/hub.toml`, and
`tests.toml` runs them without a checkout. `run.sh` runs that same step: the test lays
out such a pack, below a long path with a space and a quote, and the tester's own
launcher starts it (hgl-ai#3591). The hub's side of the tester and the confinement by
`cap` are not in it.

**Real:** `hgl-ai-lander serve`, `hgl-ai-forge` as the adaptor and as the hook of
Forgejo's repository, installed as `units/forge/README.md` says, Forgejo with
its webhook and a protected `main`, the hub with the rights of `contracts/`.

**Played:** the coordinator's ask, the pull request's tier label (`tier-2`, which the
adaptor sets on the coordinator's decision, hgl-ai#3382), the bridge's record of each
worker (`doc.bridge.seat`, which a bind by the coordinator causes), its Ready, turn and
review, the builder, the tester and the rules. The second host is a bare repository.
Nothing between the lander and the receiver is played.

The test covers, in order:

1. The lander's fence passes the receiver.
2. An event is stored between the lander's last read and the receiver's check.
   The receiver refuses both refs, and the lander counts the refusal by the place.
3. The next attempt moves `main` and the mark, and `evt.lander.landed` follows. Then
   the second host's `main` moves to the same merge (hgl-ai#4511). The adaptor closes
   the issue and the pull request, which has two comments: the review's receipt, there
   before the ask (hgl-ai#3767), and one with the landed commit (hgl-ai#3695).
4. A second task, of the other unit, gets its issue, branch and worker only now. It
   gets its pull request, its own unit's gate and its landing too. The adaptor is
   stopped while the lander pushes. Started again, it closes both before it serves,
   and does not report the issue as open.

The settings have one `[[forge.ready]]` row for the repository and a gate row for each
unit. They are written before the programs start. No other program starts again. One
that ends fails the test; the adaptor's end is seen as a hang.

It waits on events. `LANDING_GUARD` (default 600) is the number of seconds, from
before the servers start, after which a hung run is stopped. A failed run prints the
programs' logs. A hung one prints also their health and the mark, or which server is
not up yet.
