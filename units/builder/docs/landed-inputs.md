# Landed programs as inputs (proposal)

Nothing on this page is built yet.
It proposes that a recipe may take a program from the landed artifact of another repository instead of compiling it (hgl-ai#8246).

## What holds today

| Claim of the issue | Finding |
| --- | --- |
| The library repositories compile the compiler in each build. | Their recipes could not be read for this page. The recipe in `contracts/builder/file.builder.recipe.v1.examples/ok/` that has a `compiler` step does so on a miss of its own cache. |
| A v3 step cannot write to a shared place. | Holds: [Grants](grants.md#grants). |
| A recipe has no other way. | Does not hold since hgl-ai#7526. A `[[resource]]` with `git` and `lock` compiles a pinned tool once and keeps it ([Repository-built resources](grants.md#repository-built-resources)). |
| The builder keeps artifacts by version. | In part. The files are kept by build, on the host that built them. The build's record has the version. Task end removes no passed artifact build. |
| The change touches the builder and two recipes. | Does not hold. It also touches the contracts, and hgl-ai#7526 names a third repository that compiles the tool. |

So the first step needs no new code: the recipes move to `[[resource]]`.
It ends the compile in each build of a change that leaves the recipe and the pin alone.

A `[[resource]]` still compiles the tool

- once for each host and each repository that pins it, as both are in the key;
- again when the resource's declaration, the recipe's `env`, an SDK or the toolchain changes;
- in each build of a change that raises the pin or edits the recipe, as such a build may not fill the shared store.

The landed artifact can end these three.
How much they cost is not measured.
Measure it after the recipes have moved, and build the slices below only if it is worth them.

## The declaration

A resource gains one optional table, `landed`.

```toml
[[git]]
name = "tool"
repo = "example"
rev = "d92d91d159c84a02343112bb92c667efd7983e41"

[[resource]]
name = "compiler"
mode = "plain"
platforms = ["linux", "macos"]
paths = []
git = "tool"
lock = "Cargo.lock"
landed = { unit = "repository", files = ["pack/bin/compiler"] }
output = "bin"
run = "..."    # as today: compiles the pin
```

- **Same use:** a step or a test asks for `resource:compiler/plain` and reads `HGL_AI_RESOURCE_COMPILER`, whichever way the directory was made.
- **`files`** are paths in the artifact, without the leading `artifacts/`. Each goes to the top of the directory under its last name, with its mode. Two with one last name are refused.
- **`run` stays required.** It is the way when there is no artifact, and must write the same names.
- **`landed` needs `git`, and `paths` must be empty.** A resource with files of its own checkout is not what the other repository landed.
- **Other files of the pin**, such as a version file, come from `git:tool` as today.
- **An older builder** ignores the table and compiles. So the recipes need not wait for each host.

## Which artifact

The builder takes a build only if all of these hold:

1. The pin is in the history of the other repository's `main`. This is checked for each purpose, also `iterate` and `custom`.
2. Its purpose is `artifact` and it passed, with no step left out by `without`. It is not replaced, and its files are not removed.
3. Its repository, unit, platform and architecture are the ones asked for.
4. Its version is the version of that unit at the pin, by the rule in the [README](../README.md).

Of several the newest counts.
It never takes the output of a gate, Ready or role's build by that build's own record.

**No such build:** the builder runs `run` at once and the log says why.
It waits for no artifact that is queued or running.
This is the normal case for a pin inside a group that landed together, as only the landed tip has an artifact.

**A file of `files` is not in the artifact:** the same, with a warning, since the declaration is wrong.

## Where it comes from

1. The resource store of this host.
2. The artifact on this host.
3. The builder that has it, by `req.builder.artifact`. `hub.toml` already lets a builder send that. Check each file's size and that the whole arrived. If the other builder is away or a limit passes, compile.

A copy goes into the resource store, so each host fetches an artifact once while the store keeps it.

## Key, trust and record

- **Key:** repository, unit, version, build, platform, architecture and `files`. It has neither the consumer's repository nor its `env` or SDKs, so all consumers on a host share one entry.
- **Who may fill the store:** also a change that raises the pin. No script or file of the change takes part, and the pin has landed. An entry that `run` made keeps today's rule.
- **Work key:** unchanged. It has the recipe with its pin. Two builds of one pin can use a landed and a compiled program, as two hosts can today.
- **Record:** the row in `resources` gains an optional `landed` with the build and the version. Without it the program was compiled.

## What the other repository must give

Its recipe has to pack the program in the profile that consumers need, and for each platform that they use.
A program that is packed without optimisation would make each consumer's tests slower.
It must also run on another host of the same platform, without files of the build directory.
Check all three before a recipe declares `landed`.

## Slices

| Order | Change | Unit | Waits for | Issue |
| --- | --- | --- | --- | --- |
| 1 | The recipes use `[[resource]]` with `git` and `lock`. | each consumer's own repository | hgl-ai#7558 for a repository that lands in trains | hgl-ai#8254 |
| 2 | Measure the compiles that are left, by `made` in `resources`. | none | 1 | hgl-ai#8254 |
| 3 | `landed` in `resource.v1` and in the rows of `summary.v1`, both optional, with new examples. | contracts | 2 | hgl-ai#8256 |
| 4 | Take the artifact of this host, else compile. | builder | 3 | hgl-ai#8257 |
| 5 | Fetch it from another builder. | builder | 4 | hgl-ai#8258 |
| 6 | The recipes declare `landed`. | each consumer's own repository | 4 | to file in each repository |

`units/checks` reads the recipes of this repository alone and refuses an unknown key.
It needs `landed` only when a unit here declares one.

## Left out

- **Wait for the artifact of a new pin:** a build would hang on the queue of another repository.
- **A pin by version number or "newest":** the work key would no longer say what was built.
- **A table of its own beside `[[resource]]`:** steps, tests, the store and the record would each need a second way.
- **A landed program in an author's turn:** hgl-ai#7877. It picks the newest landed build and not a pin, and can share the choice of a build in slice 4.
