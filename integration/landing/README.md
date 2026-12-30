# Landing integration test

`sh integration/landing/run.sh` builds the lander, the forge and the tester
programs and runs one test (hgl-ai#3358, hgl-ai#3614): the first two land tasks on a
live Forgejo and hub, in three runs one after the other. It needs cargo, git, tar, sqlite3, forgejo and
nats-server on `PATH`, and Linux. It starts its own servers and needs no credential.

It is an integration test of two units, so it is in neither unit's suite and
not in the `v3` step of every build. The periodic tier runs it (hgl-ai#3362).
The root `integration.toml` builds and runs the rehearsal. Its `packed.toml`
runs the programs and contracts from an extracted pack. The test lays out the pack, below a long path with a space and a quote, and the tester's own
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

The first run has the settings as they are by default, and v1 marks. It covers, in order:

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

The other two runs have `[lander] write_scoped = true` (hgl-ai#7138), each with new
servers:

| Run | Repository | Mark | Also set |
| --- | --- | --- | --- |
| `Units` | two units, each with its gate | v7 `units`, a train of one | `train_repositories` of the lander, `unit_train_repositories` and `judge_repository` of the receiver |
| `Repository` | one gate, `repository` | v6 | |

The receiver has `landing_settings` in every run. For both marks it compares them with the
mark and checks the risk record. Of the gate it checks:

- v7 `units`: the records of the build and the run, their events, and that their steps are
  those of the units' recipes, which it reads itself.
- v6: the merge's `tests.toml` and the records of the build and the run. It does not
  rebuild the steps from `recipe.toml`: it does so only for a kept compile gate, which is
  not played here.

Each of the two runs lands two tasks and has a third refused. The barrier, a hook before
the receiver, holds the first push of each while something is stored in the hub:

1. A turn of another task of the same repository. The first attempt moves `main` and the
   mark, whose bound on the turns is before that turn.
2. A turn of the task's own reviewer. Neither ref moves, and the lander counts the refusal
   by the place. The next attempt lands.
3. A turn that cannot be read. Neither ref moves, and the refusal names the place. The run
   ends here, as the lander gets no further either.

After a refusal the lander first pushes a fence, which moves the mark alone. The barrier
holds that too, in the first run as well, while the test compares both refs with where they
were before the refused push.

Not covered: a train of two or more, v7 `repository`, a kept compile gate, and
later events other than turns.

The settings have one `[[forge.ready]]` row for the repository and a gate row for each
gate. They are written before the programs start. No other program starts again. One
that ends fails the test; the adaptor's end is seen as a hang.

It waits on events. `LANDING_GUARD` (default 780) is the number of seconds for all three
runs together, after which the one under way is stopped. It is below the 15 minutes of the
step, so that the logs are still printed. A failed run prints the
programs' logs. A hung one prints also their health and the mark, or which server is
not up yet.
