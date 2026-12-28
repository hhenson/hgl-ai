# How author runs share the processors

The operating system shares the processors out. Cap counts, reserves and queues none
(hgl-ai#6632). One setting in `[cap]` of the host file says how much all author runs of a
login count for together:

| Key | Default | |
| --- | --- | --- |
| `author_cpu_weight` | 25 | 1 to 10000; a slice without a setting, such as the builder's, has 100 |

An author run is one that is in no other cap or slice and is no command of the builder or
the tester. Cap knows those by `HGL_AI_RECORD` and `HGL_AI_STEP_POOLED`. So the turn of a
reviewer or a control seat is one too, and so is a cap started by hand.

- **Linux:** the slice of each such run is inside `app-hgl_ai_author.slice`, which has that
  CPU weight, however many runs there are. A weight counts only while processors are short.
  Inside, each run has 100, so they share evenly. The slice belongs to the login's user
  manager: between two logins it decides nothing. Where the weight cannot be set, cap says
  so and the run goes on. Without the user's systemd there is no slice and no share.
- **A change needs no restart.** A cap reads the file at its start and every 30 s while its
  command runs, and gives the slice the new weight, for all runs in it. A bad value keeps
  the last good one.
- **macOS** has no groups that share processors, so many runs count as many. A run gets a
  nice value made from the same setting: 0 for 100 or more, 6 for 25, 19 for 1. The system
  then prefers processes with a lower value, with no fixed share. A change holds for the
  runs that start after it, since only root can lower a nice value again. Cap does not use
  the background QoS class: it slows the disk too, and on Apple silicon it keeps a run on
  the efficiency cores even when the others are idle.

`hgl-ai cap health` shows the value in the host file. The weights of the builder's builds, of
a landing's gate and of the tester are not cap's to set.
