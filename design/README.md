# hgl-ai design

This folder is the short statement of what hgl-ai is for and what it must do. Every other
document, rule and line of code answers to it. A rule or feature that cannot be traced to an
objective here has no reason to exist.

Read the five parts in order.

1. [Mission](1-mission.md): why hgl-ai exists.
2. [Objectives](2-objectives.md): what it must achieve, O1 to O8, each with a plain test.
3. [Architecture](3-architecture.md): the parts, in pictures, and why each one exists.
4. [Non-functional requirements](4-non-functional.md): what holds for every part, such as
   how tests are written and when they run.
5. Components, one page each:
   [hub](components/hub.md) (with the state projector),
   [bridge](components/bridge.md),
   [roles](components/roles.md),
   [seats](components/seats.md),
   [coordinator](components/coordinator.md) (with the watcher),
   [scheduler](components/scheduler.md),
   [review](components/review.md),
   [builder](components/builder.md),
   [forge](components/forge.md) (with the forge adaptor),
   [landing](components/landing.md),
   [owner channel](components/owner-channel.md) (with the notifier),
   [usage](components/usage.md),
   [install](components/install.md).

## How to read a component page

- It opens with its purpose, the tools it leans on and what is ours. That is its answer
  to O7.
- Its required features are outcomes: what happens, what the owner and the agents see, what
  must never happen. They are not mechanisms.
- Each feature ends with the objectives it serves, such as (O1, O3).

## Words

| Word | Meaning |
| --- | --- |
| Operator | A local AI session at the owner's side. It works the system as the owner's hand. |
| Seat | A worker: one model, given as family, model and thinking level, with a name. |
| Family | The models of one vendor. A Claude model and a GPT model are of different families. |
| Agent | A model at work in a seat. |
| Role | What we want a worker to do: architect, triage, implementor, reviewer, debugger, controller. |
| Capability | A role made finer: for an implementor or reviewer, the [complexity; risk] it can take. |
| Controller | The role that decides which seats have which capability, and handles exceptions. |
| Coordinator | The service that runs the routine flow by rules, with no model. |
| Note | A short, typed message addressed to a seat or a service. |
| Event | A short, typed statement of what happened or was decided. It names no receiver: whoever subscribes acts on it. |
| Responder | A part that does one job when an event arrives, such as the pin updater after a merge. |
| State projector | The service that builds the one shared picture from events. |
| Scheduler | The service that publishes a tick when a timed job is due. It does none of the work. |
| Watcher | The service that publishes a stall event for anything stuck. |
| Notifier | The service that sends the owner urgent items, the digest and the status report. |
| Usage service | The service that counts usage, cost and review rounds from events. |
| Turn | One pass of a role over a batch of notes: prepare, run its seat, finish. No person is attached. |
| Run | A seat running its model once, inside a turn: a prompt in, an answer out. |
| Worktree | A separate checkout of a repository, made for one task. |
| Forge | The service that holds the repositories, issues and pull requests. |
| Forge adaptor | The one part that writes to the forge: it records the events other parts publish, and brings the forge's own events to the hub. |
| Ready | An author's statement that a pull request is ready for review at a named commit, made only after the builder's verdict for that commit passes. |
| Blocked | A role's statement that a task waits on a question or a refusal. |
| Receipt | A reviewer's result for one commit: clean, or a list of findings. |
| Sendback | A note that returns a change to its author with the findings to fix. |
| Recipe | A repository's list of build and test steps. |
| Verdict | A builder's result for one commit, on one `main`, under one recipe: pass, fail or not run. |
| Probe | A build of code a role wrote to test a change, on top of that change's exact commit. It returns a summary to that role and never gives a verdict. |
| Train | The ordered line of approved changes, each built on those ahead of it. |
| Lander | The service that runs the train and publishes the gate status. The forge does the merge. |
| Gate | The checks made before any merge: the forge's own, and one status from the lander for the rest. |
