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
Both versions also have `tree_inventory`, which is in no contract and which no other unit reads.

## Before the switch to v2

A reader of v1 refuses a v2 document that lists any v3 tree other than an idle main tree.
So each of these takes both versions first, in a change of its own:

| Reader | Where it holds v1 | With v2 before its change |
| --- | --- | --- |
| watcher | `src/service/state.rs` (`Cache::refresh`), `src/service.rs` (`read_doc`) | It drops the host, and its disk and idle checks with it |
| notifier | `src/report.rs` (`parse_paused_host`) | The report counts the host as unreadable |
| console | `src/feed.rs` (`SOURCES`) | The page lacks the versions that the host's units state |
| bridge | `unit.toml` only, no code reads it | Nothing |

`hgl-ai status hosts` is State's own reader and takes both.
The notifier's check of a disk or reboot alarm (`src/stall.rs`) reads fields that are the same in both.

Then set `host_version = 2` and restart State.
To go back, set 1 and restart.
Once no `unit.toml` consumes v1, State drops v1 and the setting.
