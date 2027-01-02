## What a pending record states

`doc.builder.build.<id>` says where the build is, also for a build without a
task. Nothing acts on these fields. A write of them that fails ends no build,
and the next one makes it good.

- **Queued and waiting:** `reason` says for what, in words: the checkout, a
  place on the host, recipe activation, a build that replaces an input of a release, or the end of
  a drain. `queue_position` is its place among the waiting builds of its host.
  Those whose checkout is free come first, by their `rank` in
  [the order of builds](../../../design/v3/hosts.md#order), with the defaults and
  settings of today in [Until it is built](../../../design/v3/hosts.md#until-it-is-built).
  Those that wait for a checkout follow: across different checkouts they keep
  the order asked, while those waiting for the same checkout are ranked by their
  `rank` in the configured order of builds. A build that starts at once states
  neither.
- **Without the list of builds:** a start that cannot read it whole waits and reads it again
  after `waits.result_retry`, queued or running. `reason` says whether the hub answered, and
  a running build has the phase `read: list of builds`. A release that chooses
  its packages keeps the phase of that part. A stop ends the wait. So does
  `waits.author_wait` while an author's build has no place, and the build's limit after.
- **Running:** `steps` has a row for each step that started, ended or was left
  out, with its `selection`, `trigger_skip` or `reason`. `total_steps` counts
  only the steps that this build runs, with the packing. `usual_ms` is the
  median time of the passes of this unit on this host with the same recipe,
  stated before the first step. It is absent where there is none. Until the
  recipe is known the limit uses passes across recipes, or 15 minutes without
  history. `phase` and `progress_at` track preparation and step transitions
  through cleanup. While a build prepares, `phase` names the part, as in
  `prepare: checkout`, `prepare: 12 members of the group` and `prepare: plan`.
  After a minute `build status` shows `no progress for N min`.
  Host beats and repeated admission readings do not count as progress.
- **Ended:** `total_steps` counts all rows, those left out too, as the lander
  and deploy check. A build that a restart stopped states no total, and its
  running steps are `stopped`.

Expiry ends the build as a host fault (`evt.builder.not_run`), eligible for
the coordinator's automatic retry. The slot is free. The checkout stays
reserved until its writer returns and the executor proves its commands gone.
A queued build of the same change waits for that checkout, but no longer than
`build_limit` (15 minutes at zero) from the end of the last build that had it,
also where a former builder process still holds that build.
Then it ends as a host fault too, and its reason names that build. The
coordinator tries again a few times and then tells the controller once. Builds
of main wait on, as nobody asks again for a landed artifact that was not run.
See [Past a stall](../README.md#past-a-stall).
A stopped cap gets TERM and CONT, then KILL after `cap_grace` if still there.
The writer keeps the live build lock through shutdown. Each cleanup attempt
outside the build gets its own `build_limit` (15 minutes at zero). An expired
attempt leaves the checkout for a later sweep. Remote uploads use a unique
staging file outside the checkout. Only a recorded move after a successful
transfer writes to the checkout. An interrupted transfer can leave its
private `upload-<nonce>` file on the remote.

The overall limit pauses while the build waits for a resource lock or for
step admission with no step running. Time spent reporting progress counts.
A follower that gives back its checkout and place waits for its leader with
the limit paused. It resumes with the time already spent still counted. A
new recipe uses the unit's earlier passes until it has history of its own.
