# hgl-ai

`hgl-ai` coordinates a mixed fleet of coding agents (Claude Code, Codex,
Antigravity) across hosts. The forge is the record of issues, pull requests,
reviews and merges; a NATS JetStream hub carries messages and shared state. Each
part of the fleet is a unit: a program of its own, which reaches the others through
the contracts alone.

Start here:

- [design/v3/](design/v3/README.md): the architecture, the contracts and the workflows.
- [units/README.md](units/README.md): the layout, the rules of a change and its gate.
- [contracts/README.md](contracts/README.md): a contract's id, its files and how it grows.
- [packaging/v3-macos/](packaging/v3-macos/README.md): set up a macOS host.
- [units/install/README.md](units/install/README.md): how a host is staged and updated.

## Layout

| Directory | Holds |
| --- | --- |
| `contracts/` | The schemas and examples of all that units exchange. |
| `kit/` | The library that every unit builds on. |
| `units/` | The units, each with its own manifest, lock file, recipe and tests. `units/cli` is the front, `hgl-ai`. |
| `integration/` | Rehearsals of several units together. |
| `ci/` | The nightly run and the release scripts. |
| `golive/`, `tooling/`, `packaging/` | The operator's scripts and the host set-up. |
| `docs/`, `skill/` | The guides of v2, the version before the units. Its code is gone; what a guide says of roles, notes and gates holds where `design/v3/` does not say otherwise. |

## Install

No package is built from the units yet. The Homebrew formula `hhenson/hgraph/hgl-ai`
still installs the last release of v2.
