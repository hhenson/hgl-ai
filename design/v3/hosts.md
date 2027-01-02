# Hosts, places and order

Status: decided by the owner, 2027-01-01 (hgl-ai#8363). It is built in slices.
[Until it is built](#until-it-is-built) says what holds before that.

**The rule:** a host says what it is and has. The owner says how many places it gives and
what goes first. One pure library turns the two into "which host" and "who next". Nothing
about a host is typed on another host.

| Thing | Home | Written by |
| --- | --- | --- |
| The offer of a host: its facts and its line | `offer.v1`, as `doc.builder.offer.<host>`, `doc.tester.offer.<host>` and `doc.bridge.offer.<host>` | The unit on that host, and no other |
| The units on a host | `doc.deploy.host.<host>` | **deploy**'s agent |
| Places, closures and order | The section `hosts` of `doc.rules` | The owner, with `rules set` |
| Who is next | `kit/src/rank.rs` | Used by the lines of **builder** and **tester** |
| Which host | `kit/src/fleet/place.rs` | Used by the unit that [chooses](#which-host) |

## The offer

- Platform, processor, cores and memory are read from the system, never from a file.
- Tools, SDKs and repositories are what is installed. Repositories that are not known yet
  are stated as not known, which is not the same as none.
- It says whether the host takes work and, if not, why: a drain, a handover or a stop. A
  host whose offer is too old is silent and takes none.
- It states the places, those in use, and how many gates of each repository run.
- It lists the asks that wait for a place and for nothing else, each with its class,
  priority, repository and time asked. Where the list is cut, it states how many more
  there are. An ask that waits for a checkout or for memory is not in it.

A new host is staged and given its key, which stays root's step. It publishes its offers
and is used. No other host's file changes and no service restarts.

## Places

A place is room for one build, one test run or one turn. Each host has one count for each
of these kinds, and no other count within it or beside it.

The defaults:

```json
"hosts": {
  "places": {"default": {"build": 2, "test": 2, "turn": 6}},
  "order": ["gate", "ready", "iterate", "artifact"],
  "aged_minutes": 20,
  "claim_wait_ms": 1000
}
```

What the owner can add, for one host or one repository:

```json
"hosts": {
  "places": {"by_host": {"HOST": {"build": 4}}},
  "closed": {"HOST": ["REPO"]},
  "author": {"REPO": "turn"}
}
```

| Key | Says |
| --- | --- |
| `places` | The count by kind: the host's own, else `default`. 0 closes the host for that kind. |
| `closed` | The repositories that a host does not serve. |
| `order` | The classes of work, the first one first. |
| `aged_minutes` | The wait after which age alone decides. |
| `author` | Where the author of a repository compiles: `turn`, `builder` or `none`. |
| `claim_wait_ms` | How long a host leaves an automatic test run to each host that is preferred to it. |

- **A key that is absent** from the section has its default above, and so has each kind
  that `places.default` leaves out. `closed` closes nothing by default. `author` has no
  default: for a repository without a row the section says nothing.
- **No section `hosts` at all** is the same but for two keys, which keep the defaults from
  before it: `order` is `gate`, `ready`, `artifact`, `iterate`, and `aged_minutes` is 60.

Every key is live. A section that cannot be read is refused with the key at fault, and the
last good one stays in force. A lower count ends nothing that runs.

## Order

Every line has one order, and the least rank starts first:

1. **Age.** What has waited `aged_minutes` or longer, the oldest first, whatever its class.
2. **Class**, by `order`: `gate`, `ready`, `iterate`, `artifact`. A release build counts as
   `artifact`. Any other purpose comes last.
3. **Priority.** A task with the label `priority` goes before one without.
4. **Gates of the repository.** Among gates, the repository with fewer of them running on
   the host. `key` in `kit/src/rank.rs` has this rule and the three before it.
5. **Time asked**, the earliest first.

- Only work that can start is ranked. What waits for a checkout or for memory holds up
  nothing behind it.
- The wait counts from the time asked, also over a restart or a move.
- The order stops nothing that runs and passes no limit.
- A line says for each ask its position, how many of each class are ahead, the rule that
  put it there, and when its age will put it first.

**A replaced artifact build.** This holds only between builds that a landing alone asked
for. When a later landing queues one of the same repository, unit, platform and processor,
an older one that waits ends at once as not run and names the newer. One that runs ends
too, unless another build waits for the same work or a release that has still to choose its
packages may need it. An artifact build that somebody asked for, such as a retry or one for
a roll, is never replaced so, waiting or running.

## Which host

| Work | Chosen by |
| --- | --- |
| A build | The builder that takes the ask |
| A Ready: a builder and a tester on one host | The builder that takes the ask |
| A test run | The tester that takes the ask |
| A turn | **coordinator** |

A host is a candidate if all of these hold:

- It fits: it has the platform, the processor, the tools and the SDKs, serves the
  repository, and is the named host where the ask names one.
- It takes work.
- Its count of places for the kind is above 0. A host with a count of 0 is closed and is
  never chosen. One whose places are all in use is full, and stays a candidate.

Among the candidates the first difference decides:

1. a free place;
2. the fewest [asks ahead](#asks-ahead) of this one, divided by the count of places;
3. the author's host, where the checkout is warm;
4. the host's name.

For a Ready both halves must be candidates. A place is free if both have one, and the half
with more asks ahead for each place counts.

Load, the number of processors and the platform carry no weight. The choice states its
reason. Where there is no candidate, the answer gives the reason for each host, or names
the one that is away.

A choice is not final while the work waits. A host that may no longer start it gives it
back, and it is placed again. So an old offer costs a move and strands nothing. A build
that is tied to a closed host cannot move: it ends as not run, with the reason.

### Asks ahead

The choice is made from the ask, the offers, the section `hosts` and the time, and reads
nothing else. For each offer it ranks this ask and the listed ones by the whole of
[the order](#order), all at the time of the choice and under the rules that the chooser has
read. The sequence in which the offer lists the asks counts for nothing.

An ask that a cut list leaves out counts as ahead, whatever this ask is, also where the
list is empty. Its class and age are not known, and since the offer was written age or a
change of the rules can have put it first. So a cut list can make a line look longer for
this ask than it is, and never shorter.

The asks, the places and the running gates are as the offer states them. An ask's age is
taken at the time of the choice, not at that of the offer. The count chooses a host, and the
line of that host decides when the work starts.

## Until it is built

Each slice that builds a part removes its row here.

| Part | Today |
| --- | --- |
| Offers | Signs of life, and peers named in each host file ([builder](../../units/builder/docs/placement.md), [tester](../../units/tester/README.md#a-tester-on-each-host)) |
| Places | `builder.slots.HOST` and `tester.slots.HOST`. `builder.test_slots.HOST.REPO` is a count within the first. `tester.short_slots.HOST` gives extra places beside the second. No count of turns for a host |
| Order of builds | The order above, except a build of a fixed `main` stays last behind foreground builds and never ages (even past `queue_wait_minutes`). By default `artifact` goes before `iterate` and the age is 60 minutes. The settings below can change both for a host |
| Order of test runs | Gates first, then the repository with fewer gates running, then arrival. A test run of a fixed `main` comes last. No age, class or priority |
| Which host | Builds: [placement](../../units/builder/docs/placement.md). A Ready, and an implementor's `iterate` build, where `ready_placement` is on: **coordinator**, asked by the builder. Not so one that names a host or a tree, one for Windows alone, or an `iterate` build that goes to [a warm host](../../units/builder/docs/placement.md#an-authors-own-build) without that question. A test run that is tied to no host: a live tester, then a free place, then the lowest load, then the fewest places in use. The run of a placed Ready stays on the host of its build |

Until the section `hosts` is read, the section `builder` of the rules sets the order of
builds and its age, by host:

```json
{
  "queue_order": {"HOST": ["ready", "gate", "artifact", "iterate"]},
  "queue_wait_minutes": {"HOST": 30}
}
```

- Use `rules set builder` with the full section, keeping its other settings.
- Name each class once. `[]` gives gates first (preferring fewer running gates in that repository before arrival), then arrival for other foreground builds, with no priority or age; fixed `main` builds stay last.
- Minutes are a nonnegative integer.
- An invalid setting leaves the last good ones in force.
- The builder reads `priority` from `doc.state.task.<repo>.<issue>` when a build joins the
  line. A landed artifact uses the issue that its landing names. A read that is missing,
  failed or still open counts as no priority, and holds no start.
