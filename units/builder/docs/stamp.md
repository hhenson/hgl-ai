# Commit stamp, files and kit of the landed commit

## Commit stamp

Deploy verifies a roll by `running_commit` in the started service's `up`.
An artifact build of `hgl-ai` compiles with `HGL_AI_BUILD_COMMIT` set to
the unit's version, taken from the verified checkout of main. No other build
has it. The stamp is part of the work and admission identity: a gate's pass
does not answer for the artifact, and a later request for the same version
and tree reuses the stamped work. Other repositories have no stamp, so a gate
answers for their artifacts.

Only the builder sets the variable. It drops it from a recipe's `env`, and
refuses a build before a step runs if a step's `run` names it. The check also
follows literal paths to tracked shell scripts run by the recipe, including
files they source. It resolves relative paths from the step directory and
follows literal shell directory changes. A gate and a Ready build of `hgl-ai` apply the same check
to the landed and candidate recipes.

A script can still change the variable without its name, as `env -i` does. So
the `pack` step also fails if the program `hgl-ai-<unit>` of a service, from
Cargo's messages or a step's `artifacts`, does not hold the stamp. A unit is a
service where its `contracts/<unit>/hub.toml` has an `identity`. This finds a
lost stamp. It does not prove which commit `up` reports.

The build record holds the stamp in `stamp`. At its start a builder replaces
each of its host's passing `hgl-ai` artifacts without one, as `fresh` does,
and builds it again, releases last. That holds for the replacements that a
stopped start had saved too, and a queued release waits until each record has
been looked at. If another build has taken the ID of a replacement, also of one
by `fresh`, the builder gives it a new one in both places. A queued release
waits, without a checkout or a slot, for each build that replaces one of its
inputs on this host and is pending, or saved and not submitted yet, unless
another package of that version is there. If an input is replaced after the
release has left the queue and before it has chosen its packages, or while it
waits for the result of an equal release, it goes back to the queue, provided
that the new package is there or still to come. Deploy refuses a replaced build, also in
a roll that has already chosen it, and rolls the new one after its tests.

## Files of the landed commit

The record of an artifact build has in `files` what deploy and the hub's rights
need of the landed commit, by path and with the whole text (#4085): the unit's
`unit.toml`, each `contracts/<owner>/hub.toml` and, for the unit `release`, its
`release.toml`. The builder reads them by Git object in the verified checkout of
main, also where a gate's work answers the build. A link in place of one, or a
text that is not UTF-8, ends the build as not run. No event has `files`, and `build list`
leaves it out: `build status ID --json` shows it (human-readable `build status ID` shows
the count). Records from before this have none, and the builder does not add it to them.

## Kit of the landed commit

The record of an artifact build of `hgl-ai` has in `kit` the kit that the landed commit has:
`commit`, the last first-parent commit that changed `kit/`, and `time`, its committer time in
UTC. It is for a person to read, and nothing is decided by it. It is no input of the work
identity, and no event has it. Records from before this have none, and no build is made to
add it.
