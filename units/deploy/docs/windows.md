# The pair command of Windows

`hgl-ai-deploy-windows` rolls the pair of one unit on this host, and brings the version before back.
An administrator runs it. No order of the fleet reaches it.
`src/pair.rs` decides, and `src/windows.rs` does the steps over the service manager.

```
hgl-ai-deploy-windows look UNIT
hgl-ai-deploy-windows roll UNIT COMMIT.BUILD FILE SHA256
hgl-ai-deploy-windows back UNIT
hgl-ai-deploy-windows mend UNIT
```

`COMMIT` is the commit that the program was built at, as its `up` states it. `BUILD` is the ID of the build.
Each takes `--json` and `--host-file FILE`.
The result goes to standard output, and each step to standard error as it begins.
Exit 0: done, and the pair needs nothing.
Exit 1: refused, or not done.
Exit 3: done, and the pair still needs what the text says. `look` ends so too, also where the journal cannot be read.
Exit 10: the hub is away.

A pair is two services, slot `a` and slot `b`, of which one is in charge.
Windows does not let anybody replace the program of a running process, so each slot has a program of its own.
Beside each program is a mark: `fresh`, `proved` once it was in charge and healthy, or `rejected` while `back` replaces it where it is.
The journal says which slot is in charge, by the rules of `src/slots.rs`, which the Mac's helper uses too.

| Word | What it does |
| --- | --- |
| `look` | Says which slot is in charge, what `back` goes to, whether the old process still works, and what the pair needs. It changes nothing. |
| `roll` | Puts the new version into the idle slot and starts it beside the old one. Once it is healthy it is in charge, and the old one is told to stop. |
| `back` | Does the same with the version before, which the other slot still has. |
| `mend` | Ends what was cut off. |

Each is a function of the two slots, the journal and health, and gives a list of steps. None of them waits for health.
Where health decides how it goes on, the list ends and names the slot. The command finds out the health of that slot and looks at the pair once more. If the healthy process is still there, it gets the steps that follow.
If the slot is not healthy, the command has failed. Where the other slot can stand in, the list has two steps ready for that, and the command does them with no other look before: the slot is disabled, and then the journal says `fail`. If Windows does not disable it, the journal stays as it is and the command fails: run `mend` again.
It does the steps in order and stops at the first that fails.
If a step of a `roll` or a `back` fails, the command mends the pair at once and ends with exit 1.
So a version that does not get healthy goes by itself. In a `roll` the old process serves all that time.
Only if the hub is away or does not answer it leaves the pair as it is: nobody can tell then what is healthy. That is looked at before a silent or ended version counts as failed. Run `mend` once the hub is back.

**After a cut of a `roll`**, also by a restart of the host, `look` says `mend`, and `roll` and `back` refuse until that is done.
The same holds for a `back`.
Only where the slot in charge is unhealthy, a `roll` may follow at once.

| The journal | What `mend` does |
| --- | --- |
| `start b` | `b` was not healthy yet: it is ended, and `a` stays in charge or starts again. |
| `switch b` | `b` was healthy: it takes over. If it is unhealthy by now, or does not start at boot any more, it goes as above, in the second case also if it is healthy again. |
| `fail b` | `b` failed: it goes as above. A restart of the host starts `a` and not `b`. |
| `a` | `a` starts again if it is down, and is proved if it was not. If it is `rejected`, it gets the version of `b`. `b` is told to stop if it runs. If `b` has a proved version, and runs or starts at boot, it goes on so until `a` is healthy. If `a` fails, `b` is in charge. |
| missing or unreadable | It refuses. Write `a` or `b` into it by hand. |

- A `mend` that is cut off is repeated.
- A restart of the host at any moment starts a slot that may serve, if one of the two had a program before the `roll`.
- On an empty pair, with no program in either slot, nothing served before the `roll`. A restart starts nothing until the new version is healthy and set to start at boot. A `mend` before the journal says `switch` leaves the pair empty: `roll` again.
- Where the new version has to go, `mend` first disables its slot and then writes `fail`, but for the one step below. If the version is not healthy when `mend` itself asks after `switch`, the command does both at once. Once the slot is disabled, also if the power fails before the journal says `fail`, neither a restart of the host nor another `mend` starts that version, and one that was proved stays proved.
- One step comes before these two where the old slot has a program but does not start at boot, whether the journal says `start` or `switch`: `mend` first turns its start at boot on. After a restart between the two, the new version still starts if it was already set to start at boot.
- A failure is not known after a restart if the cut came before the slot was disabled. If the journal says `switch` and the new slot still starts at boot, the new version then starts and is checked once more.
- The old slot keeps its start at boot until the switch is over. So to disable the new slot is enough to let the old one serve alone after a restart.
- A new version that was not proved is removed. The version before stays on the host until a `roll` has put another one in its place.
- A slot in charge without a program gets the one of the other slot. If there is none, `look` says `roll`.
- `roll` and `back` do not need a healthy slot in charge, as they can be the way out.

**The old process** finishes its work, and nobody waits for it.
Until its end `roll` is refused.
`back` does not wait: it ends the slot in charge, with its work, and starts it with the version before.
If that is cut off, `mend` goes on with it.
From before that end until the slot in charge has the version before, it is disabled. So neither Windows nor a restart of the host starts the rejected version.
The other slot starts at boot from before that end until the slot in charge is healthy again. If it serves by then, after a restart, it is told to stop only after that.
If the slot in charge does not get healthy, it is disabled, the journal says so, and the other slot is in charge. It has the same version. If its old process still works, it starts again after that.
If the power fails once it is disabled and before the journal says so, a restart starts only the other slot, and `mend` tries the slot in charge once more beside it.

## How a step is done

- **One command at a time** works on a pair, by the file `lock`. `look` takes no lock.
- **The program** is copied beside that of the idle slot and its SHA-256 is taken from the copy on the disk, before anything else changes. It is compared again just before the copy takes its place.
  A slot has a program only where the text beside it names one with the SHA-256 of the file. A cut between the two files leaves the slot without one.
- **The start** of the idle slot is on demand. It starts at boot only once it is healthy.
- **Healthy** means, of one process and within `healthy_seconds`: Windows says that the service runs, an `up` came after the start with this host, the process ID of the service and the commit of the release, and the health answer with the ID of that `up` has no check that fails.
  An answer of the other process does not count. A process that ends meanwhile has failed, also if Windows starts it again. So the service is looked at once more after a good answer. An answer after `healthy_seconds` does not count.
- **A start that Windows refuses** is a failure of the slot where only the service, its program or its account can be at fault, as after a failed logon, or where it is disabled.
  After any other error, such as a timeout of the service manager, which another service can cause, the command fails and judges no version. Run `mend` again then.
- **`look`** has no start to go by. It knows a process by the ID that it was found healthy with, or else by its commit. If both slots run the same commit and the ID is not known, or only the other process answers, health is `unknown`. No answer at all once the process is older than `healthy_seconds` is `bad`.
- **A slot that is not in charge** is disabled, so that Windows does not start it again after a crash. `mend` does that first, if a cut left it on demand.
- **To end a slot** the command disables it, tells it to stop and then kills the process. Windows takes that for a crash, and starts no disabled service again.
  Windows vouches for the process ID of a service only while that runs. So the command holds the process before the word to stop. While the service starts or stops, the held process has to run the program of the slot, and the service manager has to be its parent. A step of the tester runs the same program, but its parent is the tester. If that cannot be shown, nothing is ended and the command fails.
- Each change is on the disk before the next step, also one of the service manager.

No worker on Windows reads the journal at its start (hgl-ai#7355).
So a host that restarts within a switch starts both slots, as long as both start at boot. The one that gets the lock of the unit takes the work, and `mend` settles the pair.
A version that failed is disabled right before the journal says so. So a restart between these two, or later, starts only the other slot, and no worker has to read the journal for that.
Once a worker reads the journal, a slot that it does not select has to serve still where the slot in charge does not start at boot, as in a `back` beside an old process.

## The setup of a pair

By hand, as administrator, once for each unit.
The two services have the same account, settings and root of the worker (#6347).

1. Make a directory for the pair that only administrators can write to and the account can read, with the directories `a` and `b` in it, and no link on the way.
   Write `a` into the file `journal` there.
2. Make the two services. Each has a process of its own and starts the program of its slot, whose path is in quotes. Both are disabled. In PowerShell, which asks for the password so that no command line has it:

   ```
   New-Service SERVICE-A -StartupType Disabled -Credential (Get-Credential .\ACCOUNT) -BinaryPathName '"PAIR\a\PROGRAM" ARGUMENTS'
   sc.exe failure SERVICE-A reset= 86400 actions= restart/10000/restart/60000/restart/300000
   sc.exe failureflag SERVICE-A 1
   ```

   `ARGUMENTS` are `builder serve --service` or `test serve --service --host-file FILE`.
3. Put this into the host file that the command reads:

   ```toml
   [deploy]
   host = "HOST"            # as the unit's `up` has it
   hub = "ADDRESS"          # of the hub, with its scheme
   credential = 'FILE'      # of an identity that may read `evt.UNIT.up` and ask for health, as deploy's

   [deploy.windows.tester]
   root = 'PAIR'
   program = "hgl-ai-tester.exe"
   a = "SERVICE-A"
   b = "SERVICE-B"
   healthy_seconds = 300    # the default; from 1 to 3600
   ask_seconds = 10         # the default; from 1 to 60, for one answer of health
   ```
4. `roll` the first version. It goes into slot `b`.

A service with another program, an account that differs or a shared process is refused.

The pair command uses local waits. Each invocation opens the hub for its own
work and has no saved effective rules values to reuse after a refusal.
`healthy_seconds` bounds ordinary service stop and the wait for a healthy
start. The command polls once per second and uses 60 seconds for the wait
after a kill, file replacement retries, and the diagnostic hub tail probe.

## Build and test on Windows

Windows is no platform of this unit, so its gate does not build the program there.
It has not run on Windows yet. Nobody installs or uses it until both commands and the trial have passed there. Their results go on hgl-ai#6347.
The operator runs them from `main`: a build on the Windows host runs beside the build service and can read its key, so only landed code is built there.
Run this in `units/deploy` on the host, with the MSVC tools:

```
cargo test --locked --bin hgl-ai-deploy-windows
cargo build --release --locked --bin hgl-ai-deploy-windows
```

The library of deploy is of Unix. The program takes `image.rs`, `pair.rs`, `slots.rs` and `windows.rs` by their paths, with their tests.
The tests play the service manager and the hub. Only `src/windows/native.rs` calls Windows. Its test reads its own process, and none asks the service manager.

## The trial

For #6347, with a tester or a builder that does no real work. `T` is `hgl-ai-deploy-windows`. Two versions are needed.

| | Do | See |
| --- | --- | --- |
| 1 | Both commands of the section above | The tests pass |
| 2 | `T roll` of version 1, then `T look` | `b` in charge, good, starts at boot. `needs: nothing` |
| 3 | End the process of `b` in the Task Manager | After 10 s Windows starts it again. `T look` says good |
| 4 | Give it a job of some minutes, then `T roll` of version 2 | The command returns before the job ends. `a` in charge, `b` finishes its work |
| 5 | Wait for the job, then give another | One result of the first. The next job runs on `a`. `b` is stopped |
| 6 | `T back`, then `T roll` of version 2 with a wrong SHA-256 | Version 1 in charge. The second is refused and changes nothing |
| 7 | `T roll` of version 2, and end the command with Ctrl+C at `healthy within` | `T look` says `mend`. After `T mend` version 1 is in charge |
| 8 | As 4, and `T back` while the old process still works | The slot in charge has version 1 again. The old process goes on |
| 9 | Restart the host | The slot in charge serves, and the other one is stopped |
| 10 | `sc.exe stop` of the slot in charge | It ends in order and Windows does not start it again. `T mend` starts it |
