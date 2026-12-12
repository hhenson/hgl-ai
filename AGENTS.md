# Project rules

- Keep documents, issues, and reviews terse. Put open decisions in this
  repository's issues.
- Keep coordination primitives independent of single-host filesystem paths.
- Report validation with its scope (unit tests vs live NATS JetStream).
- Keep host details, credentials, and local paths out of tracked files.
- Unit tests make no wall-clock assertions (hgl-ai#305): application-owned
  deadlines (retry intervals, ack waits, barrier expiry, lease refresh, grace
  periods) run on paused Tokio time (`start_paused`/`advance`) or an injected
  clock; real-time and real-process cases live in the `integration-tests`
  tier; condition waits use generous watchdogs, never tight deadlines.
  The recipe's `test-time` step holds the ratchet on real time and real processes
  in the unit tier (hgl-ai#1072): a new sleep, wall-clock read or process
  start in unit-tier tests needs a baseline entry, and a count never rises.
- Tests wait on events: no new sleep, polling loop or time-out in any tier
  (hgl-ai#1941). The `test-sleeps` step counts them; a count never rises.
- Farm code is Rust (hgl-ai#1444). Python, Ruby and Perl prototypes go in
  `scratch-prototypes/`; the `structure` recipe step refuses those files
  anywhere else, and any farm reference to that directory.
