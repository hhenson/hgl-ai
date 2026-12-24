# Release

Pieces R1 (hgl-ai#4348) and R4 (hgl-ai#4351) of the design on hgl-ai#4341: the release
list, `status`, `plan`, and `prepare`, which takes a release up to what it needs first. It
publishes, pushes and tags nothing, and asks the owner nothing. What it writes is the run's
document and one issue.

- Provides `file.release.release.v1` (the list, `release.toml`), `doc.release.run.v1`, the
  kit's `health` with the checks `list`, `prepare` (the settings in force) and
  `start-REPO` (why no run could be started), and `override` with `skip` and `unskip`.
- Consumes `evt.scheduler.tick.v1` (the schedule `release-prepare`), `evt.lander.landed.v1`
  and `evt.release.published.v1`; asks `req.forge.write.v2`.
- Commands: `hgl-ai release serve`, `status`, `plan REPO`, `prepare REPO [VERSION]`.

**Requests.** `req.release.run.v1` is served in part: `prepare`. It refuses `sync` (hgl-ai#4350)
and `again`, `withdraw` and `abandon` (hgl-ai#4357) by name. So it is not in `provides` yet: a
unit's contract test plays every example of what stands there.

**No GitHub yet.** The client is hgl-ai#4349. Until then each read of GitHub fails with that
number, so the service starts no run.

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

## `prepare`

A run starts by the operator's `prepare`, by the tick once `every_days` have passed since the
last release, or after the release that the list names (`after`), by its event or by the next
tick. After the owner's "not now" or a `withdraw` the days count from the end of that run, and
the same release is not followed again; the operator does not wait for either. A repository
has one run at a time.

| Step | What is done |
| --- | --- |
| New | The landings after the last tag on GitHub, by first parent. A tag on a commit that only GitHub has, as v2 made them, stands for the last landing with its tree. Nothing new: no run |
| Version | The next number after every tag there and on the forge, every abandoned one, and the one on `main`. One that is on `main` and not released is the one to release |
| Cut, `next = "tag"` | `main` as it is |
| Cut, `version-landing` | The first landing at which each version file has the number and the note is there |
| Cut, `before-version-landing` | The commit before the landing that raises the number |
| Not landed | One issue, by the key `version:REPO:START`; the run goes on once it has landed, with the number that landed |
| Needs | What the files of `needs` name at the cut, and each submodule of a repository in the list. A release is there once the forge has its tag, which it gets last; a commit, once GitHub's `main` has it |

A headline is the landing's subject. v3's lander writes only the number of the pull request
there, so its title is read from the forge.

The document is written before and after each act, by its revision, and every start of the
service goes on from it. A read that fails is tried again every `retry_every` for `retry_for`;
then the run stops with `hgl-ai release again REPO`. What trying again does not mend, such as a
cut that names no release, stops it at once with `hgl-ai release withdraw REPO`.

### Settings

`[release]` of the service's host file, read at the start: `hub`; `forge` (`api_base`, `owner`,
`main`, `token_file`; the token is read at each use); `copies`, where its copies of the
repositories are (without it `release-copies`, beside the host file).

`[release.prepare]` is read again at each use, so a change needs no restart. A table that
cannot be taken changes nothing: the last good one stays, and the check `prepare` of `health`
says why, with every value in force.

| Key | Default | |
| --- | --- | --- |
| `serves` | none | The repositories that are prepared: those that v3's lander serves |
| `every_days.REPO` | the list's | Days between two releases |
| `timeout.REPO` | the list's | The limit of its workflows. Nothing reads it before hgl-ai#4355 |
| `fetch_wait` | `10m` | One Git command, or one read of the forge |
| `ask_wait` | `1m` | The forge adaptor's answer |
| `retry_every`, `retry_for` | `1m`, `1h` | A step that failed |
| `look_every` | `1h` | A run that waits, when no event comes |
| `max_changes` | 1000 | Landings of one release, at most 2500 |
| `max_title` | 200 | Characters of a headline, at most 200 |
| `max_note_bytes` | 131072 | The note, at most 262144 |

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

But for `prepare`, the commands themselves come with the later pieces. A run that cannot be read is named, the
others are shown, and the command exits 1. With `--json`, `stops` of each row has `step`,
`reason` and `command`, and `run` is the document.

It reads the hub with the caller's `[hub]`, or in a turn with the turn's relay. The service
has `[release.hub]`, in a login that nobody else reads.

## `plan`

What a release of the repository is by the list alone, in the steps of
`doc.release.run.v1`. It needs no hub and no settings. What the commits say (the next
version, the cut, what a needed file names, the submodule pins, what is new) is `prepare`'s.

## Source in v2

Copied at `7559d94c3fe6929d700e7f7094e505a76596025a`.

| From | To | Changed |
| --- | --- | --- |
| `Release`, `VersionConfig`, `Scheme`, `Source`, `Trigger`, `Target`, `AdapterRelease`, `Entry`, `Config::parse` and their checks, of `crates/forge/src/forge/version_only.rs` | `src/list.rs` | `Entry` is `How`; the fields of hgl-ai#4343 are read beside it. An adapter's tag is checked as another's. `Config::select` goes: a repository has one entry |
| `Entry::summary`, `release::config::plan` of `crates/release/src/release/config.rs` | `src/plan.rs` | It shows the steps of a run; there is no import, so no revision |
| `schema_supports_named_releases_and_rejects_ambiguous_or_unsafe_config`, `one_repository_can_preview_explicit_files_and_existing_adapter_declarations` of `crates/release/src/bump/tests.rs` | `tests/unit.rs`, `v2_…` | Without the choice by name; its version arithmetic is in `tests/prepare.rs` |
| `Source::read`, `toml_version` of `crates/forge/src/forge/version_only.rs` | `src/list.rs` | None |
| `calendar`, `next_calendar`, `stable`, `next_semver`, `increasing` of the same file | `src/versions.rs` | There may be no version yet; of a semver only the last part is counted up |
| `gitlinks_of`, `read_gitmodules` of `crates/release/src/release_back/git.rs` | `src/git.rs`, `Copy::pins` | One read of the tree and one of `.gitmodules` |

Not here: rewriting versions (the issue asks an author), and the rest of the table on
hgl-ai#2401. `version_only` is not carried.

From units: the commands and environment of `git.rs` from lander, `schema.rs`, `build.rs` and
`pack.sh` from usage, `redact.rs` with its cases from rules.

Run `sh ci/v3-gate.sh --hub release` on Linux, and with `--integration` for the real program
on a live hub.
