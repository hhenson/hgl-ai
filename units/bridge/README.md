# bridge

Slices 1 and 2 (#2489) of #2407. Source is v2 at `9176d7662c1a0b140d9fd489eb2748e4d367b543`, including #2376.

## The program

`hgl-ai-bridge [serve]` serves this host's seats (`src/program.rs`).
`hgl-ai bridge override`, `bridge end` and `bridge status` are the operator's commands
([ways out](#ways-out)). The program reads the host file, `HGL_AI_HOST_FILE` or the kit's default,
and of it `[bridge]`, which install writes (#2412), `[tree] work_root`, `[load]`, on
the hub's host `[hub_store]` (see the load of the machine), and for the check
`repositories` the `clone_url` of `[roles]` and `[tree]` and `[roles] record_repos`:

- `host`, `roles` and `data_dir`, as below;
- `[bridge.hub]`: `url`, and `credential`, the path of the key file of
  `bridge.<host>`;
- `[bridge.logins.<account>]`: `runtime`, `user` and `login_dir`, for the
  account report below.

An unknown key is refused. The staged files are the program, that file, the key,
the `roles` program, and a `seat-<runtime>` on `PATH` for each login's runtime.
`roles` and the adaptors get the program's environment.

The bridge checks with the contracts built into its own program (kit, "The
contracts in the program"), so an old and a new bridge on one host each read their
own. It reads no contracts directory. The key `contracts`, which install still
writes for an older bridge, is accepted and not read.

At its start the bridge raises its own soft limit on open files to what the host allows (`src/nofile.rs`, by the kit's `nofile`; hgl-ai#7576), since each turn that runs has pipes and connections, and each task with such a turn a lock file.
Its first line on standard error names the limit in force, and says so where the raise failed; the service goes on.
On macOS that is the kernel's own ceiling where the soft limit is higher.
Every program that the bridge starts keeps the limit that the bridge was given.

Where the host has no open file or process left (`EMFILE`, `ENFILE`, `EAGAIN`), a turn whose command cannot start waits and makes the whole start again every 10 s, in every kind of seat.
Meanwhile it keeps its notes and its tree and no open file of the failed start, and nothing counts as a failure of the task.
`bridge end turn` ends such a turn too.
A stop gives it back at once, and it does not count as a failure (`src/give_back.rs`): the seat waits again for the replies that its notes ended, and the next bridge runs the notes, a release pass as the Ready that it was.
Such a turn leaves no start and no end on the hub, and a `deliver` that let its note start stands again.
For that a control seat's own turn states its start once its command runs.
The first write is the decision, as `given_back` in the document's turn: a later try, the next bridge or a bind that finds it there carries it through.
The seat waits again from that write on, and a note is open only once every seat waits again for what it answers, since a move of an open note ends such a wait.
The health check `starts` warns while a turn waits so, and names each limit that is reached: for `EMFILE` the bridge's own, with the number in force, for `ENFILE` the host's, for `EAGAIN` that on processes.
Any other cause ends the turn as `failed`, with the reason in `error`.

One bridge serves from a data directory: it holds `bridge.lock` there. One that
starts while another has the lock is a standby (`src/standby.rs`, hgl-ai#4952): it
sends its `up`, tells the service manager that it is ready and answers `health`, whose
`standby` check says so. It takes no seat, note or bind, writes no report and no drain
record, and gives any other request back, which comes again after `return_after_s`.
Once the other has ended, however it ended, the standby takes the lock and starts as
any bridge does, with an `up` of its own again. A signal ends a standby at once with
exit 0, also while it answers `health` or takes over, and a start that then fails ends
it with the error. It does not wait for its last pull, as a kill does not: a request
that the hub gives to that pull comes again only after the hub's acknowledgement wait.
A bridge that was told to stop lets the lock go before its last turns have ended
([The gentle stop](#the-gentle-stop)).

The boot that a bridge states is the machine's, so a restart of the program is not a
new boot, and a stopped drain stays stopped, also where the clock was set in between:
a boot is known by its id, and by its time only where the host or the stored answer
has no id.

SIGTERM or SIGINT ends a bridge with exit 0, once its running turns have ended. A second
signal cuts them short, as a crash does, and the next start recovers them: also exit 0. It
ends with an error, for its service
manager to start it again, when the seat loop or the request service stops or
the hub cannot be reached (exit 10).

`hgl-ai-bridge health` checks what a start needs without the hub: `settings`,
`credential`, `contracts` and `programs`. A running bridge answers
`req.bridge.health` with `seats`, `settings`, `programs`, `load`, `host`, `repositories`
(below), `notes` (the notes that are kept back), `note-readers` (this host's seat and reader counts), `seat-documents` (the seats that their documents hold),
one check for each login and, after a start that wrote the drain record again, `drains`. A missing `roles`
fails; a missing adaptor is a warning, since only its runtime is out.

The bridge asks JetStream to retire a seat's NOTE reader after the seat drains, and retires empty readers when the seat moves or the bridge shuts down.
At startup and daily, a background sweep checks its own seat readers under the seat locks.
The sweep preserves readers with waiting notes until the worker has drained.
Set `per_minute` in `[bridge_note_readers]` to change how many readers the sweep checks each minute.
The default is 50, and the bridge reads the setting again between batches.
A seat that returns before retirement takes effect restores the normal inactivity limit and keeps its reader.
A recreated reader starts with retained notes, and durable note records determine which still need delivery.

`repositories` (`src/repositories.rs`, hgl-ai#6418) warns, here and so in `doctor`, where the
host file has a `clone_url` in neither `[roles]` nor `[tree]`. It also names each repository
whose `main` the seats' Git login cannot read, with the seats that need it: those of the
context layers in the live rules and those of `[roles] record_repos`. It runs
`git ls-remote` as the bridge's own user, under whom `roles` reads them during a turn, every
`repositories_every_s`, once the rules name others, and at the next beat after the host file
does. A forge that is away or has no such repository is reported alike. The check shows no
address and nothing that Git said.

`tests/integration.rs` runs the built program on a live hub with the contracts'
rights, with scripts for `roles` and the seat adaptor. `pack.sh` packs the
program, and the tests with the files that they read.

## Two bridges of one host

Both have the identity `bridge.HOST`, so the hub does not tell them apart. The lock
of a seat does (hgl-ai#4953), for a topic its control seat's. A worker that waits for a
build or a review keeps it, since its inbox stays open. So the locks of all seats are
bytes of one file, `DATA/bridge.seats`, which a bridge opens once (`src/lock.rs`,
hgl-ai#8045):

| Open lock files of a bridge | before | now |
|---|---|---|
| seats: `W` workers and `C` control seats, no turn | `W + C` | 1 |
| trees: `T` tasks with a turn in the tree, of `U` users | `T` | `2T + U` |
| trees: workers that wait | 0 | 0 |

Turns of one task share its files, also where a test or debug worker has a tree of its own.
A user is one reader of the task, or all who write in it.
[Open files of a worker](#open-files-of-a-worker) says who else has one, and how long.
A bridge from before that knows a seat by `DATA/seats/NAME.lock` alone. So a bridge looks
at that file before it takes a seat, and one that leaves takes it for each seat that it
keeps, before it lets `bridge.lock` go. Where it cannot, it keeps `bridge.lock` until its
end.

- Without the lock a bridge only reads the seat: it opens no inbox, recovers no turn, and
  writes and publishes nothing for it. It tries again at each beat, and looks then for
  workers that the other bridge bound. Only a `req.bridge.bind` writes the worker's
  document without it, by its revision; what is to be published then is left in the
  document for the bridge that has the lock. A `ready` or a `seat renew` override is asked
  again until that bridge has it, or the lock is free.
- A build or test wait of a control seat, or of a topic, that the other bridge serves is
  read from its document before a turn starts in the task's tree, and again once the turn
  is written: a wait that came between takes the turn back before its note ends. What of a
  desk's document cannot be read holds no worker.
- A bind that starts a worker's next life waits until the clearing of the last is stated.
- The listing of the trees also names a turn that the other bridge runs. To free a claim
  takes the lock that a role needs, so the tree of a task has a lock between the bridges,
  `DATA/seats/HOST=REPO=ISSUE.lock`. A turn has it from its admission until
  its command has ended and its result is handled, and a claim is freed only under it
  (`claims.rs`).
  The turns and the free share it, also between the bridges, so a turn of one user does not keep the ended claim of another.
  A follow command, a cleanup and a bridge from before this take it alone: every claim waits for them, and they for the last that shares it.
  Beside it are, with the same stem:
  - `.turns.lock`: the bridge that has turns in the tree. The other admits none there.
  - `=read-ROLE.user.lock`, `=read-topic-NAME.user.lock` or `=write.user.lock`: the user's turns, with their IDs in the file. A free has that of its claim's user.
  - `.admits.lock`: shared by an admission while it takes these, and had alone by a free that takes the lock which roles keeps for the task. Then no turn is admitted.

  A free takes that lock of roles only once the claim lock of each turn in the tree names that turn: any other turn can still need the task's.
  A turn that finds it taken is not begun, and its note waits. A topic's close does not take it: one that ends busy runs
  again.
- A request about a turn or a wait of such a seat goes to the host's own mailbox,
  `doc.bridge.run.HOST`. Both read it, and the one that has the lock answers.
- Both write the drain record. The one whose write came second reads it again and decides
  from that, but never on a hold of newer rules than it has read. `stopped` is answered
  only while nobody holds `DATA/bridge.finishing`, the lock of a bridge that ends its
  last turns.

### Open files of a worker

- A worker that waits has no open file of its own: its seat lock is a byte of the one file that
  all seats share. Everything here that acts for the seat shares that lock: also a recovery, a
  retirement of the reader, a bind and an override. Once the bridge leaves, a seat that it
  keeps has its own lock file too.
- The seat lock stays while its inbox is open, a turn or a chore runs, a note is not settled,
  a write may still land, or a check of the worker is under way (`Bound::loosen`). It goes
  once none of these is left and nobody shares it: as the worker is cleared, moves or is let
  go at the gentle stop, and also as a failed step sets the seat aside with nothing in hand.
  A later beat then takes it again.
- With no turn it still protects the inbox: this bridge takes the seat's notes and writes its
  document at any moment. Without it a bridge that ends its last turns beside this one could
  take the seat for a `ready` or a `seat renew`, and both would act for it. So a wait does
  not let it go.
- A turn admitted for a task's tree adds the lock of that tree, `.turns` and its user's, from its admission until its
  result is handled and the result's messages are sent, also between the tries of a start. The
  other turns there share it. A turn with no such tree has none. To free a claim shares the
  tree's lock too, until that is done, and has its user's alone, and `.admits` where it needs that.
- A turn whose command has started adds the socket of its endpoint and its request file, both
  until its result is handled, and two pipes, which close with the command. It also adds the
  connections to the endpoint: one whose request is being answered as the command ends stays
  until that is done, before the result is handled. Between the tries of a start none of these
  is open.
- A result can add one temporary file, for the text of its closing message
  (`role_service/output.rs`). There is none where the text is empty or over the limit, or where
  the file cannot be made or written, as with no open file left. It closes once the turn's end
  is written, and stays while that write is tried again.
- A chore that runs a command, or a follow command, adds a pipe until the output is read or
  given up, and its request file until the request returns, after the first cleanup at the
  latest.
- A follow command also has the lock of its tree alone, from before it starts until its result
  is handled. Where the first cleanup fails, the lock stays through the retries until one
  succeeds.

## The gentle stop

`src/leaving.rs` (hgl-ai#4089). At the first signal a bridge

1. takes `DATA/bridge.finishing`. Where another process has it, it keeps `bridge.lock`
   until its end, so that a third bridge stays a standby;
2. closes every inbox, returns the notes that no turn has, and ends its request service and
   its reports. A request that is under way has `[kit] stop_for`, and then goes back to the
   hub for the next bridge;
3. lets go of each seat with no turn, takes the own lock file of each other one, and then
   lets go of `bridge.lock`: the standby serves;
4. keeps the lease and the lock of each seat with a turn. It answers the host's mailbox for
   these seats alone, follows their documents and serves the commands of their turns. It
   lets each go once the turn's end is published, and the next bridge takes it at its beat;
5. waits for the last turn, the last chore and any follow command or cleanup still running.

- No time limit of its own ends a turn that hangs: cap ends the model's run, and
  `bridge end turn` the rest. The request goes to the new bridge, which passes it on.
- From the signal on no turn starts, also in a step that the seat loop is at.
- A last turn keeps the lock of its tree until its result is handled. No free is tried again;
  one already under way may be interrupted when the bridge exits, and the next bridge
  retries each remaining claim from its recovery and first listing of the trees.
- An outage of the hub is waited out through one late renewal while a turn runs, and not at all
  without one or after the second signal: the exit is 0 all the same.
- A second signal interrupts even an unanswered request. The bridge gives back notes where
  it can do so immediately and leaves the rest for recovery. A reader update already sent
  keeps its seat lock until the hub answers, so a new binding cannot inherit the short limit.
- The next bridge reads the logins. The old one tells it of each last turn, and whether it
  spent the allowance, in `doc.bridge.last-turns.HOST`, before the turn's end is out. An
  admission reads that once its turn is written, and takes the turn back where it does not
  know of a spent allowance yet.
- What is owed when a seat is let go, as a draft that was not confirmed, a clearing or a
  session to forget, is in its documents, and the next bridge does it.
- After a crash of either bridge the other one goes on. The new one recovers the seats of an
  old one that crashed at its next beat; a new one that starts again leaves the old one's
  alone. A capped run that outlives a crash ends before the next turn of its task (`roles`,
  `run_lock.rs`).
- A restart hold gets its `stopped` once both have no turn.

## The account report

`src/accounts.rs` publishes `evt.bridge.account` for each login of the
effective login map — `[bridge.logins]` in `host.toml` overlaid with
`<data_dir>/logins/<account>.toml` (`src/logins.rs`, hgl-ai#5684) — from its
adaptor's `describe` and `usage --account NAME`. Each per-login file, which the kit's
`login_file` decodes for the bridge and install alike, holds a
`[login]` table (`runtime`, `user`, `login_dir`) or `removed = true` (which
removes a login that `host.toml` still names), so logins can be added, renewed
or removed without touching `host.toml` or any other login (`install login`
still writes `host.toml` until hgl-ai#5693 lands). Hidden dot-files (atomic
staging temporaries and lock files) and non-`.toml` files are ignored, symlinks
and oversized files are refused, and a malformed file warns in `settings` health
without leaking file text or affecting other logins. If `<data_dir>/logins` is
unreadable or unsafe, startup fails closed with an empty login map, while a
running bridge preserves its last known effective map. The live `programs`
health check refreshes its adaptor list from the effective logins at each beat.

Readings start at boot, before any row of the rules names the login, and then
every `usage_every_s`, or half of `usage_age_s` or of the least `max_age_s` that
a guard of the rules has for it where that is less. A turn that ended under the
login asks for a reading too. Scheduled and post-turn readings wait at least
`usage_min_s` after the one before. Replacing a per-login file (renewal) is
exempt from `usage_min_s`: at the next beat it clears the standing reading for
new admissions, cancels any older in-flight reading or retry sleep and fences
out superseded results by generation, and starts a fresh reading at once while
leaving any running turn's recorded account untouched. Each login has a task of
its own, so a slow one holds up nothing else. Logins added, renewed or removed
are picked up at the next beat or rules update, whichever comes first. A
login named in the rules without a local registration, or whose adaptor cannot
find its login directory, is named in the bridge log and health checks.

- The figures and their times are the adaptor's, whole. `no-login` and
  `not-signed-in` give `signed_in: false` with no figures. No turn can start under such
  a login, so it is read again after `usage_min_s`, until it is signed in (#3803).
- Any other failure publishes nothing, so older figures only get older. So does
  an answer for another host, runtime or login, one that the contract refuses,
  and a command that takes more than `usage_limit_s`. Health warns with the
  reason and what was last reported. Logs and health never show an adaptor's
  output, only its code where that is a short word.
- `describe` says whether a login can have a directory of its own; the
  `login_dir` that install stored does not count. Where it cannot, two names of
  one user and runtime are one native login: neither is read or reported, and
  health fails and names both.
- A report that the hub did not confirm goes again under its id.
- A login of the bridge's own user is read with `[bridge.adaptors]` or
  `seat-<runtime>`. Another user's is read through install's helper:
  `sudo -n -H -u USER -- /usr/local/libexec/hgl-v3-seat RUNTIME`.

### The check before a turn

No turn that can run a model is admitted unless the last reading of its login
allows it (`Shown::bar`). It is asked where a dispatch hold is, for a worker, a
control seat and a topic, so the note waits and is not used up. A new reading
wakes the loop. The turn needs:

- a login in the effective login map (`[bridge.logins]` overlaid with
  `<data_dir>/logins/<account>.toml`) under the binding's account, with the user
  and runtime that the rules give the account, and not one native login under
  two names;
- the bridge's own user. `roles` confines a turn under that user only, so a login
  of another user is reported and takes no turn;
- signed in, as the account (`account`) that each guard of
  `usage_dispatch.guards` for the login names. Without a guard the rules name no
  account, and a changed one is not seen;
- figures collected at most `usage_age_s` ago. Both their times are also at most
  `max_age_s` ago, which the guard of the model gives. For a model without one it
  is that of each guard of the login with a limit of scope `all`. A failed
  command leaves the last figures, an answer that is malformed or of another
  login takes them away and is asked again after `usage_min_s`;
- no spent window of all models or of this one, no exhaustion or named limit that
  still holds, and every window of the guard below its `stop_at_pct`. A limit of
  scope `all` counts for every model of the login, also in another model's guard;
  a narrower one counts for its guard's model. An owner's waiver for the task sets
  aside its guard's own stops, also the `all` stop of another model's guard, and
  nothing else: a spent window still blocks. A second guard of the same model
  keeps its stops unless it has a waiver of its own. A window whose reset has
  passed blocks nothing. After a turn that ended on a spent allowance only a
  reading from after it counts.

A seat that waits for its login is `limited` where the allowance is spent, else
`held` with the reason and no hold id. While the first reading is out it is as it
was. Round ends that run alone and a worker's close run no model and pass. So does
the release pass that is proven to answer a worker's Ready build: `roles` makes Ready
of it. A topic has a turn at its close only where its role distils, and that waits.

The check does not prove that the turn reaches its login: `usage` runs outside
cap. `roles` asks the adaptor's `where` for the binding's directory and runs under
cap with that grant alone. Where that fails the turn ends `start-failed`, with no
session kept and no other way tried.

v2's source is `UsageCollector` of `crates/seats/src/usage.rs` and
`crates/bridge/src/seat_usage.rs`, and for the check
`crates/gh/src/sequence/dispatch/usage.rs`, at `9266812bb`. Not carried: `FallbackAccounts`
and the refusal worker (#2407).

### Where a standing role serves

A control seat's account, model and effort are its row's in `doc.rules` `seat`, and its host
is the account's. The coordinator moves the role along the row's list, away from an account
that is nearly used up and back later, and says where it serves in
`doc.coordinator.place.<seat>` (`src/place.rs`, hgl-ai#7336; the rule is
[contracts/README.md](../../contracts/README.md), "The places of a standing role"). It is
one mechanism for each role with a row, the controller too, and each runtime.

- **With a document the next turn goes by it,** and not by the row: host, account, model and
  effort. Without one the row holds, so the bridge may be exchanged before the coordinator
  or after it. No row is written.
- **Only the bridge of the document's host serves the role.** A turn that runs ends where it
  started, and its seat event keeps that account. The bridge that is left keeps the lease
  until that end is on record, returns the notes that it had in hand and lets the seat go.
  The other takes it at a beat, and has each waiting note once. A topic's document that
  cannot be read keeps the end of its turn out, so it keeps the seat here too. On one host
  the seat is `held` for that end before it goes on at another account or model, and also
  where it was moved away and is back by then.
- **A start reads the document again** once the turn is written, as it does the rules. A move
  that came between takes the turn back before its note ends.
- **What moves with it** is what moves with a changed row, one topic at a time and each with
  its next note. Another effort alone is no handover. A topic whose close waits to run
  again takes no note, so the close itself brings it to the new place.
- **While no place has room** (`waits`) no turn starts and the notes stay. The seat is `held`
  with the reason and no hold id. A `deliver` gives no room: it stands until the role serves.
- A document that is not by its contract, is of another seat or has a lower number than the
  one before starts nothing, and the seat stays where it was, `held` with that reason. A
  deletion does not lower the number: it is kept until the seat's row is gone as well. A
  place whose account or model the rules no longer have is served by nobody until the
  coordinator chooses again.
- `hgl-ai bridge status` has a line for each document: the place and its number, since when,
  the cause, the pin and the wait. It says apart a role that is only to serve there (another
  host has it still, none has it yet, a turn from the place before has no end, or the bridge
  there is away) and a document that is not
  gone by. No `deliver` is offered where none would help. The JSON has the account, model and effort in the seat's
  row, and the wait as its `held`.

## The load of the machine

`src/load.rs` writes `doc.bridge.load.<host>` at the start and then every
`load_every_s` (#3879). No event tells of it. It has a task of its own, so held or
drained seats do not stop it.

- Shares and rates are of the time since the sample before, so the first one
  after a start has none. What the system does not state is left out.
- A row of `history` is the mean of the samples of one stretch of
  `load_history_every_s`, which ends at a whole multiple of it (12:10:00). A
  start goes on from the rows of the document. The samples of a stretch that a
  stop cuts short are lost: its row is of those after the start.
- `history` has at most `load_history_rows` rows, and fewer where the document would
  pass 1 MiB: the oldest go.
- `silent_after` is `load_silent_after`: the machine is silent once `at` is older than so
  many times `every_s`. `hgl-ai bridge status` goes by it, and by that of `alive.v1`, and
  takes 3 where a record states none.
- A write that fails is made again with the next sample, and no sample is lost.
  Health's `load` warns with the reason, and where the host file has no
  `[tree] work_root`: then no disk is reported.
- `hub_store` (#4021) is there only with a top-level `[hub_store]` in the host file,
  which install writes on the hub's host: `monitor`, `warn_percent` and
  `fail_percent`. The bridge has no defaults for these and reads them again at each
  sample. Rules at `install.client.<host>.store_warn_percent` and
  `store_fail_percent` overlay the local thresholds. The effective warning must
  precede failure. An invalid pair keeps the last usable thresholds. Health's
  `load` shows the effective thresholds and any fault. A complete local
  `[hub_store]` still supplies the monitor address and fallback values. The figures are of `/varz` on the monitor port, as `doctor` reads
  them, and so is the level. Where the port gives none within `hub_store_wait_s`,
  `hub_store` is left out, the rest is written and health's `load` warns.
- `now.volumes` (#4118) has the volumes that a top-level `[load]` in the host file names,
  each also in the rows of `history`. The `disk_*` figures stay those of the work root.
  Without the list there are no `volumes`.

  ```toml
  [load]
  volumes = [{ name = "system", path = "/" }, { name = "builds", path = "/srv/builds" }]
  ```

  A name is 1 to 32 of `a-z`, `0-9` and `-`, a path is absolute or starts with `~/`, and
  there are at most `load_volumes`. The list is read again at each sample; a bad one keeps the
  last good one, of which no more than `load_volumes` count. Health's `load` says why, and
  shows the list in force. Two paths on one volume, one ZFS pool or one APFS container are one, under the first name; two subvolumes of btrfs
  are two. One that is not there, or gives no answer within `volume_wait_s`, is left out
  alone: the log says so once and health's `load` warns. While its look hangs it is not
  asked again.

| Figure | Linux | macOS |
| --- | --- | --- |
| CPU | `/proc/stat`: all but idle and waiting for a disk | the Mach host's ticks |
| memory used | the total less `MemAvailable` | as Activity Monitor: what programs hold, wired and compressed |
| disk used | the volume of the work root, by `statfs` | the same, which for APFS is its container |
| bytes each second | `/proc/diskstats`, of the volume's device | the drivers of its disks, in the I/O registry |
| disk busy | the same | not stated, left out |

A named volume has the same sources. Of a ZFS pool the room in use is the sum of its
mounted file systems, since each states only its own; snapshots are not in it.

A ZFS volume has the devices of its pool, by the pool's id in udev's records:
their bytes are added, and busy is that of the busiest. Another file system with
no device of its own (btrfs, overlay, a network's) has neither figure. Windows
has no bridge.

## The free room and the trees of the host

`src/host.rs` publishes `evt.bridge.host` at the start and then `host_every_s`
after each one (#3893). It has a task of its own, with one listing for it at a time,
so a slow one delays no turn.

No decision of the bridge needs a tree's size: only this event has them, for the
watcher's disk check. What the bridge itself needs is who has each tree, to free those
of turns that were cut short. So a start first asks `tree list --local --no-size --json`,
which walks no tree, and again at each beat of 30 s until a listing was good (#8586).
The listing with the sizes starts after the first answer, and runs beside any retry. It
takes minutes on a host with many trees.

Even the quick listing waits for each place that another command of tree has. So until a
listing has told, a turn that is to start has its own tree alone asked for: a `tree free`
in the name of a turn that never was frees nothing, and its `in-use` names who is there.
A turn there that runs no more is freed as one from the listing. A reader can have two
trees under one key (the task's and its own), so after freeing what the probe named it
asks again until no ended turn remains (#8711). Where tree does not say,
the turn waits, the check `claims` warns, and tree is asked again at each beat until it
says or a listing has told. An answer that comes after the listing counts for nothing.
Where tree refuses the question itself (`bad-request`), asking again would not help: that
is logged, and the turn starts with no warning in `claims`.

- `trees` is `hgl-ai tree list --local --json`, by the front on the PATH as `roles`
  calls it, without the paths and what the event has no field for.
- `work_root_free_gb` is what a user who is not root can still fill, in whole
  decimal GB, on the volume of `[tree] work_root`. Where the system does not state
  it, it is 0 with `free_measured` false, and health warns.
- A listing that fails, is malformed or is of another host publishes nothing: an
  empty list would say that the trees are gone. The next beat of 30 s tries again.
  So does an event that the hub did not confirm, under its id and with no new
  listing until it is `host_every_s` old. One that the contract or the hub refuses
  waits for `host_every_s`.
- A listing has no limit. Health's `host` warns once one takes longer than
  `host_every_s`, or fails: each of the two by itself, with its own command. It also
  shows when the hub last took an event, and when the listing that measured its sizes
  began.
- Not stated: `memcap_gb`, `min_free_gb` (`doc.rules` has it), `bridge`
  (`evt.bridge.up`), power and accounts.

## The library

`Bridge::start` takes the kit hub as `bridge.<host>`, the host boot, its
id (`way::boot_id`) and `Options`. `Bridge::serve` does the same until a stop. The kit reads the `[bridge]` table with `Options::load`.
It names `host`, the `roles` program and `data_dir` for the local seat lock
and activity. `adaptors`
names the seat program of a runtime where it is not `seat-<runtime>`.
No host file can set `played`, which answers a test's readings of a login in place
of that program, `played_tree`, which answers for `hgl-ai tree`, `played_command`, which answers
for each other command that the bridge starts, `played_user`, the user that it runs as, or `tree`, a test's contracts directory in place of the built-in ones.
`[bridge.tuning]` sets these figures, none of them 0:
`close_again_s` (30), `debt_retry_s` (3600), `quiet_beats` (10), `state_beats` (20),
`seat_alive_s` (600),
`note_reader_idle_s` (1209600, at least 14 days),
`late_note_s` (30), `return_after_s` (1, at most 300, the hub's acknowledgement wait), `hub_retry_s` (2, at most 30),
`seat_lease_s` (120, at least that: how long another host's control seat is left alone after
its last write), `usage_every_s` (900),
`usage_min_s` (60), `usage_limit_s` (300), `usage_age_s` (3600), `load_every_s` (30, at
most `load_history_every_s`), `load_history_every_s` (600), `load_history_s` (86400, at
most `load_history_rows` times `load_history_every_s`), `load_history_rows` (288),
`load_volumes` (8, at most 64), `load_silent_after` (3, from 2 to 100), `host_every_s` (600),
`hub_store_wait_s` (5, in force at most `load_every_s`), `hub_store_answer_bytes` (1048576), `volume_wait_s`
(5, in force at most `load_every_s`), `helper_report_s` (3600), `repositories_every_s` (600),
`repositories_wait_s` (30), `tree_limit_s` (600), `override_wait_s` (300) and
`wait_receipts` (32, at most 64). The file is
read again at each beat of 30 s, so a change
needs no restart. A file that does not parse, or a value that is not valid,
leaves the last good ones in force. The health check `settings` shows those,
and any rejected settings.

For a connected bridge, `doc.rules.rules` overlays these figures at
`bridge.<field>.<host>`. Removing a value restores the current host file value
or the default above. The bridge checks the combined values, including the
history cadence and the configured volume count, before replacing its figures.
The operator command reads `override_wait_s` at each run, for the `host` of
`[bridge]` in its own host file. Without one, or where the rules cannot be read,
the file's wait holds. A note reader takes `note_reader_idle_s` when it is opened.
Parked readers keep the one that they were opened with.

`seat-claude` takes its renewal window from the host file. So a `claude` login is
read at least as often as the file's `usage_every_s` says (or its `usage_min_s`,
where that is more). Longer live values hold for other runtimes, and `settings`
warns where a `claude` login is there. To read those less often, set the file's
`usage_every_s` and `usage_every` of `[seat-claude]` together.

`bridge.note_readers_per_minute.<host>` overlays the sweep's file limit (50 by
default). `bridge.repositories_at_once.<host>` limits concurrent repository
checks (4). `bridge.max_in_flight.<host>` limits accepted concurrent note relay
exchanges (8), and `bridge.ready_attempts.<host>` sets the Ready comparison
retry limit (8). These limits apply to new work. `bridge status` uses
`bridge.document_reads.<host>` for document reads (32) when its local bridge
configuration identifies the host.

A worker that is served here states what it does now at once when that changes, and
again after `state_beats` beats without a change (hgl-ai#4679). No reader takes the
repeat for a lease: a binding is in force by `doc.bridge.seat.<seat>`. A control seat
announces its state at startup and on changes, including any turn it runs in a topic.
It repeats unchanged state for `bridge status` on the first loop pass at or after
`seat_alive_s` seconds since the last announcement. Work can prompt a pass, and an idle
bridge makes one each beat. The end of a turn changes `activity.last_turn_ended_at`.
The legacy `[bridge]` key supplies the interval when `[bridge.tuning]` omits it.
Before rolling back to a release that reads `seat_alive_s` from `[bridge]`, move
the key there to preserve a custom interval. Remove it from `[bridge.tuning]`
before starting any release whose kit predates the nested key. If the rollback
release also predates the `[bridge]` key, remove it from both tables.
Topics do not publish their own state.
Legacy tier rows use `models.<family>.<tier>` pins. Rules at
`bridge.models.<host>.<family>.<tier>` can replace a configured pin with a
model catalogued under that family in the rules. Removing the override restores
the local pin. Explicit seat model pins take precedence. Login grants, adaptor
paths, monitor addresses and the names and paths of sampled volumes come from
local configuration.

The host loop watches `doc.rules.rules` in order. A control seat consumes
its own inbox, keeping each delivery until the command ends and the
outcome is published and marked. The kit routes notes by bare name.
The bridge also accepts the parts subject `note.control.<name>`.
Only the envelope is inspected. The bridge publishes `taken` as it
queues a local note. Its id hashes the control seat and note id so a
restart during a hold preserves the event without exceeding the hub
id limit.

## A hub that goes away

Each served control seat has its own renewal task (`lease.rs`). Only writes
of that seat share the renewal lock. The sweep yields between readers while
renewals wait. A slow pass schedules its next beat from completion.
At half a lease the log names a pending renewal or slow loop step.
An idle bridge stops if a renewal is still pending at 90 s. A turn running
then allows another two minutes. A late success needs another comparison
at the confirmed revision. Admission checks the desk again before starting
a command if its confirmation has aged half a lease.

A control call retries every `hub_retry_s` while the loop serves. A finished
turn, delivery or admission stays with its step. A write whose answer was lost counts as
done where the document has its value. A lost lease still ends the loop at
once. A worker's seat, a turn's relay, a chore and a replay do not wait: each
fails alone and is tried again as before.

When the seat loop ends, for whatever reason, the service ends in its error,
so `Bridge::start(..).await?.join().await?` returns it. `Bridge::serve`, and so
the program, ends at once in that error, for its manager to start it again: exit
10 where the hub was away for longer than the lease. The error names the loop's
own call that waited, not one of the service's beside it. An outage
while the bridge still starts ends it in the same way.

## Ways out

`src/ways.rs` serves the ways of the card (`design/v3/3-contracts.md`, #4309), and
`src/passed.rs` has the seat loop's side of a note's way. The operator's own `[hub]`
sends a way, to any bridge; a tree's goes to the bridge of its host. `override` alone
lists them. Without an answer in `override_wait_s` the outcome is not known: ask again
with the `--id` that the command prints. The command reads that figure at each run from
the live rules, or else from its own host's `[bridge.tuning]`. A bad table there gives
the default, and the message says why.

```
hgl-ai bridge override deliver NOTE --at REVISION|none --reason TEXT [--thread ID] [--id ID]
hgl-ai bridge override drop NOTE --at REVISION|none --reason TEXT ...
hgl-ai bridge override move NOTE SEAT --at REVISION|none --reason TEXT ...
hgl-ai bridge override ready REPO#N HEAD [--pr N] --reason TEXT ...
hgl-ai bridge override seat renew SEAT --at REVISION --host HOST --reason TEXT ...
hgl-ai bridge override tree remove TREE --reason TEXT ...
hgl-ai bridge override tree set-branch TREE BRANCH --reason TEXT ...
hgl-ai bridge override turns REPO#N --reason TEXT ...
hgl-ai bridge override skip|unskip MESSAGE --reason TEXT ...
hgl-ai bridge end turn TURN --reason TEXT [--id ID]
hgl-ai bridge end wait SEAT ASK [--task REPO#N] --reason TEXT [--id ID]
hgl-ai bridge status [--host HOST] [--seat SEAT] [--waiting] [--json]
```

`bridge end` sends `req.bridge.run` (`src/ending.rs`, #4388): it ends one running turn, or
one wait for a build or a test run. A control seat's wait names its task too. A turn that
runs nowhere is an error, since nothing was ended. Unit **owner** sends the same request for an
act of a thread (#3971): from it only an end is taken, of a run or a wait, with no `warning`.

`bridge status` (`src/status.rs`, #4379) reads the hub alone, so it needs no bridge to
answer. It has each host with its seats, and each note that waits, with its `--at`, why, and
the command that gets past it.

- The notes are folded from `evt.bridge.note`: taken, with no end. A move counts for the
  next seat. The note's document decides where it says more.
- **Not listed**: a note that no bridge has taken yet, as one sent while its seat's bridge
  was away. The hub gives a reader no list of those: that needs a read of the kit. Nor one
  whose event the hub holds no longer. The text says both.
- It reads every place of the event stream once, many at a time (`src/feed.rs`).
- A host's `memcap_gb` is 0, as v3 has no such figure, and `work_root_free_gb` is from
  `doc.bridge.load.<host>`. A bridge is away after three missed signs (`alive.v1`).
- A wait names the note here that ends it, where one waits at a seat that takes it, and what
  lets that note go: to end the wait would lose the reply. The reply is proven as at its
  admission. Where the records do not prove it, the text says why, with the ids that were compared, and
  names `bridge end wait`. One view lists the builder's and the tester's records once.
  A control seat's or a topic's wait keeps its task's tree until the reply is taken.
- A note for which the hub shows no cause is `busy`, and its text says so.
- `--host HOST` keeps only that host and the seats and notes served by it; `--seat SEAT`
  keeps only matching seats and waiting notes (control, worker, or topic seat key);
  `--waiting` keeps only waiting notes and hosts that are away or have a waiting note or
  non-idle seat. `--host` and `--seat` take either `--flag VALUE` or `--flag=VALUE`;
  `--waiting` is a bare flag.

A note's way acts on its document at the revision `--at` (`none`: it has no document
yet), and a refusal states the one that it has now. `notes` is the health check of that
name: it lists each note that is kept back, why, and its `--at`. In the table a command
without its group is one of these.

| What stalls | Where it shows | The way past it |
| --- | --- | --- |
| A dispatch hold | `evt.bridge.seat` `held`, `notes` | `hgl-ai hold clear ID`, or `deliver` one note |
| No place of a standing role has room | `held` with "no place has room", `bridge status` | It goes on by itself once one has. `move` or `drop` one note |
| A login is spent, signed out, or its reading is too old | `held`, `notes`, the login's check | It ends at the reset or the sign-in, or `deliver` one note |
| The bridge answered `stopped` to a restart hold | `stopped`, `notes` | Restart the host. `drop` and `move` still go; `deliver` is refused |
| The rules cannot be read | `held`, `notes` | Correct them: `hgl-ai rules`. No note passes them |
| A note whose turn can never start, or would be a wrong one | `notes`, or its refusal | `drop`, or `move` |
| A note's document cannot be read | `notes` | `drop`. The document is kept with the note |
| The seat's bridge is away, or no bridge serves the seat | the host's last `evt.bridge.host`; `bridge status`, for the notes that it had taken | `drop` or `move`, by any bridge. A closure whose close has begun: serve the seat again |
| A worker with no binding that can run | `notes` | The coordinator binds it again, or `move` |
| The task's text or the handoff is missing or wrong | `notes` | `hgl-ai state override rebuild` |
| A wait for a build or a test run | `evt.bridge.seat` `waiting` | Its reply; an `assign` once no try can give a result and no note is owed; else `bridge end wait` |
| A reply that is not proven | `notes` and `bridge status`, with the reason; the log, once for each note and reason | A later look at the records that proves it; else `bridge end wait` for a build or a test, and `helper_report_s` for a helper's report |
| A wait for a helper's report | `waiting` | It ends by itself after `helper_report_s` |
| A turn that does not end | `busy` | Its limits in roles, or `bridge end turn` |
| The tree is busy, or a round end is owed | `waiting`, the turn's `forge_has` | None is needed: it is tried again, the debt each `debt_retry_s` |
| A Ready that a faulty release test keeps back | the task's status | `ready` |
| A tree outlived its task, or stands at the wrong branch | `hgl-ai tree list` | `tree remove` (its work is saved first), `tree set-branch`. Neither goes under a turn |
| A reader's chain of a task's turns has a gap | the lander's status | `turns` |
| A seat's document cannot be read | `seat-documents`, with its revision and the command | `seat renew` |
| The hub has another message under the id of a seat's turn | `seat-documents`, with the turn | None ends the turn while the hub has that message |
| The drain record cannot be read | the check `drains` | None is needed: the start writes it again |
| A message cannot be taken | the kit's check `messages` | `skip`, then `unskip` |
| The hub cannot be reached | exit 10, `health` | None here: each way needs the hub |

- `deliver` leaves a row in the note's document. The seat's bridge reads the documents of
  the notes that wait at each beat and lets that one note past the hold and the login, once.
  The turn claims the revision that has the row, so one that a move or a drop refused starts
  nothing.
- `drop` keeps the whole note in `doc.bridge.aside.<id>` and writes the note's end. A
  dropped reply ends no wait, and a dropped closure ends no topic. Once a control seat has
  begun a topic's close, its closure's document says so (`closes`) and `drop` is refused,
  also while no bridge serves the seat: the next one that does ends the note.
- `move` takes a control seat of the rules or a worker of the note's task. It sends that
  seat a `note.moved`, whose bridge fetches the first note itself. The first seat's copy is
  acknowledged once the note has its end. The ask that it answers leaves that seat's
  list by the same proof as an admission there: a reply whose work was replaced ends no
  wait. Before the move, the bridge keeps a reply that names an ask in
  `doc.bridge.move-reply.<request>` so it can repeat that proof after the note expires.
  The stored handoff stays as it is. Until that is settled the request is asked again.
  For a coordinator note, `drop` it, then
  `hgl-ai coordinator override step`.
- `move` sends its notice under the request's id, so an `--id` that is another message's is refused.
- The record's `before` is the note's document as it was, kept in `doc.bridge.before.<request>`.
- `ready` leaves a row (`overrides`) in the document of the task's implementor. The bridge
  of the binding in force starts a turn with `override` and no note, past a hold and a spent
  login, and the turn's end decides the request: done where its Ready went out, else refused
  with the turn's reason. It is refused before that for another pull request or head than
  `doc.state.pr` has, with no binding in force, and while the seat waits for a run or owes a
  round end. A closure or a debt that comes while it is queued refuses it too, and it is of
  one life of its task. The bridge looks at the pull request again before it publishes, and
  sends only a Ready of the override's own head, pull request and request. A restart that cuts the turn short refuses it, unless the Ready is out: its id
  is made from the request's, so it goes out once.
- `tree remove` and `tree set-branch` run `hgl-ai tree` for at most `tree_limit_s`. A key of
  v2 (`<host>.<seat>.<repo>-<issue>[-review]`) runs `remove SEAT REPO ISSUE [--review]`, which
  always saves the work; the record's `after` names the place (`salvage`). `set-branch`
  takes a task's tree alone: a main tree stands at `main`, a test, debug or gate tree at a
  commit.
- `turns` leaves out what is no end of the document's own seat and task: `left_out` in the record.
- `seat renew` (`src/ways/renew.rs`, `override.bridge.v2`; the other ways go as v1) rewrites a
  seat's document that this bridge cannot read. Health's `seat-documents` states the command.
  The raw document is kept first in `doc.bridge.before.<request>`, the record's `before`,
  which is in parts (`override-part.v1`) where the event has no room for it, as is `after`.
  Then each part that the contract and `seat::check` take alone stays as it was, and the
  document's `renewed` names the others. A field whose name the contract does not take is
  `other_<digest>` there. Where the result still cannot be read, or is too large, only the
  seat, its binding numbers and `renewed` are written. The record's `after` has the row of
  `renewed` as it was written: its `lost` ends in `other` where not each name had room. The
  record's `set_aside` has bounds too. The command gives the full list: for `other` it takes
  the names from the raw document in `doc.bridge.before.<request>`.
  - `voided` gets each number that no kept binding has, up to the greatest that the raw
    document, `evt.coordinator.decision` or `evt.bridge.turn` shows. Each place after the last
    decision or start that the hub does not show can have had one more. Of what aged
    out (the gap at the start of the stream, up to the last event in state's timeline of the
    task that is older than the hub keeps any) only the events of these kinds in that timeline
    count. A decision that the hub lost young, before state saw it, looks the same once it is
    that old, and its number is not counted. Where the list does not fit beside the parts that
    read, one void binding of the answering host has the highest number and stands for it: no
    such part goes to make room.
  - Without all of `bindings`, `voided`, `ended`, `closing` and `cleared` each kept binding is
    void, and the coordinator binds the worker again. A turn of such a binding gets its end
    too, as no bridge would end it and a bind waits for it.
  - A turn that cannot be read is known by its published start, by its ids or as the last one
    with no end. It gets the end that the hub has, else one that is `failed` by `restart`. What
    else that takes (the asks that its note ended, a closure, the deputy's words) is read from
    the hub too. A writer's then owes its round end on its host, as after a restart.
  - It gets none where the hub had one that it shows no more: the timeline has the end's id,
    or, after a gap, the seat states that it is at rest or starts its next turn. At rest says nothing of a
    writer's turn, which can still owe its round end then. Where there is
    a gap and none of these, it gets one, and `turns_whole` is false.
  - The request is done once those ends are out; until then it is asked again. The row in
    `renewed` counts as its own only with the raw copy.
  - A control seat's topics are those whose documents are not cleared.
  - It is refused where a turn of the seat runs here, and for a control seat that another host
    may have written within the lease's two minutes.

## Following main on an idle branch

The author host watches `doc.coordinator.follow.<repo>`. A watch change or
the next beat gives an idle worker another look. Its bridge reserves the
task tree exclusively against turn admission and checks the binding, task,
PR head, outstanding work and public landing queue. It reads the offer last.
Only `offer` for the same input and latest main passes, so a transition to
`train` withdraws permission. The bridge gives that live revision to
`roles follow`, which checks both remote refs under the checkout lock and
proves ancestry on recovery. Before invocation the bridge saves the input,
revision, host and Ready in `doc.bridge.following.<repo>.<pr>`. Only a
successful revision check arms this record for launch. After arming, the
bridge rechecks the offer immediately before launch. A pre-launch refusal
retires the exact armed revision. A prepared record can also be retired
by revision, as can a first call that failed to spawn. A matching settled
journal lets the new host finish delivery even if the old host stopped
before removing its attempt.
Both follow commands have `tree_limit_s`. On expiry the bridge kills the
processes in the command's private session, verifies that it is empty
and reaps the child before releasing the tree. If verification is
inconclusive, cleanup keeps the tree lock and retries even after the PR
closes. A graceful stop waits through these retries. A second signal
can force exit before verification finishes.
An armed attempt always goes to `roles follow-check` first, even if the
offer still stands. A failed or inconclusive check keeps the attempt and
shows the PR in live health. A closed or landed PR retires its attempt.
A negative check releases the PR. A new attempt requires a live offer
and fresh checks. A separate record under the attempt key keeps both
pinned commits, the observed remote head, the original Ready, and the PR
head and revision from before the check. This preserves a push that
arrives while the checker replies. If PR state was missing, the first
head that differs from the observed remote head triggers a recheck.
An unchanged lagging head or a metadata update alone does not. Under the work lock the
original host selects a pair whose branch moved without another author
turn and checks once more for a delayed push. Only the merge commit
proved by the check can receive the Ready, even when the branch has
advanced beyond that merge.

`doc.bridge.follow.<repo>.<pr>` records the outcome before delivery.
Both fresh and recovered results save the previous input under
`doc.bridge.followed` before replacing it. The new journal keeps the IDs
of outstanding conflict notes so they retain priority across restarts.
A stale reply spends its input there without reporting a merge. A new
revision alone never spends another attempt. Only a push advances `last_push`.

The bridge watches the outcome documents too. A conflict without `sent`
still owes the author its saved paths and causing commits. Its note ID
depends on repository, PR and main, even if the input head changes.
The worker takes these conflicts before fresh work, in stream order among
themselves. Under the turn reservation, admission checks the journal even
after publication until the note ends or moves. Pin conflicts wait for
an implementor binding. Holds and outstanding work, including paused builds
and tests, still apply.

For a push, `pending` keeps the original Ready body and attribution until
publication at the new head, even across a change of seat. The bridge
reads the checked task timeline and later Ready events before reserving
the tree. It reads pages of up to 4096 places, then returns to the seat
loop to recheck local tree users, holds and idle eligibility. Under the
reservation it checks up to 64 later places for relevant Ready events.
Unrelated traffic leaves the snapshot valid. Missing places block use of
older Ready records until the task timeline covers them or a later verified
Ready supersedes them. A saved projection covers its own expired event.
Only the latest Ready for the input head and author qualifies. The
bridge starts no turn, build or test to make it.
The coordinator applies review policy and the lander proves carry. The
bridge states no review equivalence and transfers no gate.

## Notes that wait

A worker's inbox, and a control seat's with its topics', gives later notes
while earlier ones are unacknowledged (kit `note_inbox` and `control_inbox`),
so a reply or a closure passes the notes that wait (#2538).

- Each waiting note stays whole in memory until it has its end (`held.rs`), so a
  running bridge gives it to its turn also where the hub, which keeps a note for 14
  days, has dropped it. A worker that is set aside after a failed step keeps its
  notes too. Only the number of waiting notes bounds that memory. The hub takes at
  most 1 MiB a note as sent; decoded, it can take more than that here. A
  waiting note that the hub has dropped is lost at a restart, and where the seat goes
  to another host or is taken anew.
  `held_notes` in `[bridge.tuning]` has no effect any more, and is still taken.
- A note that is given again replaces the handle of the one that waits, and the old
  handle returns nothing to the hub.
- Ordinary notes that wait for one topic are judged by one look at it in each pass.
- A stop of `Bridge::serve` returns every delivery that no running turn has, so that the next
  start is given each soon. It comes again after `return_after_s`: the hub
  may hear that the inbox closed after it hears of the return, and a note
  that came at once could go to the stopping process. A stop with no turn does not wait
  for a hub that does not answer. A request that the loop has not answered yet, as a
  bind during the start, is let go first: it is answered by what its document shows.
- After a bridge that did not return them, they come again when their
  acknowledgement wait ends (five minutes). Until all have, only replies and
  closures pass, so that the other notes keep their order.
  A worker that was set aside waits the same way for what its inbox had given and
  the worker did not keep.

## Workers and topics

`doc.bridge.seat.<key>` of a worker or a topic has its bindings. The last one
that is not void is in force. Every rule on them is a function of the document
read, and every write is guarded by its revision.

At the start of an implementor's turn the bridge takes the first `flow` row
whose conditions all match. A missing `when` matches every change. Repository
and issue label globs match whole names. The bridge reads issue labels from
`doc.state.task` and derives class and risk from `complexity:` and `risk:`
as the lander does. Missing, invalid or conflicting grades match only an
explicit `unknown`. A missing label list leaves label conditions undecided.
An empty list matches no label. If a row remains undecided, the turn uses
today's needs. The bridge still skips rows that require authors.

The request and the seat's `turn.flow` carry the row's id, its own revision
and the Ready needs. An omitted `ready` step means `tested-alone`. A Ready
must copy that whole value into `rule`, even after a rules change. With no
matching row the turn uses today's needs and omits both fields. Pin updaters
always omit them.

While the implementor waits for a Ready build, a live `tested-alone`
waiver for that repository, issue and head can start the same read-only
turn as the Ready override. Other builds and tests still hold the tree.
The bridge checks the grant again after each publication reservation.
After a restart it checks for the matching Ready on the hub before
deciding whether to retire the wait. The seat keeps the
waiver id, the grant including its setter and reason, and the ask id in
`turn.waived`, then in `overrides` with the outcome. A successful Ready
retires that ask. A refusal leaves the wait intact and the same grant
does not start another turn for that ask.

Before publishing Ready, a worker saves the current EVT tail in
`turn.ready_tail` under that revision. Ready can take only the next place.
If the place is still open, the bridge handling `--over` takes it with
`evt.bridge.fence` before replacing the binding. The fence says nothing
about the turn's start or end. A Ready that won the place stays published.
After each reservation the bridge reads again the run and the build that the
Ready names in `tested`. Where one is of another head, was replaced or
fenced, or has no valid record, the Ready is refused with the reason. So it
is where the run is no clean release pass of a Ready build that passed, or
another attempt at it has a result of its own. The same holds for a build that
is a retry, as where a reply is taken. To find the retries it uses the index of
the runs and the builds that the replies use. At the end of each try one
catch-up of the index, with a list where it needs one, shows that no retry is
missing and that nothing read has changed. Otherwise the bridge reads again.
It reads at most five times in all for one reservation, then refuses the
Ready. A replacement after the last read and before the append stays possible,
so the coordinator checks the run too.
A worker that loses the place checks ownership again before retrying and
reports a send failure after eight unsuccessful attempts.

- `bindings.rs`: `req.bridge.bind`, debts, and which copies may go.
- `work.rs`: a turn's request, its guarded start, and the one write that ends
  it. A bind can move the seat between any two writes, so the bridge checks
  the turn or the binding again at each. An end that `--over` decided is
  published by the binding bridge alone.
- `bound.rs`: the inbox of each worker bound here, and one turn at a time in a
  tree. Another worker's open debt keeps the tree for round ends alone. A
  wait for a build or test run, a worker's, a topic's or the control seat's,
  holds it from all work. A topic's record written here is read, not the
  watch's copy; a control document being written holds every tree a pass.
  An architect's sign-off reads the same tree as a review, under the same claim
  of roles, so each waits, with its note unspent, while the other runs, and
  starts at its end. It waits as a worker's note does, but for the waits of its
  own seat and topic, which have their own rules. A topic's close holds the tree
  while it runs, and waits for none: one that ends busy runs again. Other turns
  of a topic claim no tree and wait for none.
  A turn is admitted with the seats' and the task's topics' records held
  through its deciding write, so an ask is seen there or written after it.
  The topics are those that the seats served here list, tracked or not, and
  an idle one counts as it is though its desk moved.
  A worker's own waits hold its recovery, its notes and the tree until the
  answer of each, its task's closure, or an `assign` for work that is over
  without a result is here: one answered build starts no
  turn under another. An ask goes only at its note's guarded admission, so
  other notes wait behind it, also after a restart. The turn's reservation
  saves the ids of the asks that its note ends (`answers`), so a restart or a
  bind ends them though the hub let the note go. An ask that names no task is
  of its worker's. An end or a done that is not published yet keeps the tree
  for round ends alone, as the debt did.
  A worker's durable has one name, but the kit scopes it to the bridge's
  identity, so the next host is given the retained notes again. The note's
  document decides: a note with an end is acknowledged and not run, once a
  fresh read shows that end published. Each host settles its own copy, also
  one whose binding is void and released, and holds it through a failed read.
- `claims.rs`: the claims on trees that turns cut short left (#5032). Tree clears a claim
  for its own user alone, and a round end alone runs under another id, so the bridge asks
  `hgl-ai tree free` for each turn that a document names as its recovery reads it: the
  turn itself, and those whose round end is owed or that a restart ended. The first good
  listing of the trees names the claims that no document does.
  It names a reader with a tree of its own too, under the task's key (#8167).
  `evt.bridge.host` has neither these readers nor their paths.
  Each claim is freed by itself: one that is kept holds back no other of the task.
  Each turn of a reader that a document names is such a claim.
  A run can outlive its role, so a claim is freed only once nobody holds the locks that
  roles keeps for the task, no process group that roles recorded of a run is there (macOS),
  and on Linux the run’s slice is empty or its launch never started a command. For runs
  without a slice record the bridge looks for the run ID in process environments. An
  unreadable environment keeps the claim unless the process ended, predates the run
  (by its matching boot and start snapshot), or access was denied for another account.
  The claim lock of roles is held while tree is asked.
  A reader's turn has locks of its own, in the directory of roles' locks and with the same endings
  (`.lock`, `.run.lock`, `.run.groups`, `.run.RUNID.slice`), as agreed for roles (#8157) and the bridge (#8167):
  `HOST=REPO=ISSUE=read-ROLE` for a reviewer, and `HOST=REPO=ISSUE=read-topic-NAME` for a topic that reads the tree.
  Every other turn has the task's locks.
  These are the ends that tree gives the readers' trees.
  A reader has them also where it gets the task's tree.
  Before it asks for the tree, roles writes the turn's ID alone into the reader's claim lock (`.lock`), in place of what is there.
  Where that lock names the turn, the task's locks say nothing of it, so a writer that goes on does not keep the reader's claim.
  Where it does not, the turn can be of a roles from before these locks, and the claim waits for the task's locks too.
  A writer's claim goes by the task's locks alone.
  Nothing starts in the tree until then. Each beat tries again, also after a failure of
  tree, and health (`claims`) names the tree and why. Where tree names another user the
  turn owes no free, and nothing is held for it.
- `chores.rs`: forgetting a copy and clearing. A failure is tried again at the
  next beat, and the warning shows the adaptor's `error`, to 500 characters.
  Each forget has `usage_limit_s`. On expiry the bridge kills the
  command group, reaps the child and keeps the copy pending. The adaptor
  is not run for a binding that no turn ran under.
- `topics.rs`: a control seat's note that names a task runs in the topic's
  document and session. The topic follows the seat's row at its next note.
  An end-wait for it goes to the host that serves its desk, whatever host the
  topic's binding still names. It asks for runs of its own task only.
  Its sign-off is of its own task and is stamped as the control seat's, which
  the sign-off names as its reviewer (#3383). It keeps the account and model of
  the topic's binding, so that a reader can refuse an account the seat has left.
  Without a last turn the clearing drops the ending note. A topic's close
  that ended busy or was cut short runs again under the seat's lease, unless
  the seat or the topic is held; the topic takes no other note until it
  ends. The seat's own asks that a closure ends settle before the topic's
  admission or closing write. One that a reply answers goes after the topic's
  admission, once the note is claimed. Both are under the seat's record, held
  through the admission, and only once no send of them is publishing.

A control seat's note that names no issue opens no topic, as `note.triage`, which names
a repository alone (#4554). Its turn is the seat's own: the request has no `topic` and
no `binding.number`, it claims no tree, and `evt.bridge.turn` names the note and no task.
So is the turn of a `note.main-failure`, which names a repository and a head (#8024). One
that comes again is acknowledged by its document's `end`, also once NOTE has dropped the first.

### The workers' lines

`src/gather.rs` (hgl-ai#5111). A `note.distil` has a cleared worker's lines for a context layer.
It names no task, and its turn is the seat's own.

- **It waits for the next tick** of the schedule `distil` of the rules. The seat's document has
  the newest one in `gathered`, and a note is due when that is later than the note, both by the
  hub's time with its fraction. Without the schedule each note has a turn of its own at once.
- **Each seat reads `evt.scheduler.tick` by a durable of its own,** `distil-<seat>`, from the first
  note that waits for a tick. The tick is written before it is acknowledged. So a stop, or a
  tick that came while no bridge or another host had the seat, loses nothing.
- **One turn takes all that are due,** the oldest first, 50 at most, and fewer where the request
  would pass the kit's `MAX_REQUEST_BYTES`. After a start and after each new tick it begins once
  the inbox gave no note for a beat and the note stream was read by place past the tick, from
  the last note that the inbox gave. What it has for the seat there and the inbox has not given
  is taken in from it. Only a note from after the tick, for any seat, shows that it was read past
  it, since empty places can be a hole. Where none comes, the turn begins an acknowledgement wait
  (five minutes) after the first tick whose turn is still to come, however many follow, or after
  the start for a tick from before it. A note that is found later goes into the next turn.
  A turn takes the notes from before that first tick alone. Those from between it and a later one
  have the next turn, once the stream was read past that one too.
- **A note that roles would refuse goes alone,** as it refuses the whole request for one: a note
  that was moved here keeps its first address, and one can have no valid line. One whose request
  would be over the limit by itself starts no turn. The check `notes` lists it with the reason.
- **Each note's document names the turn as its end.** Those writes follow the one that starts
  the turn. After a stop between them the next bridge writes the ones that are missing. A note
  that was dropped or moved first is taken out of the turn. `more` in the turn has the notices of
  the notes after the first one. The turn's events are about a repository only where all its notes
  name that one. `abouts` has what each is about, for when one is taken out.
- **No other note waits behind it,** and it is no stall: it is not counted in `held.queued`, and
  `notes` does not list it. `bridge status` (`cmd.bridge.status.v2`) has it as `tick`,
  with the time of the next tick where the rules' schedule gives one (`src/cadence.rs`).
  `deliver` lets one note go alone. Only a control seat gathers: a note of this kind that was
  sent to a worker waits for no tick.
- **A turn that died** has any outcome but `clean`, unless a person ended it. Before its first
  `req.forge.write` its notes have one more turn, by the row in `again` of the document. Each
  such request is in `spoke` of the turn before it goes out, and is taken out only where no unit
  answered at all. The notes of the row are fetched from the hub where the inbox has not given
  them, and one that the hub holds no longer leaves the row. They keep the end by the first turn,
  which is stated once. A person's end is in `ended_by` of the turn before it is answered, so a
  restart runs no such turn again. While the seat is held by its document the end is refused, as
  it could not be kept. Where the hub leaves open whether it is, the turn goes on, and each beat
  tries again: the turn hears of its end once that is kept. A second turn whose request has grown over the limit, with all its notes,
  goes without the list of topics. Where the owner's ways alone are too much it waits, and `notes` says so. After a second death, or a write, the notes are over, and the
  end of the turn names them.

### The owner's ways of working

`src/owner_ways.rs`, `design/v3/9-chat.md` (hgl-ai#3985). The request of a turn that can run a
model has `ways`: the revision of the rules and, whole, the lines for the turn's role and those
for all. With none there is no `ways`.

- A worker or a topic whose session goes on gets `ways.since` where its lines changed: the
  `revision` that the session was given last (absent: none), `changed`, the ids of the lines
  that are new or reworded, and `gone`, the lines that were taken back. After the last one
  `lines` is empty once. `cmd.roles.turn` does not list `since` yet.
- The binding keeps `ways`, the revision and the lines given last, beside its session. They
  are written with the end of a turn that names its session, so a change is given again after
  a turn that ran no model or was cut short.
- A reviewer's first round, or that again, has a new session beside a saved one: no `since`.
- A row whose id `cmd.roles.turn` refuses, from before the rules checked them, goes under a
  stand-in id, `way-` and 16 digits of a digest. A row whose own id has that form gets one too.
- A control seat's own turn has a new session each time, the deputy's too: it gets no `since`.

### The deputy

`src/deputy.rs`, `design/v3/9-chat.md` (hgl-ai#3959). The section `deputy` of the rules makes
the seat, on the `host` that it names; no row of `seat` does. It runs one turn at a time over
all threads, in the order of the notes. It opens no topic, also for a note that names a task,
and writes no handoff.

- **The binding is chosen for each turn:** the row of the menu that the note's `model` names,
  else the default, also where the menu has lost the row. Its first free account is taken, at
  the row's effort. An account is free where no hold is on it, `doc.coordinator.accounts` does
  not say `spent`, `stop` or `signed-out` of it for the model, and the check before a turn
  passes. That document's other causes are of a worker's place, or are looked at here (holds,
  the age of a reading). Without the document the bridge's own readings decide.
- **A `note.wake` of the notifier** starts a turn as the owner's words do. It names no model,
  so it takes the default. One to another seat, or from another sender, is terminated. A
  control seat states it as dropped, also where the note waited as the rules gave the
  deputy's name to that seat. It first writes `given_up` (`at`, `why`), a private
  field, into the note's document, and settles a `deliver` that waits as refused. That is
  final: every later override of the note is refused, whatever its seat becomes. A note that
  has its end is not stated again. `deliver` and `move` refuse a wake that is not
  the deputy's.
- **With no free account the note waits,** and the notes after it wait behind it, over all
  threads. The last later note of its own thread that names a model picks for it: where that
  row is free, the note goes on with it. An operator's `deliver` alone passes it. A note
  whose document cannot be read keeps its place too, until that is repaired or the note is
  dropped. The seat's document says so in `waits`, the first note's cause first: `model`
  (the row), `notes`, `for`, `until` where it is known, and `spent` for allowances alone.
  The seat is `limited` where the first one waits for spent allowances alone, else `held`.
  `bridge status` gives that cause. It is looked at again at each step of the loop, so at
  the latest at the next beat.
- **A hold** on the fleet, or one that names no seat, leaves it out. One on its host, its role,
  the seat or an account holds it, and a restart hold as every seat. One on a task does not: the
  note is no work on that task.
- **No session is kept.** `sessions` in the document lists what the turns left, from before
  each turn starts. `seat-<runtime> forget` ends it after the turn, under the number 1 by which
  roles names a session with no topic, and no turn starts meanwhile. One that fails, or takes
  more than `usage_limit_s`, is asked again at the next beat. Until it is done that account
  takes no turn, which would be in the same session; the others do. Where the seat is served
  here no more, this host still ends the sessions that it has, and takes them out of the
  document unless another host serves it. A document that cannot be read, or is another
  seat's, ends none until it is repaired.
- **The request** has `owner_thread`, read just before the admission, and `since`, the start of
  the turn before. A thread that is not there, or is not by its contract, is left out.
- **A turn that dies** has any outcome but `clean`, unless a person ended it. Where it had
  published nothing, its end leaves a row for the note in `again` of the document, and the
  note has one more turn, in its place. The note's own end stays the first turn, and the
  second turn's start does not state it again. A person's end is in `ended_by` of the turn
  before it is answered, so a restart runs no such turn again (as for workers' lines). Otherwise
  the row of the end has `died`, an `evt.bridge.note` that is published with it: `ended` by
  that turn, with a `reason`. `spoke` in the turn has the ids of its events that are out or
  still go: each is written with the event's draft, which a restart sends, and taken out if
  the hub refuses the event. A turn that dies while all of them are drafts leaves a row in
  `undecided`: its note waits until the drafts are settled. With every one refused the note
  runs again; else the end gets its `died`, and `untold` until that is published. The end
  stays in the document until all this is done, where a control seat else keeps its newest
  alone. A seat that is served no more settles this before its release, also after a stop in
  between: `doc.bridge.recovery.<seat>` says whose that is.
- **It may send** `evt.roles.question` of type `message`, `evt.roles.proposed`, `evt.roles.run`,
  `req.owner.find`, `req.forge.find` and the two requests for a log, and nothing else.
- **A proposal** (`evt.roles.proposed`, #3971) is the deputy's alone. The bridge writes the id of
  the turn's note into it as `note`, and refuses one in which the role wrote a `note`, or that
  names another thread than that note's. It is staged and sent again as a message is.
- **It may read,** beside what every role reads, `doc.usage.account.*`, `doc.usage.seat.*`,
  `doc.lander.queue.*`, `doc.deploy.host.*`, `doc.notifier.wakes`,
  `doc.coordinator.accounts`, `doc.coordinator.blocked.*`, `doc.coordinator.triage.*` and
  `doc.coordinator.waiting.*`.
  Every other document of these units is private: among them `doc.deploy.set`, which holds the
  pending requests, and `doc.notifier.item.*`, whose failures can quote the servers and
  addresses of the owner's channels. `doc.usage.cost.*`, `model.*` and `host.*` and
  `doc.notifier.report` are to be added once a unit writes them.

A new session starts at `task-only`, with the task's thread in one text,
read under the state's key tokens. Its parts must agree on task and fold. A
worker or a topic waits while the text is not whole. A reviewer is given the
thread and the notes before beside a saved session too: roles decides whether
its round starts anew. An author (`impl`) is given the thread beside a saved
session, for the comments made since, and not the notes (#3795). A turn with a
saved session is given the versions of the context layers that its binding
keeps (`layers`); one with a new session has none, and roles reads `main`. So has a reviewer's
first round, a retry too, which roles starts anew beside a saved session. A turn's
family is the rules' `models.<model>.family`, and a model without a row takes
no work. Only a topic binding that names no model takes its row's `family`. A
binding that no turn could run under, such as a pin with a login, is neither
stated nor served, with or without readable rules. Each binding that a bind
wrote is stated once by the host that holds it, also after a move.

A bound turn runs `roles turn --request FILE --json --prepared-v1`. Once it
has the tree, and before it acts, roles says on the turn's private endpoint
what it may write and where it starts (`cmd.bridge.prepared.v1`). One guarded
write saves that, the start and the checkpoint of the debt it recovered; then
the start is published, the ownership is read again, and the reply is
`accepted`. The same preparation again is accepted as a repeat, after the same
two steps. `refused` is said only where the document shows that nothing was
saved for the turn. Every other failure is an `error`, which grants nothing.
The bridge guesses no head.

A turn whose command could not start, as the host has no process or descriptor left or
the program is not there, ends as `crashed` with that reason in `error`.
One whose command exits with a failure ends so too. Its `error` is then `roles turn failed:`
and the `error` of the last line that roles printed, masked, on one line and cut to the 512
characters of the event; the log says the same. Where roles printed none, the end has no
`error`. The coordinator counts stated reasons on turns with notes: a reviewer that fails twice
with the same one is reported and not asked again. An implementor's crash on this path has no
result and states no `end_head`, so it does not reach that stop even where both start heads
match.

Both halves of a turn keep the saved binding, head and `can_write`. The end
of a turn that never prepared is decided with its start in one write: both
write nothing, and it owes nothing. One that says it acted all the same, by
its messages alone too, is a crash, and none of its messages goes. Its layers
are not taken, and its handoff only beside the recovery of the debt that it
took up, where that recovery can pay it. A command sends nothing before its
preparation is saved and confirmed, and one that acts before is a crash too: it
proves no binding, and the start and checkpoint that were saved are what the
recovery goes by. A result of a model that the turn prepared not to run is a crash that
proves no binding. The end of a failed turn hands on the `ready_refused` that roles
states, unchanged and whole, also where `error` is cut or a message of the turn could not
be sent (hgl-ai#6700). A turn whose
private fields are lost is recovered from its published start. A writer's end claims that the forge has an unmoved head only where a
round end, a done or the carried head shows it; else it owes that head, also
when a bind displaced it. An owing end states the head committed for it, and
none where the commit itself was refused. The debt of a turn that states no
writing, a probe's, is private: its end names none, and its payment removes
it with no done. A close run again admits no note, so its start names none:
State sets that start aside and takes the end.

The bridge runs alone the newest owed round end that no
run took up. If the forge refuses it again, the next note's turn takes it
up, with the refusal and the committed head. A turn that takes up a writer's
debt, also a Ready pass, prepares only with its checkpoint, and a pushed one
has its handoff at the pushed head. Where the forge refuses every path that is
left, the checkpoint is at the debt's own start with no commit: the debt stays
owed there until a push covers it. The first head that roles names
`committed` is the debt's checkpoint, though its list of commits is empty: a
later refusal never moves it, and only a push of that head pays it. A result
that names another head changes nothing. A push
also pays the committed debts before it, each at its own head: those of its
host, and those that a pushed writer's start stands on, whatever host owes
them. It pays no debt decided after the one it names. The first writer of a
carried task states its `carried` and `wrote`, also where a later bind repeated
neither, or one of the two. An ended or closing task's debt is tried again each
hour, and the clearing waits for it. A closing note waits while its host owes work. A
closing turn that ended busy, or that a restart cut short, runs again after
30 s on a free tree, with the note it kept, and the task ends with the one
that ran. A close whose preparation was not accepted, or whose acceptance
roles missed, whose notes did not all go, whose result shows no action,
or that a bind displaced runs again; each note keeps an id per
close and place, so none goes twice. Work that `--over` left behind stays owed on its
host and keeps the tree there. A restart that cut a turn short runs the
turn's round end alone first, then states the turn failed.

A bridge ends its run whose turn a bind took over or back. A bind after a
note's write settles its answers, and the note does not run. A handoff record
that neither the live document nor a running turn names is removed at take.
A run alone or a close run again starts only for the document's own turn. A worker
whose document cannot be read holds its task's tree. A document that the contract or
the bridge's own reader refuses holds its own seat alone, a control seat, a worker or a
topic (hgl-ai#4393): it starts no turn, its notes wait, the document stays as it is, and
each beat looks at it again. The reader also refuses what a start could not state or send
again: a turn's start, date, notice or end, and a control seat's request. A seat served here
whose document goes bad is held the same way, and the result of its turn is kept until the
end can be written. A held control seat that another host has since taken, or whose
document has another turn, is taken anew as at a start. One that is served on first states
the ends and follows the topics that its document has now. The end that a repair wrote for a
kept result is out before the note is acknowledged. No asker of a held seat is told that no
report came, nor, for a control seat or a worker, for one acknowledgement wait after: its
inbox was not read. A held topic's notes come by its control seat's inbox, which is read on.
A control seat's document lists topics of its own only. A document that is no JSON does not
say whose it is, so each host that looks at it names it. A bind whose
outcome a failure left unknown is answered at its deadline from
the document. A cleared worker keeps its inbox for ten quiet beats, then
marks `cleared_by.drained` and closes it. The bridge's `late-notes` inbox
naks a cleared worker's note until it drains, then drops it, and terminates
the rest; a clearing not yet marked is naked too. A moved note whose drop at a clearing
was written and not stated is stated when its `note.moved`
comes again, with no kind or sender where the hub holds the note no longer. A note delivered again
whose turn's end is not yet published is acknowledged after it is, as is
the note of a turn whose end a bind decided. A binding accepted at bind
time is stated though the rules change; only a pin's host-alone rule is
checked again. A restart drain answers stopped once each worker here is over, can
run nothing, or has stated held. A seat that its document holds can run nothing.

A bind with `again` for a cleared worker starts its next life, after its issue was
opened again (#3785). A clearing not yet stated is stated first, and the notes
here that came for the old life are dropped. The write takes away `cleared`,
`cleared_by`, `ended`, `closing` and the old asks, and marks the new binding
`again`; `bindings`, `voided` and `turns` stay. From that binding on is the life now
(`bindings::life`): the first session is given no note, handoff or debt from
before it, and a push pays none. Old copies of a session are still released, each
by its host. Each life has a clearing event of its own.

A bind's `life` (#4465) is the task's, not the worker's: the place in EVT at which
its issue was opened again. It stays in the binding, and each turn under that binding
gives it to roles, so that tree makes the task's place again. Absent: the first life.
The same step with another `life` is refused.

The bridge also sets `life` in each `req.builder.run` of a seat (#5193), so that a build
makes the place again: a worker's from its own binding, a topic's or a control seat's from
the binding of the task's implementor. What the seat gives there is dropped. While the
implementor's document cannot be read, a build request of a topic or a control seat is
refused.

No bind writes a topic, so its `life` is the one that the binding of the task's
implementor names, read at each note but a closure (#4612). It stays in the topic's
document and goes with each of its turns. A cleared topic is opened again, under a new
binding marked `again`, by a note from after its closure, once that worker is bound in a
later life and its task goes on; any other note for it is dropped as before. This is
judged when the note is looked at, not when it came: one that came after the closure and
before that bind is dropped if the seat looks at it before the bind, and opens the topic if
a hold kept it until after. The topic keeps the closure's place and its clearing
(`before`): a note from before that closure is dropped in the new life too. Where
the topic is not cleared, a note with a closure of its task queued behind it is of the
life that this one ends, and is given no later one. A cleared topic had that closure, so
such a note opens it, and the closure behind ends the new life. A note behind such a closure waits for it, also with a `deliver`. A topic
of a task with no implementor has no later life. While the implementor's document cannot
be read, a note for a cleared topic and a sign-off wait.

A clean end of a worker's turn on a note, so of no round end alone and no probe,
carries `idle` where the worker has nothing open (#3641): the turn sent no role
event but `run` and `limit`, the document lists no ask, no note waits here, and
the turn did not end the task. `idle.refused` has each build or test request that
its service refused, by the relay or from the result, with the reason masked and
cut (the kit's `redact`). It is decided in the write that ends
the turn, so a restart states the same end. A refused ask is not kept or sent
again. No `idle` is stated where a role event may have gone out, or where the
notes are not all known: the inbox is closed, or was just opened and has not
given its earlier notes again.

Private fields: in a running turn `round`, `owed`, `ends_task`, `start`,
`first`, `notice`, `closing_note`, `answers`, `prepared` (what roles said, whole),
`proved` (the forge has its start head) and `retained` (its start was found
published); in a decided one `prepared` and, until it is published, `began`,
its start; `closing.message`; `cleared_by.revision`, the clearing that is
published, and `cleared_by.drained`; a topic's `life`
and `before`; `ways` in a running turn and in a binding. The deputy's: `waits`, `sessions`, `again`, `undecided`, in a turn `spoke` and
`again`, and in a decided one `died` and `untold`.

A message on the hub under the id of a worker's or a topic's turn is its start only where a
bridge sent it, it is valid, and it has the turn's seat, binding and notes in their order;
beside a saved preparation it equals the saved start. Any other is a conflict (hgl-ai#2977):
no bridge states an end of the turn or takes it out of the document, and `seat-documents`
names it. The seat alone is held, and is looked at again at each beat.

Not here yet: `full` and `replay`.

## Source and changes

- `crates/bridge/src/lib.rs`, `reload.rs`, `service.rs`, `dispatch_hold.rs`
  and `seat_lease.rs` supply the seat loop, refresh and hold checks.
  The kit hub replaces the traits of `bus.rs`. A revision of the seat
  document fences the holder. The local lock and activity come from
  `lock.rs` and `activity.rs`.
- `dispatch.rs`, `completion.rs`, `failure.rs` and `inbox_record.rs`
  supply delivery, settlement and failure handling. One guarded document
  per note replaces the release index. Write the running turn first and
  the note second. Recovery undoes a partial start or fails the admitted
  turn. The decided end keeps its publication id through recovery.
- `turn.rs`, `role_service.rs` and `note_send.rs` supply the job, outcome,
  per-turn listener and token. The roles command contract replaces the
  in-process call. Relay and result messages share a role check and the
  journal of asks. Legacy review commands and worker drafts have no
  authorized control sender.
- The restart rule and durable, boot-specific drain answer are new in v3.
  `doc.bridge.drains.<host>` keeps the decisions and publication marks.
  Once a published hold of an earlier boot is inactive, the bridge keeps
  its ID in `doc.bridge.drain-receipt.<host>.<id>` before removing the
  answer by revision. A bridge with older rules sees the receipt too.
  One that cannot be read is written again at the start (hgl-ai#4387): the old value goes to
  `doc.bridge.drains-kept.<host>.<revision>`, the answers come from this host's own
  `evt.bridge.drain`, and what was not published is decided again from the rules. Where the
  events have a gap since the boot, the boot counts as stopped
  (`doc.bridge.drains-unsure.<host>` names it). A value that is not JSON cannot be read
  through the kit, and still ends the start.

A host recovers its retired seat documents under the same lock and
revision check, without subscribing to their inboxes. For an admitted turn
without a saved start, the bridge checks the retained start, note and
notices before claiming the seat. Conflicts leave the seat pending without
renewing its lease on retry. A published start supplies the binding even
if it wins during takeover. With no start or assignment, recovery stamps
the recovering host and a null family.

Retirement records its replay owner in `doc.bridge.recovery.<seat>`
and removes `serving` from
the seat by revision when there is space for a successor's claim, including
the JetStream CAS header. A full seat keeps its existing lease while replay
uses the recovery journal. The lease ages across retries, and settlement
can free space before release. A restart hold
is durable before its first held beat. Wait cancellations save the
request identity and reply in the seat revision that removes the ask.
These receipts are the private field `wait_ends`. A seat of any kind keeps the
newest `wait_receipts` of them (`[bridge.tuning]`): the write that adds one
drops the oldest beyond that number. A receipt has the request as asked, or
its SHA-256 where that is over 4 KiB, so a field that no contract bounds
cannot fill the document. A repeat of a request is answered done
while its receipt is there, and is refused after that.

The document of a control seat keeps its newest end and any that is not marked
published (#2539): the write that adds an end drops the marked ones. A worker's
and a topic's keep every end, which the lander reads.

The shared request consumer locates a turn or wait by the serving seat
document. A remote owner receives the request by revision through
`doc.bridge.run.<host>` and answers in the same slot. Waiters wake on
a revision or slot expiry. A pending build or test ask retains its
draft until a confirmed reply or durable cancellation. After a move,
the new lease holder sends the seat and ask ID to the original bridge
via `doc.bridge.replay.<host>`. Each attempt has a separate entry.
The sender replays the saved drafts concurrently under their original
IDs and identity. Only the current holder updates the seat. An
uncertain outcome leaves the draft for recovery.

### What a turn's relay serves

`note_send.rs` takes `read`, `list` and `send` of `cmd.bridge.relay` (#3669).

- `read` and `list` have one limit for every role but the deputy, which reads more
  (see "The deputy"): `doc.rules.rules`, and what lies under
  `doc.state.`, `doc.owner.thread.`, `doc.builder.build.`, `doc.tester.run.` and
  `doc.rules.archive.`, the kept revisions of the rules. A prefix above one of
  these is refused. A document that is not there is answered `missing`.
- `version()` says which role may send which kind. `req.coordinator.again` is the
  controller's alone.
- The deputy has a list of its own, and sends less than the others (see "The deputy").
- Every role may send `req.forge.find`, at v2: it searches by words, lists issues and
  gives one whole (#5149). It only reads, and what the forge adaptor refuses stays
  refused, such as a private repository. A forge adaptor from before #4550 does not
  know v2, so it no longer answers these roles.
- A worker's `req.forge.write` is a new issue only (`create_issue`), in its task's
  repository and with `unit:*` labels alone, each with a unit's name as
  `file.unit.v1` has it (`^[a-z][a-z0-9-]{0,31}$`, #5223). The bridge puts a first
  line in its text that names the role, task and seat (#4455). A control seat's
  writes go as they are, and the forge unit checks them.
- The role `triage` sends `req.forge.write` at v3; every other role that may send it
  sends v1 (#4554). Only v3 has `close_issue`, so only triage closes an issue.
- A refusal gives the bridge's own reason in one line, masked and cut. An error of
  the hub or of a library gives no detail.
- A request that no unit takes says so, and the turn goes on.
- A request with no answer gives `unknown` with its id. So does a build or test
  request whose draft may be saved, since a replay may send it. An event that is
  not confirmed gives its id in `error` alone.
- `evt.roles.question` names its thread in `about.ask`. A `message` may go to a
  question (`q-`) or to a conversation that the owner started (`c-`, #3867); `ask`
  and `withdraw` name a question. A message leaves no ask open.
- Into a `message` of a control seat, also in a topic, the bridge writes as `note` the id of
  the note that started the turn, where one alone did. It refuses a `note` that a role wrote.
- Into a `message` of a turn that a `note.wake` started, it also writes `title` (the wake's, one
  line, at most 200 characters) and `issue` (`repo#n`, where the wake names both), for unit
  owner to open the thread by (#5138). It refuses a `title` or an `issue` that any role wrote into
  a `message`.

The bridge checks encoded size before saving a role event in `events`
alongside the ask. Identical sends by the same role and sender in one
turn reuse the event ID while the ask is open, even after confirmation
clears the draft. An answer, task closure or confirmed withdrawal ends
the ask. An unknown outcome names the ID. An initial denial becomes a
refusal once rollback is durable.

Staging reserves space for the publication flag and JetStream revision
header. The first send sets the flag by revision, then
checks the seat's revision and lease just before publishing. Replay of the
fresh ID requires the same record lock or a takeover. A successor that claims
the seat before authorization can admit closure and remove the draft. On replay, the holder
checks the retained envelope and body. For a missing event, the sender checks
durable authorization before publishing, using the replay mailbox after a move.
After the sender confirms readiness and protocol support, the holder
proposes authorization in the recovery document and confirms it after
rechecking seat ownership. Closure waits only on confirmed authorizations.
Seat refreshes leave the authorization intact. The original sender serializes
attempts for each ID and fences stale snapshots with the latest authorization. Denial can
settle only while that attempt remains current. On full legacy records,
admission also checks the recovery document, allowing replay without
adding a publication flag to the seat value.
A relay retry that finds its draft removed confirms the retained event
before returning its ID.
Admission defers matching closure until replay confirms publication or a
definite denial with no retained event. Retired seats finish their events
before release without taking new notes.

Upgrade the original sender and every bridge eligible to take the affected
seat before resuming role-event replay or moving seat assignments during an
upgrade. Legacy bridges can claim released seats. An inherited authorised
draft remains pending until its holder and sender support the same replay
protocol. Upgrade a legacy holder before resuming that seat's replay.

The contract tests use the kit command player and memory hub. The
manifest names the note kinds and role events read by ID. The kit player
gives notes to the inboxes that the bridge opens. The tests exercise both the dynamic inbox and event recovery
under manifest read limits. `tests/contracts/workers.rs` runs one or two
bridges with a scripted `roles` and seat adaptor. Live delivery order is
tracked in #2538.

The `integration.toml` recipe runs the contract tests that start the player's program, a
shell or a scripted adaptor (hgl-ai#3362). The live hub test is there too.

## Replies to asks

`src/replies.rs` decides which reply ends a build, test or helper wait (#2665).
A simpler way is proposed in [One fact for each ask](docs/ask-facts.md).
A reply is from the builder's or the tester's identity in the contracts' hub
files (singleton or per host; a host must own the work that it states), is
addressed to the exact seat, and agrees with the request and with the builder's
or the tester's record of the work. A reply that the bridge cannot prove stays
queued and the wait stays, and `src/refusals.rs` keeps the reason: fixed words and ids, no
text of a note or a record. So does a report that cites an open ask for a helper: it
starts no turn before it is proven or the wait is over, at the latest by `helper_report_s`.
A report cites the ask in `about.ask` or in its body, and only one that does in both is
proven. A release pass of a Ready build needs `about.head` too, as roles does.

The saved request has to be the seat's own: its kind, a bridge as sender, the worker's
role, the task and any `notify`. A reply that states another task than the request does
ends no wait, also where the ask's row names none, and a worker's or a topic's result
states the whole task. The work is of the task's repository throughout, and a build that
the seat asked for of its issue; a direct test can run the build of another. The role of a
control seat or a topic is in the ask's row, or for an older row in the start of the turn
that asked. Where the hub has neither, the request has only to state one.

An ask's row keeps `role`, `expected` (`build`, `release` or `custom`), `for` and
`of_build`; roles does not see them. A successful build that awaits tests keeps
its wait. A row from before has none of these and is checked against the saved
request in the record. An admitting turn keeps `claim` until the wait is
retired, and `matched` by note, which `cmd.roles.turn.v3` states. A topic that
takes the reply to its control seat's own ask retires that row under the
parent's lock. Such an older wait and the topic's own for the same task each let
the other's reply pass. Each turn is told of the asks
that the seat's document has as it starts.

Only the bridge that runs a seat's turn writes its handoff: at the preparation and at the
end. A start, a move, a bind and a cut write none, so the stored `role.asked` can list a
wait that is over, or lack the ask that a turn's note answers. The hub keeps five
revisions, so one text is written once: a try again takes the record that is there.

A retry or a `fresh` answers for the ask only where it is the one finished
attempt in force at the same request: two finished retries are both held, and so are
two runs of one event. Where the work, or a retry of it, was replaced, the attempt has to
be the one that `replaced.by` leads to, or one made after that. Where that is another
asker's `fresh`, it has to be the one made again from the replaced work for this ask, or
the one that replaced that `fresh` in turn. An
ask's `ref` can be a later attempt than its request names, where the records lead from the
one to the other.
To find the attempts, a task beside the seat loop follows the build and run records and
keeps in memory what each was asked for, whatever its id says of its age. A look reads
again only the records of its ask, and lists none. It asks that task whether they are all
there: the task lists what the hub has, waits until the index holds each, and wakes the
loop. Until then each pass reuses the pending request for that note. A failed
watch is reopened on demand. A look needs the records to be all up to the last write in
the bucket, which a new record shows by itself. After a write of another key it needs a list
begun after it asked, and later writes of other keys do not hold it up. A bucket that was
made again is read anew.
The bridge looks at the records again just before it claims the note, and that look asks
for itself: the first look's list is no proof for it, nor is one of another note. The
hub has no write across documents, so a replacement that lands between that read
and the claim is not seen. Where that look rests on a list, neither is one from after the
list was begun that the watch has not given yet.

Work that was stopped or not run gives no reply. Once every try at it has ended so,
and none is under way, an `assign` to the worker ends the wait and starts its turn
(hgl-ai#4213), whether it came before that end or after. Until then the note waits
as any other. That none is under way is concluded only from records that are known to be
all, as above. The records are read again just before the note is claimed.
Not so where the record of the last try has `note_owed` (hgl-ai#7373): the `assign` then
waits for that note, so that the author gets the reason.

`note.build.v2` and `note.test.v2` say that an implementor's own `iterate` build, or the
tests planned with it, did not run. Such a note ends that wait and starts the turn, with a
match that has no `result`. The record has to have ended as `not-run` with the same reason,
and to be the last try: none is under way, and every other one is known to be earlier. A
run's `retry_of` names the run before it. Of two builds the later one has the higher
`admitted`, the place in the hub's events at which the builder accepted it. No revision is
asked, as a record is written again after its end, and no host's clock. Where the order is
not known, as between two retries of one run, no note is taken and an `assign` waits if any
that can be the last has `note_owed`. `bridge end wait` is the way out.

A result that a `fresh` replaced, or whose reused source it replaced, counts as no
result (hgl-ai#4635). The note then waits until the attempt that takes over for this
ask is written: the `fresh` itself, or after another asker's `fresh` the attempt that
was made again from the replaced one. For a run that is the one whose `retry_of` names
it. For a build it is the one that the builder's `answer_again` asks for, known by its
whole id. Where several attempts at the ask had the replaced result, one made again
from any of them answers for all. No order is taken from the time in an id, as each has
the clock of the host that asked. No record links a build that was made again by hand:
after another asker's `fresh` the wait for it stays.

A wait for a helper's report has a limit (hgl-ai#4217): `helper_report_s`, read
again at each beat. Once a debug or tests ask is that old, `src/unreported.rs` sends
its asker `note.report.v2`, once for each ask, which says that no report came and
whether a helper is bound to the task. It ends the wait and starts the asker's turn.
An ask that is still a draft, or whose report is already queued here, is left alone.
A report that comes later starts a turn as any other note does.
The coordinator's `note.report.v3`, its refusal of the ask, ends the wait at once.
Either word may state no work. A build or a run that it does state has to be the one
that was asked about, as roles checks too: by the ask's row, or for an older row by the
event that asked. Otherwise the word is held as a report that is not proven (#5190).

Where a turn's events need a sender's seat name, a note from no seat under an
identity with a dot (per host) is named by its unit (`seat-ref.v1`).

## Contract reads and the target of a reply

A contract read (#2691) is the coordinator's `note.assign` to the designer's topic, whose
ID is `note-` and its step. It reads the tree under the claim that a review and a sign-off
take. Its done or blocked goes out with the turn's result, once, under the binding that
took the note. The bridge fills `about` (task, pull request, head, step, and the note as
`ask`) and refuses any other. A done of a turn that did not end clean is not sent. In any
other turn a designer's done or blocked names no step and no ask.

A `note.build` states no unit and no purpose, so the build's record has to be of the
repository, head, unit, purpose, platform, CPU and host that its request names. That
request has to be the one that the wait's row keeps: its draft until the builder or the
tester takes it, and its task and scope, with the private `unit` and `host`, after that. An
automatic test ends a wait only for a build that passed, from the host that the run names.
One that was asked for again also needs the run that it took over from: a retry, one of the
same event without a result in force; a `fresh` run, the one whose record commits it, with
its ID, build and event.

## v2 tests

- `ended.rs:158` `ends_persist_and_expire`: ends and clearing persist in the
  seat document (`a_worker_is_cleared_after_its_landed_turn`). Expiry is
  dropped: a cleared seat's document is the record.
- `assign_drops.rs:128` `drops_persist_and_expire`: a drop is the note
  document's end (`a_quiet_cleared_worker_is_drained_and_its_late_notes_still_drop`).
  Expiry is dropped for the same reason.
- `cleanup.rs:288` `owed_removals_survive_a_restart`: tree removal is the
  tree unit's. A clearing that a stop cut short is finished after restart
  (`a_cleared_topic_that_no_mark_names_is_finished_after_a_restart`).
- roles `hold.rs`: the held seat's notes, the fleet hold, the unreadable hold
  and the ending note keep their names in `tests/contracts.rs`; the
  controller's exemption is `a_hold_that_names_no_seat_leaves_the_controller`.
  Holds are part of `doc.rules` here, so rules that cannot be read hold every
  seat, the controller too. A turn killed on a held seat is not run again: an
  admitted turn has one end
  (`restart_fails_an_admitted_turn_once_without_another_command`).
- roles `priority.rs`, what holds here: a closure passes queued work and it
  drops (`a_closure_passes_a_topics_notes_that_wait_and_they_drop`, and
  `a_hold_stops_the_reply_and_a_closure_passes_the_notes_that_wait` live);
  stream order after a late delivery
  (`a_queue_is_in_stream_order_with_a_bounded_number_of_bodies`,
  `a_control_seats_notes_given_before_a_restart_keep_their_order`); notes that
  wait are kept by each beat and returned by a stop
  (`a_held_seat_keeps_its_notes_until_the_clear`,
  `a_stop_returns_every_held_note`).
- roles `priority.rs`, dropped: a note's `priority` changes no order here, and
  no later closure is looked for before a turn starts. The fake bus, the
  fetcher task and its wake-up are replaced by the kit's inbox. A note is its
  id, not its place in a stream (a stream made again is #3540), and its end is
  its document, not a tree registry's mark.
- roles `build_receipts.rs`: builder receipts and recovery references are v2's
  wire. A reply is a `note.build` or `note.test` matched to its wait, once
  (`only_the_proven_reply_of_a_wait_ends_it_once`,
  `a_reply_ends_its_wait_once_wherever_the_bridge_stops`). There are no defer
  rules here.
