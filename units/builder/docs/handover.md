# Start, standby, handover and stop

`serve` holds `builder.lock` in its `root` for as long as it takes work. It sends
its `up` and answers `health` at once (#5257): while it holds `builder.lock` and ends
the commands that were left and reads the state, its `starting` check says `reads the
working copies`, it gives any other request back and takes no event, and its `executor`
check replaces that once startup finishes and it takes work. It does not wait for tree's
list of the checkouts, which can take minutes: it gives its sign of life and accepts
requests meanwhile. The accepted builds stay queued until that list has come, the checkouts
of ended builds are freed, and the builder has checked the saved ends of tasks (#6569).
If an end still needs cleanup, only builds that need that checkout stay queued for it.
This includes a failed read of the saved end and a place where another process of the host
still builds. The builder retries both after `look_retry`. No landing removes a place
before that list. A list that fails is asked
for again after `look_retry`. Another
`serve` with that `root` is a standby (#4090): it sends its `up` and answers `health`,
whose `standby` check says so, and touches nothing of the lane. It gives any other
request back, for the other builder or for itself later, and takes no event. Once the
other takes no more work, or has ended in any way, the standby takes the lock and starts as
any `serve` does: it reports `starting` while it ends the commands that were left, and then
runs the builds that are still queued (#3229). A signal ends a standby at once. A standby
reads its waits again as any builder does, with the last good ones for a bad table, but
shows none on the hub.

The first SIGTERM or SIGINT does what `handover` does, but writes no control record: no
queued build starts, those that run finish, and then `serve` ends with exit 0. A
second signal ends the builds that run as not run (`ended`), also after a handover.
Queued builds stay queued through both. A signal during a start waits for that start. A
start that fails has begun no build.
The service manager must signal the builder alone and give it that time: with systemd
`KillMode=mixed` and a long `TimeoutStopSec`. Else systemd also signals each cap, which
ends its step, and kills what is left after 90 seconds.

A builder holds a file in `live` of its `root` for itself, and one for each build that it
runs: from before the record says `running` until the result is published and the checkout
is free. A builder that starts and finds such a file held by another process leaves that
build alone. It does not end, start or free it, and counts its place and its checkout as
taken. Once the file is free it does for that build what a start does. If the other process
is gone without letting the file go, it first ends the commands that were left. On Linux
both have the same roots, so no build starts until those commands are ended. If one is not
proven gone and may write there, the builder also waits for its running builds and then takes
new roots. A builder that loses its hold on the owner document starts no build any more while
others finish theirs.

So **the new builder builds while the old one finishes** (#4955). After a stop or a handover
the old one lets `builder.lock` go once it answers no request any more, no queued build can
still start in it, and its work on landings, artifacts and left checkouts has stopped. From
then on it works only for the builds whose files it holds, and a new owner document cancels
none of them. Until then it does, as such an owner has another `root` or another machine.
One that takes the record of such a build still ends it.
After a second signal the old one does not wait to get that far: if a build is still between
the queue and its start, or a landing or the end of a build that no job has is under way, it
keeps the lock until it exits. In no case does it let the lock go while a removal of a checkout
or a recipe activation still works in one.
`resources.concurrency` counts the builds of both, so a host with one place starts its next
build only when the old one's has ended. A build of the old one that waited for another's
result and gets none goes back to the queue for the new one.

The new builder answers for the old one's builds. It reads their logs and artifacts from the
`root`. For an `end` it writes `doc.builder.end.<build>` and waits: the old builder watches
that document, ends the build and writes its result. Its `by` names the build of a newer
landing, where that is why, and a later `end` leaves it there. If the build went back to the queue
meanwhile, the new one ends it. Whoever ends the build deletes the document after that. A
queued build with such a document ends in place of its start, and a start deletes those of
builds that have ended. The operator's `end` of an author's build writes its `reason` there too
([Shares](shares.md#no-place-for-an-authors-build)).

- **With `remote` set the builder must not roll by itself.** The remote obeys only the newest
  start, so the old builder keeps `builder.lock` until its last build has ended. From the
  signal until then the host starts no other build.
- **Roll to a version from before #4955 only when nothing runs on the host.** Such a builder
  does not know the files in `live`, and ends the builds that a newer one still finishes as
  not run. A roll that the helper takes back before the old builder got its signal is no such
  case: that one still has `builder.lock`.

A start takes over each pending build record of its host by writing its
owner revision (`owner`) in it. After that a former builder of the host
cannot write the record. A build that the former builder still accepts goes
to the new one, woken by `doc.builder.late.<host>`. The former builder
accepts it only once that wake is written. The same wake has the new one
free each checkout that tree still lists for an ended build, as does every
start. A successor on another machine cannot see such a checkout, so the
former builder also tries again every `waits.kept_retry`. Its stop waits for
that, except where a command may still write there or a try has passed its
limit and still runs. It does not wait for the
checkout of a remote root that has a new owner: that one frees it.
