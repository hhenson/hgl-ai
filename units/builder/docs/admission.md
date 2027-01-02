# Admission of steps: jobs, memory and figures

`jobs_by_step` overrides the recipe's `jobs` (or legacy `min_jobs`).
Otherwise `step_jobs` defaults to 8, limited by the step's memory budget.
Each is a ceiling clamped to the execution host when its size is known.
The operating system shares processors. SDK preparation uses the same default ceiling.
To replace a host's overrides while it runs, use

    hgl-ai rules set builder.jobs_by_step.HOST '{"test":12,"fmt":1}' --reason TEXT

Use a positive count. With `memory_per_job_mib`, the
count times that estimate must fit `job_budget_mib` or, if absent, the step's
memory cap. Host settings accept 1 to 1024. The console and `hgl-ai build resources`
show slots, slots in use, waiting, CPUs per step and load. JSON includes
overrides. Waiting steps use the new settings. Running steps keep their original counts. `build status` shows the wait and the
jobs held by each run and step at the last check, including other builds
in the pool. Lanes without a step pool resolve counts at
recipe preparation. An SSH lane reads the processor count on its remote.

For local step admission set `resources.concurrency`, the builds at a time.
Each figure of the admission rules is a setting, named as in v2 (whose
`step_memory_gib` is `step_pool_gib` here). 0 switches its rule off, except for
the times in milliseconds and the positive job count.

| Figure | Default | Rule |
| --- | --- | --- |
| `step_pool_gib` | 0 | The pool's size, at most what the reserve leaves. |
| `step_reserve_gib` | 24 on Linux (at most a quarter of memory), an eighth of memory on macOS | Memory the host keeps outside the pool. |
| `step_idle_wait_seconds` | 1800 | How long the first step may wait solely for available memory in an idle Linux pool. |
| `step_idle_min_percent` | 50 | Percentage that must be free for a job estimate equal to the whole pool to start alone. |
| `step_backfill_seconds` | 120 | Backfill window for legacy requests. |
| `step_count_percent` | 100 | Percentage of a measured peak plus margin charged to the pool, 1 to 100. |
| `step_small_mib` | 1024 | A measured peak at or below this many MiB before margin and scaling skips the memory wait. The grant still counts. Zero disables this. Also limits legacy backfill. |
| `step_small_total_mib` | 4096 | Combined limit for legacy backfill, which stops after twice `step_backfill_seconds`. |
| `step_growth_percent` | 25 | Linux: the pool and `MemAvailable` each hold back this share of the growth still expected of all running steps. |
| `step_growth_largest_percent` | 100 | The least held back, as a share of the largest growth of one step. |
| `step_peak_margin_percent` | 10 | Added to a step's highest recent peak to give what it reserves, in percent of the peak. |
| `step_peak_margin_mib` | 256 | The least that is added, at most 1048576. |
| `step_unmeasured_gib` | 32 | What a step without a measured run reserves if its recipe sets no `memcap_gb`: 1 to 32. |
| `step_peak_runs` | 10 | The measured runs that count as recent, at most 1000. A very high peak drops out after that many. 0: each step reserves as before its first run. |
| `step_peaks_kept` | 50 | The measured runs kept for each step, at most 1000 and never fewer than `step_peak_runs`. A higher value keeps more from then on; a lower one drops the oldest at the next run. |
| `slots` | `concurrency` (at least 1) | Builds at a time. |
| `step_jobs` | 8 | Default CPUs per step, capped by the host and the step's memory budget. |
| `step_max_parallel` | 8 | The steps that one build runs at a time. |
| `step_poll_ms` | 1000 | How often a waiting build looks again for what another builder process released. |
| `step_artifacts_mib` | 256 | What the artifacts of one step may take together, and each packed program or test file alone. 0: no limit. |
| `step_artifacts_listed` | 20 | Maximum artifact paths kept in each step (and failed attempt) of a build record and its messages. 0: no cut. Complete inventory is kept in `artifacts/@artifacts.txt`. |
| `resource_store_mib` | 1024 | Total retained resource archives per host, also without a step pool. Lowering the limit evicts idle entries immediately. Zero removes the limit. |
| `step_wait_report_gib` | 4 | How far a memory figure of the pool moves before a waiting build writes its record again. 0: each move counts. |
| `build_cpu_weight` | 100 | Linux: the CPU weight of an ordinary build, 1 to 10000. See [Shares of the processors](shares.md#shares-of-the-processors). |
| `gate_cpu_weight` | 400 | Linux: the CPU weight of the gate of a landing, 1 to 10000. |

With a step pool a step reserves what it was measured to use (hgl-ai#4399): the highest
peak of its recent runs plus the margin, scaled by `step_count_percent`
and rounded up to bytes, at most its limit or the pool. Estimates for extra
jobs stay whole. The memory limit is unchanged.
The runs that count are those of the same repository, unit, step and
purpose on this host, passed or failed. Until this purpose has a measurement,
take the same number of recent runs across purposes here. A step that was
stopped does not count.

- On Linux, waiting checks share one second of memory readings. Two
  passes over the processes bracket the available memory reading for
  all running steps. A start requires a fresh reading under the pool lock.
- On Linux that peak is the anonymous and shared memory (tmpfs files too) of the step's
  cgroups, read every 0.5 s (hgl-ai#3068). The page cache is not in it, as the kernel
  takes that back. `peak_bytes`, which has the cache in it, counts for a step with fewer
  than four readings, one that its memory limit ended, one with a cgroup that may be its
  own but shows no nonce of the builder's commands, and one known only from a build's record.
- Before its first measured run a step reserves its recipe's `memcap_gb`, and without
  one `step_unmeasured_gib`. If the recipe has `memory_per_job_mib`, that times the
  jobs is reserved instead.
- A peak counts with the jobs of its run: with that estimate, each job that a step gets
  beyond those of a measured run adds it to that run's figure (hgl-ai#4461). The step waits
  for that reservation.
- A step whose peak is above the pool reserves the whole pool. On Linux with
  `step_pool_gib` 0 that much is never free, so such a step starts with what is free
  once no other step runs in either builder of a handover (#4491). A job
  estimate equal to the whole pool can also start alone if at least
  `step_idle_min_percent` is free. It reserves the full pool and all its
  jobs. Smaller estimates must fit in full. If an idle pool remains short
  of memory for `step_idle_wait_seconds`, the request ends as not-run and
  releases its place in both builders.
- The limit that ends a step stays `memcap_gb` (32 GiB without it), on macOS at most the
  pool. A step that uses more than it reserved goes on, and its new peak counts from the
  next run.

On macOS the pool counts each step's record. One of a builder that is gone, which holds no
file in `ledger` any more, pauses the pool until its command is ended. One of a living
builder whose ledger does not cover it closes the pool until a restart.

An SDK installation reserves 32 GiB. Once its installer runs it is charged as a running
step is: what it holds, and a share of the growth still expected.

The build's record has both for each step, `reserved_bytes` and `peak_bytes`, and `build
status` shows them as `reserved` and `peak`, the latter with the limit. `peak_bytes` is the
kernel's peak with the page cache in it, so it can be far above what the next run reserves.

`step_artifacts_mib` is no admission rule. It also holds on a lane without a
step pool, and for each step that ends after a change. A step passes only with
every file that its `artifacts` match (#3897). One that does not fit, one past
the 100 files of a step, and a link or a directory fail it. The reason names the
file, its size and the limit. There is no retry, which would leave out the same.

A copy that fails for a reason of the host, such as its disk or the ssh
connection, is tried again for `waits.artifact_copy` (#4038). If it still fails, a
step that passed ends as not run, and so does its build: that is no verdict on
the change. The reason names the file and the fault. The same holds for the
packing.

The host file's `resources` holds the figures at the start. It is install's,
so only the owner changes it. The owner's channels and the operator change a
figure while the builder runs, with one command:

    hgl-ai rules set builder.slots.HOST 4 --reason TEXT
    hgl-ai rules set builder.step_jobs.HOST 8 --reason TEXT

`null` in place of the value brings the host file's figure back, and `hgl-ai
rules revert` undoes a change. The builder follows `doc.rules.rules` and
applies a change to waiting steps at once. A running step keeps its grant.
The builder checks all of a host's figures together: with a bad one, or with
`builder` or a known figure in another shape, the last good set stays in
force. A pool that is smaller than the host file's and too
small for a built-in check is bad too, and the refusal names the check.

A step that asks for more than the pool ends as not run only if the pool was
never that large since the builder started. Where a figure made the pool
smaller, the step waits for a larger one and holds no other step back. Its
build keeps its place among the builds at a time.

After a restart with a bad set in the rules, the last good set is in force
again: what it `set` goes over the host file's figures as they are now, if this
host can have it (#3319).

`build resources [HOST]` prints a summary table of each host's limits in force,
rules revision, and refusals or unknown keys; with `--json` it shows the full
`doc.builder.resources.<host>` document, including all figures in force, `since`,
`rules_revision`, what the rules `set`, `pool_bytes`, `refused`, `unknown`, the
`retry` wait in force, and the `owner` epoch of the start that wrote it. A start
writes the row once it has taken over, and a former builder writes it no more. The
builder logs each change with the old and the new value. A row that the hub does not
take is written again later, and the figures change all the same.

A start reads the peaks from the hub's records of this host's builds. The builder
processes of a lane share those of their steps in `ledger/.peaks.v2`, so a handover
loses none. The newest runs are those whose step ended last; its time is in the build's summary (`peak_at_us`). A
write that fails is tried again at each admission check and before the
process ends.

During handover ordinary steps in a new pool wait while an earlier live
pool has a queued step. Gates can start as soon as memory is free. Both
pools count running reservations under the pool lock. A gate that joins
an outgoing build waits for its result and leaves its priority unchanged.

While a ready step waits, the build's `status.json` records the first such
step under `admission`. It includes the requested `jobs`, the reason
(`memory-pool`, `mem-available`, `backfill` or `paused`) and the measured
pool figures. The `other_jobs`
map lists the counts for additional waiting steps by name. The builder logs
the first wait. A change to the requests or the reason
updates the report. Memory readings use `step_wait_report_gib`. An SDK installation that
waits for memory before the first step shows the same, as the step
`SDK installation`. `build status` reads the wait from the hub.
