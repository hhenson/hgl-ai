# The document of a host

`doc.state.host.<host>` has two versions and one key.
The setting `host_version` in `[state]` of the host file says which one State writes: 1, the default, or 2.
It is read at the start of the service.
That start writes each host again in the version of the setting, also one that sends no more heartbeats.

## What v2 has

- `trees` has each tree of the last heartbeat, also a task tree that nobody uses. v1 leaves that one out.
- A test, debug or gate tree keeps its own key and kind. v1 makes it a `copy` with another key.
- `user` is an object with the turn, the build or the test run. In v1 it is the word `builder`.
- `size_bytes` and `build_bytes` are as the bridge measured them.
- A tree's path stays on its host, in both versions.

The next heartbeat of a host replaces all its trees.
Both versions also have `tree_inventory`: each row of the last heartbeat, without paths.
It is in no contract. The watcher compares its length with that of `trees` (`lists_every_tree` in its `src/disk.rs`).
Where they differ, as where v1 leaves out an idle task tree, its check lists no tree sizes of the host.

## Before the switch to v2

A reader of v1 refuses a v2 document that lists any v3 tree other than an idle main tree.
Each reader in the source now takes both. One that runs from before its change does not:

| Reader | Where it takes both | With v2 before its change |
| --- | --- | --- |
| watcher | `src/service.rs` (`HOST_CONTRACTS`) | It drops the host, and its disk and idle checks with it |
| notifier | `src/report.rs` (`HOST_VERSIONS`) | The report counts the host as unreadable |
| console | `src/feed.rs` (`SOURCES`) | The page lacks the versions that the host's units state |
| bridge | Its `unit.toml` names v1 alone, and no code reads it | Nothing |

`hgl-ai status hosts` is State's own reader and takes both.
The notifier's check of a disk or reboot alarm (`src/stall.rs`) reads fields that are the same in both.

Once the running ones take both, set `host_version = 2` and restart State.
To go back, set 1 and restart.
Once no `unit.toml` consumes v1, State drops v1 and the setting.
