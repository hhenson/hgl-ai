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
- **Checks.** `checks` of `compile_ahead` asks for the built-in `checks-*` steps
  and requires `[lander].judge_repository`, where the builder generates them. On
  that repository the landed recipe may not define its own `checks-*` steps.
  Reviewed fallback plans for missing units apply to `[lander].judge_repository`
  (and the `kit` and `contracts` areas) alone.

Example: `demo` compiles ahead and its recipe has only `cargo build`. Setting
`group_proof.demo` from `compile` to `full` is answered with `introduced`:
`compile_ahead with full proof needs a test executable producer in the landed plan`.

A plan that is not read within three quarters of the request's time is
`unavailable`, with the cause. So is a target whose release plan or a file it
needs cannot be read, and one with a `left_out` platform. Faults of the other
targets and of the platforms in `verdicts` are still told. The whole
request is refused where the landing settings cannot be read.

The builder, the lander and the forge receiver share the kit's
`compile_command` list to classify commands, select steps and pin `pack.sh`.

Deploy this responder before the validating writer (#8188). Disable the writer
first on a rollback.
