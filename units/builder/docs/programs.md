# Programs of landed main

The turns of a repository's authors and reviewers can run its own programs, built from landed main (hgl-ai#7881).
`turn_programs` in the rules names them. Who writes and reads what is in `contracts/README.md`, "Programs of landed main in a turn".

## When it looks

One task of the owner looks at main of each repository with rows, and another one builds, one program at a time.
It looks at its start, at each landing of such a repository, when the section changes, and for each row after a quarter of its `max_age_hours`.
A repository whose look fails is tried again after `waits.rules_retry`. With each further failure the pause doubles, up to 32 times that and at most a quarter of the age of its own rows. The looks at the others go on.
A build that found main further on, or failed, asks for a look too, as no event need have come.
A landing only says when to look. The commit comes from the fetched main and from no message.

- A section that fails the reader checks (at most 8 rows, each name once, the name as the last part of `file`) changes nothing of that repository. The log says why.
- A failed tip is tried again at the row's periodic look or after a change of the row, and at no start or landing.
  `failed.row` has the `unit`, `step`, `file`, `with` and `max_age_hours` that failed, so a row that was changed while no builder ran is tried at the start. Only builders read it.
- The rules are read again before a program without a row is removed: another builder can have made it for a row that was added meanwhile.
- A builder for another platform than Linux or macOS does nothing here. A step that main's recipe has for other platforms alone is skipped, also where main came to that while the build waited.

## The build

Programs are built in the order in which the looks found them due. One that is due again goes to the end.
The build waits in the line of the host as the operator's build of main does: after every other build, without aging.
It reads the tip once it has its place, and claims `trying` only then.
The claim ends after `waits.build_limit`, or 4 hours where that is 0. So does the build. Its place is free then, and the next program waits for its last command.
A stop of the builder ends the build, and writes no failure. Nor does one whose row is another one by then, or gone.

It runs the step and what that needs on this platform, by main's own recipe, and shares nothing that a change's build can write:

| Input | Here |
| --- | --- |
| Checkout | one of the pool, which only landed commits use |
| Build directory, compiler caches | new for this build, as of a `cold` one |
| Cargo home | in the build directory, on macOS too |
| Dependency downloads on macOS, source archives | in the build directory (`keep_apart`) |
| Repository-built resources | made for this build, neither taken from the store nor put there |
| Results of other builds | none: it has no build record, no fingerprint and no admission |

Two things are shared, and no step can write either: an installed SDK, whose installer has main's pins ([Grants](grants.md)), and the Rust toolchains.
A missing SDK is not installed for a program: the build fails and says so.

## The tar and its document

In this build the step's artifacts keep their directories below `artifacts/<step>/`, where others have them by their last name alone.
The path is the one from the step's directory, else from the build directory (`target/release/democ`), else from the checkout.
`file` and `with` name them by that path. A directory in `with` takes each artifact below it, and the recipe's patterns say which those are.
A failure names what the step made.
Two files of the step with one such path fail it, as nobody could tell which one a row means.
So does a `file` without execute permission: the turn starts it by its path.

The tar is `programs/<program>/<digest>` below the builder's root, outside `artifacts/` and its pruning. `<program>` is the SHA-256 of what follows `doc.builder.program.` in the document's name.
It is there before the document names it. Each look removes what no document names, but for the directory that a running build has locked.
What cannot be removed is tried again after the same growing pause, also where no row is left.
Before `kept` is written the builder fetches main again: the commit must still be in it, and not older than the last `kept`.
`failed-log` beside the tar has the logs of the last failed build, until the next build. It is on the host alone.

`req.builder.program` is served by the document as it is now, so a replaced program is refused at once.
Its pieces make room as those of an [artifact](artifacts.md) do.
