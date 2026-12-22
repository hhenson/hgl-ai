# Landing integration test

`sh integration/landing/run.sh` builds the lander and the forge programs and
runs one test (hgl-ai#3358): the two land a change on a live Forgejo and hub.
It needs cargo, git, sqlite3, forgejo and nats-server on `PATH`, and Linux. It
starts its own servers and needs no credential.

It is an integration test of two units, so it is in neither unit's suite and
not in the `v3` step of every build. The periodic tier runs it (hgl-ai#3362).

**Real:** `hgl-ai-lander serve`, `hgl-ai-forge` as the adaptor and as the hook of
Forgejo's repository, installed as `units/forge/README.md` says, Forgejo with
its webhook and a protected `main`, the hub with the rights of `contracts/`.

**Played:** the coordinator's ask, the bridge's Ready, turn and review, the
builder, the tester and the rules. The second host is a bare repository.
Nothing between the lander and the receiver is played.

**Stand-in:** the adaptor does not publish `pull-request-read` yet, so the test
does, as `forge` (hgl-ai#3378). Remove it with that fix.

**Known failure:** until hgl-ai#3377 is fixed, a run can hang on `PR comparison
lacks the task binding`. That is the lander's fault, not the test's.

The test covers, in order:

1. The lander's fence passes the receiver.
2. An event is stored between the lander's last read and the receiver's check.
   The receiver refuses both refs, and the lander counts the refusal by the place.
3. The next attempt moves `main` and the mark, and `evt.lander.landed` follows.

It waits on events. `LANDING_GUARD` (default 600) is the number of seconds
after which a hung run is stopped. A failed run prints the programs' logs, and a
hung one their health and the mark.
