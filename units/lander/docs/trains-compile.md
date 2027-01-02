#### Compiling ahead

Off unless the repository has its own table or a rule. First roll out Builder with
kept compilation, full gate admission and pack release, Tester with
recovery of admitted runs, and the Forge receiver that verifies kept
gate evidence. Then roll out Lander on every holder. Use the [shared train
setup above](trains.md#shared-trains-6010), including the receiver setting for unit trains. Drain ordinary
gates before enabling this on a repository. For example, with `demo` in
`train_repositories`:

```toml
[lander.compile_ahead.demo]
at_once = 3
length = 8
keep_seconds = 21600
timeout_seconds = 3600
checks = false
```

Set `checks = true` for hgl-ai, where the ordinary builder runs the four
built-in checks. Leave it false elsewhere. The defaults are one concurrent
change, 16 members, six hours of retention, one hour for a missing builder
or unfinished compile, and no built-in checks. The table is live.
The rule `lander.compile_ahead.demo` goes before it: a whole entry with the same
five fields, or `off`. With `off`, or without a table and a rule, the next look
ends what is being built ahead, also a test of it that is under way, and the
group goes on with one ordinary build. The batch
limit still caps length. Lowering either limit leaves pinned work in place.
Zero concurrency holds new compiles. Retention is 1 to 86400 seconds and
applies to new requests. The normal `figures.ask_seconds`, `retry_seconds`
and `recheck_seconds` govern request deadlines, retries and service looks.

Each member compiles on the previous merge. Its place counts once across
all units and platforms. While the current train runs, the next one uses
its predicted tip as the comparison base. The journal keeps request ids,
pack generations and pending releases across restarts. An append keeps
the generation within a stack. Restacking stops the affected suffix and
admits its replacement once each old compile has ended or has its saved
stop. A compile that outlives its pack gets that stop too (#8630).
Restacking waits for no host and no pack release. The release of a pack
whose compile was retried is kept and asked for again in the same way.
Settlement releases the landed packs.
A matching predicted tip keeps the waiting builds. A changed base requires
fresh compiles.

Line 9 puts the admitted test and its build beside the position. The log
retains every pair even for wide gates. A merge conflict ends that ask.
A compile failure goes back only after the lower positions have compiled
and every contributing visit is checked again. That visit needs a new
Ready or an operator request. Capacity failures and missing builders
retry the affected pair within the red train budget. A missing failure
event gets the same timeout as a missing builder. A pending admission
needs a recorded end or a recovered run even after the deadline.
A build whose plan the builder refuses (`invalid-request`, such as
`no test executable producer`) stops compiling ahead for this entry, also
after a restart. Its work ends as with `off`, and groups go on with one build
each. Health names the build and the reason while the stop lasts. Correct the
recipe, then set `off` and the entry again, or change the entry.
Repeated refusals of a request appear on line 5 and in health.
The full gate
tests the kept tip and requires a release verdict for each target. An
admission remains valid after the reservation expires. Failed tests use
the existing [red train search below](trains-red.md#a-red-train). For rollback of the programs, drain with
the [train procedure above](trains.md#shared-trains-6010) before reverting the readers.
