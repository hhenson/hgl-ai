# Release

The frame of the unit (hgl-ai#4348, piece R1 of the design on hgl-ai#4341): the release
list, `hgl-ai release status` and `hgl-ai release plan REPO`. It only reads. It pushes,
tags and asks nothing, and calls neither GitHub nor the forge.

- Provides `file.release.release.v1` (the list, `release.toml`), `doc.release.run.v1`
  (read here; the pieces that prepare and publish write it), the kit's `health` with the
  check `list`, and `override` with `skip` and `unskip`.
- Consumes nothing yet.
- Commands: `hgl-ai release serve`, `status`, `plan REPO`.

## The list

`release.toml` says what is released, what is only synced, and nothing else. A repository
that is not in it is never pushed. It is part of the program: a change to it lands, and is
installed, as any other change to the unit.

The reader takes a list that matches the contract and refuses one that contradicts itself:
a repository that stands in it twice; a need that the list does not release or sync to
GitHub; releases that follow each other in a ring; a version from the tag with version
files, a note file or another cut than `main`; a rehearsal without a workflow; and what
v2's reader refuses. A key that it does not know is refused too: it would be a mistake.

There are no `platform` and `package` rows. GitHub's workflows build what is published until
v3 has replaced v2 (hgl-ai#4358), and the builder packs each unit that a row names into this
unit's artifact.

## `status`

Each repository of the list, then any other that has a run, with its state, version and
commit, its open step, and every stop:

```
demo: publishing 0.9.42 at 89abcdef0123, since 20261224T050000Z
  stop at check-pypi: PyPI did not answer until the limit.
    hgl-ai release again demo
```

| Stop | Command shown |
| --- | --- |
| What the run recorded as `stop` | Its own; or that a person has to put something right first |
| The issue for the version is open | `hgl-ai release withdraw REPO` |
| A needed release is not out | `hgl-ai release prepare` for that repository |
| A pin or a needed commit is not on GitHub | `hgl-ai release sync` for that repository |
| A proof was not run | `hgl-ai build again`, `hgl-ai test again` |
| A proof failed | `hgl-ai release override publish REPO COMMIT` |

The commands themselves come with the later pieces. A run that cannot be read is named, the
others are shown, and the command exits 1. With `--json`, `stops` of each row has `step`,
`reason` and `command`, and `run` is the document.

It reads the hub with the caller's `[hub]`, or in a turn with the turn's relay. The service
has `[release.hub]`, in a login that nobody else reads.

## `plan`

What a release of the repository is by the list alone, in the steps of
`doc.release.run.v1`. It needs no hub and no settings. What the commits say (the next
version, the cut, what a needed file names, the submodule pins, what is new) is hgl-ai#4351's.

## Source in v2

Copied at `7559d94c3fe6929d700e7f7094e505a76596025a`.

| From | To | Changed |
| --- | --- | --- |
| `Release`, `VersionConfig`, `Scheme`, `Source`, `Trigger`, `Target`, `AdapterRelease`, `Entry`, `Config::parse` and their checks, of `crates/forge/src/forge/version_only.rs` | `src/list.rs` | `Entry` is `How`; the fields of hgl-ai#4343 are read beside it. An adapter's tag is checked as another's. `Config::select` goes: a repository has one entry |
| `Entry::summary`, `release::config::plan` of `crates/release/src/release/config.rs` | `src/plan.rs` | It shows the steps of a run; there is no import, so no revision |
| `schema_supports_named_releases_and_rejects_ambiguous_or_unsafe_config`, `one_repository_can_preview_explicit_files_and_existing_adapter_declarations` of `crates/release/src/bump/tests.rs` | `tests/unit.rs`, `v2_…` | Without the choice by name and the version arithmetic |

Not here yet: reading, rewriting and counting versions (`Source::read`, `VersionConfig::next`:
hgl-ai#4351), and the rest of the table on hgl-ai#2401. `version_only` is not carried.

From units: `schema.rs`, `build.rs` and `pack.sh` from usage, `redact.rs` with its cases from
rules.

Run `sh ci/v3-gate.sh --hub release` on Linux, and with `--integration` for the real program
on a live hub.
