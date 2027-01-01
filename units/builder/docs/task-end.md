## At task end

Tree names the opening of a task's place in each answer to `make` and `copy`. The builder
keeps it in the build's record under the host (`openings`), with the time at which EVT was
made and how far EVT was once tree had answered. At task end it runs
`tree remove KEY --opening OPENING --id ID --json` for each opening on record from before the
end, the newest first, until one is removed or no place stands. `ID` is the id of the
coordinator's decision. Tree compares the opening under its lock and leaves another one
(`other-opening`). So no journal guards the removal: an end that comes again, or whose outcome
was not saved, finds another opening, or its own id on record (hgl-ai#6654).

The end is the event that the decision names in `trigger`, the landing or the forge's closure.
The decision itself can come after the task was opened again. The builder reads that event at
its place in EVT, so it consumes `evt.forge.issue` and `evt.forge.pr`, and does nothing when
one comes. When the decision names `trigger_evt_created`, that instant must match the creation
time of today's EVT. This proves which EVT holds even a first closure. A landing must still
match the decision's PR and head. Without the stamp a closure needs a previous end of the same
task in this EVT whose decision has a lower place (`ended_told`). The coordinator tells of each
end before the task can have another. Delivery order alone proves nothing. An unproven end
leaves the checkout to the operator and the builds running.

When resuming cleanup, each builder also looks for missed decisions from the oldest outstanding
opening on its host. One scan covers all tasks, up to the tail seen at the start of the look.
After 512 steps the owner yields and schedules another look. At the tail it continues to
check every `kept_retry`, even on a quiet host. If a build saves an opening after the scan
passed it, the next look goes back to the place that opening recorded. A restart can repeat
the scan. Only an applied decision with a verified trigger goes through the usual cleanup
and artifact waits. If both deliveries were missed, an explicit unit list in the verified
landing can prove that no artifacts were due. Missing unit information leaves the wait in
place. Neither a closed task in State nor a checkout in tree's list proves an end.

The task's record keeps the event's place, its time and the time at which EVT was made
(`ended_seq`, `ended_at`, `ended_evt`). They bound each retry, that after an override too:

- An opening is from before the end if EVT was not at the event's place yet, or was an earlier
  EVT, when the build recorded it.
- The end stops and clears the builds that were asked for before it, and none since. Each
  build's record keeps how far EVT was at the ask (`admitted`). A later request without
  `life` can proceed by that stamp alone. A later request that names a life before the end
  in the same EVT still cannot start. A build of an earlier builder has no stamp and counts
  if its record was last written before the end.
- A landing and its decision belong together by the landing's place, in either order, also
  where the landing names only its PR and is kept under that number (`landed_as`). The end
  waits for the artifacts of its own landing, and for those of a landing before it that is not
  worked off (`earlier`), also while the landing itself has not come.
- An owed removal is dropped once EVT is another one. The builder looks at EVT again right
  before each removal, after all waits, and until tree has answered makes no checkout for the
  task.

**Make EVT again only while every builder and every bridge is stopped.** The builder's look at
EVT and tree's removal are two steps, and tree does not know EVT. If EVT were made again between
them, a bridge could take the place and let it go at the same life number. Tree would keep the
opening, and remove a checkout that was opened again. With all of them stopped, a tree command
that was issued is over before EVT changes, and no bridge can take the place in between.

Where nothing proves which checkout has ended, the builder removes nothing. The task's record says why (`left`),
the log names the place, and it stays for the `tree-remove` override. That is so where:

- the decision names no event, as after the operator's word, or one that EVT no longer has or
  that did not end the task;
- the task was closed, and nothing shows that the closure is of this EVT;
- the end was recorded by an earlier builder and not carried out;
- EVT was made again after the end;
- EVT no longer has the landing, and its artifacts are not on record;
- the place stands in an opening that is not on record, and a build that had the place before
  the end has none on record either. The build is from before tree told openings, the builder
  stopped between tree's answer and the record, or the first build of the place was still being
  prepared at the end.

A record of an end by an earlier builder removes nothing, and still keeps builds of that life
from starting again, but none that was asked for in an EVT made since its last write
(`ended_before`).

A place that only a turn had is the bridge's to clear.

<a id="left-places"></a>
### Left places

The builder looks for the places of finished tasks that no end removes any more, after each change and every `waits.left_look` (hgl-ai#7349).
It writes them to `doc.builder.left.<host>`, each with its reason, its size, whether it is in use and since when its task is over.
`hgl-ai build status` alone shows a line for each host: how many, how large, the oldest and the reasons.
`hgl-ai build left [HOST]` lists the places.
The `left places` check of `health` warns while there is one.

A place is on the list if State does not have its task open, no build of the task that has it here is to end yet, and one of these holds:

- the task's record has `left` or `waiting_for_salvage`;
- the record says `done`, and the place still stands;
- a build of the task had the place here, no end of the task is on record for this host, and State has the task closed.

A place whose removal is still owed is not on it.
This list proves no end, and the builder removes nothing by it.

35 places of finished tasks once held 175 GB on one host.
The records of six of them were read.
The builder had left each on purpose: five as an earlier builder had recorded the end without its event, one as no build had on record that the place was opened before the end.
Nothing had failed, and neither reason comes from the spelling of the place's name.
The records of the other 29 were not read.

The size is the length of the files, a file with several names once.
Where files are compressed or share blocks as clones, as on APFS, a removal frees less.
A place has the task's trees and the checkouts of its readers: it is in use while any of them has a user, and its size is that of all.
The size of an idle place counts for `waits.left_measure` while it has the same checkouts, and one in use is measured at each look.
Where a directory cannot be read, or with a remote executor, the place is told as not measured.

`hgl-ai build override tree-remove --left HOST --reason TEXT` asks for each place on the list by an `override tree-remove` of its own, one after the other, and tells what came of each.
Tree saves what is not on the forge and refuses a place in use.
The builder gives each listed place a name (`ask`), made of the place, its life, its opening, its trees and the end on record.
The ID of a request has that name, a hash of what is asked with its reason, and a number.
With such a request, once it holds the cleanup lock and the fence of the place, the builder judges the place again.
It refuses if the list would not give that place that name any more: the task was opened again, a build is to use the place, or the place is another one.
A place whose task State does not have as closed gets no name, and `hold` says so. Name it in `override tree-remove PLACE` if it is to go.
State follows the forge: an opening that State has not read yet is not seen. Its idle place can go then, with its work saved.

Another process, as a bridge, can change the place after that look.
Tree therefore gets what was judged, and checks it under its own lock.
That is the opening in tree's list: a place that was opened since stays, in the same life too.
Where the list gives none, it is the last opening that a build has on record here, unless the end found the place in none of those.
Where neither gives one, it is the life: a place of a later life stays.
An opening that the list gives only after the place was listed is a change, and the builder refuses.
Tree lets a removed place be made again in the same life only after a `tree reopen` by hand.
The life does not tell such a place apart, the opening does (hgl-ai#7391, hgl-ai#7756).

After a request without an answer the command asks for no more, and names the request.
The same command goes on with that request, as long as the place is listed as before and the reason is the same.
It prints the `override tree-remove PLACE --id ID` with all its options that asks for exactly that request again, also once the place is off the list.
`status --salvage ID` shows where its work was saved.
A request that was refused, also by the kit as it came late, is spent: the same command then sends one with the next number.
If a request may have begun on a place, in this life and opening, and tree's answer is not on record, the builder takes no other request from the list for it, whatever its reason.
`hold` names that request: ask for it again by its ID, or check the place by hand, as below.

If tree reports `not-on-forge`, the builder acknowledges the event and saves the pending
cleanup. The task's logs and artifacts remain available across restarts,
as they do for a place that is left.
Only the operator's `tree-remove` override passes `--salvage`. It records
the path tree returns for saved work and finishes pending cleanup, keeping
any artifacts still used by a successful build of main.

For a task, the builder keeps new local checkouts of that place waiting while
it reads the opening and the life, records the affected builds and asks tree to
remove it. It passes the listed opening. Without one it passes the life,
including zero, and leaves it out when tree cannot tell the life. This lets
tree keep a damaged place whole. The salvage journal keeps that choice, and a
request that comes again makes no other.

If someone manually reopens the task in the same life between the builder's
last look and removal, tree can remove the reopened place, unless it was
asked by the opening. Tree saves the
work before removal so the operator can restore it from the saved path.

`hgl-ai build status --salvage ID` shows the request ID, task and tree's
answer in the builder's salvage journal. After an interruption the builder
uses that answer to finish updating the original builds. If the override
reports no recorded answer, the builder does not retry removal. The operator
checks the place and runs `hgl-ai tree remove PLACE --salvage` by hand.

The builder asks `tree list --no-size`: the walk for the sizes takes minutes on a
host with many checkouts (#6569). A tree from before that option is asked without it.

Tree refuses a removed place to a build of the life that ended. After the issue
is opened again, the asker names the new life in `life` of `req.builder.run`,
and the builder gives it to each `tree make` and `tree copy` for the task.
Without it the builder names none (#5192).

The operator retires and resumes a builder by an override
([Past a stall](../README.md#past-a-stall)). With no builder up to do that, and until #2411
for the others, run `builder drain`, `retire`, `resume` and `handover` on
the builder host as the service user with the same host file as `serve`.
These four controls use the builder's hub identity to update its private
control record at the revision read. For a builder that is down, run
`drain`, `retire` or `resume` with `--host HOST` on one of its peers.
A run returns the build id. There is no foreground build or wait command.
