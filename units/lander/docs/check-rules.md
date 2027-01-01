### Checking landing rules

Before Rules publishes an edit of the landing modes, it asks
`req.lander.check-rules.v1` what the edit would break
([contract](../../../contracts/README.md#checking-landing-rules)). The lander
compares both documents over its own service file, landing settings and the
recipes on `main`. It takes no lease, saves no document, asks for no work and
moves no ref. Only `rules` may ask.

- **Scope.** A repository whose `train_repositories`, `compile_ahead` or
  `group_proof` entry differs. After a change of `flow` also each one that
  has the group proof `compile` on either side, by a rule or by the service.
- **Membership.** `compile_ahead` and the proof `compile` need the train.
- **Flow.** `compile` conflicts with each row that has a `land` step and can
  apply to the repository.
- **Plans.** The targets and platforms are those of the landing settings. The
  recipe comes from one `main`, fetched without history into a workspace
  of its own. `compile` needs a step that compiles. Compiling ahead of
  a full gate needs one that makes test programs, also with `at_once` 0. It
  also needs each quick step that the train asks for, with its prerequisites,
  to be reviewed. Nothing selected may run tests, whatever its `compile`
  key says. A target `repository` whose `tests.toml` has a `[release]` needs all
  this for the nightly's steps too.

Example: `demo` compiles ahead and its recipe has only `cargo build`. Setting
`group_proof.demo` from `compile` to `full` is answered with `introduced`:
`compile_ahead with full proof needs a test executable producer in the landed plan`.

A plan that is not read within three quarters of the request's time is
`unavailable`, with the cause. So is a target whose platforms or release plan
are not known. The other faults of that repository are still told. The whole
request is refused where the landing settings cannot be read.

The reviewed commands and `pack.sh` digests in `src/compile_plan.rs` follow
`units/builder/src/lane/compile.rs`. Change both until the kit has the one list
(#7987). A script that is missing here is told as a fault of the plan.

Deploy this responder before the validating writer (#7597). Disable the writer
first on a rollback.
