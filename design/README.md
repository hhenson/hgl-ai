# hgl-ai design

This folder is the short statement of what hgl-ai is for and what it must do. Every other
document, rule and line of code answers to it: a rule or feature that cannot be traced to an
objective here has no reason to exist. Read the four parts in order. Each component page
lists its required features as outcomes (what happens, what the owner and the agents see,
what must never happen) and never as mechanisms. Each feature ends with the objectives it
serves, such as (O1, O3). Each page opens with the tools the component leans on and what is
ours: that is its answer to O7.

1. [Mission](1-mission.md): why hgl-ai exists.
2. [Objectives](2-objectives.md): what it must achieve, O1 to O8, each with a plain test.
3. [Architecture](3-architecture.md): the parts, in pictures, and why each one exists.
4. Components, one page each:
   [hub](components/hub.md),
   [bridge](components/bridge.md),
   [roles](components/roles.md),
   [seats](components/seats.md),
   [coordinator](components/coordinator.md),
   [review](components/review.md),
   [builder](components/builder.md),
   [forge](components/forge.md),
   [landing](components/landing.md),
   [owner channel](components/owner-channel.md),
   [usage](components/usage.md),
   [install](components/install.md).

## Words

| Word | Meaning |
| --- | --- |
| Seat | A worker: one model, given as family, model and thinking level, with a name. |
| Role | What we want a worker to do: architect, triage, implementor, reviewer, debugger, controller. |
| Capability | A role made finer: for an implementor or reviewer, the [complexity; risk] it can take. |
| Family | The models of one vendor. A Claude model and a GPT model are of different families. |
| Note | A short, typed message from one seat or service to another. |
| Turn | One run of an agent on a batch of notes, with no person attached. |
| Worktree | A separate checkout of a repository, made for one task. |
| Forge | The service that holds the repositories, issues and pull requests. |
| Ready | An author's statement that a pull request passes its checks at a named commit. |
| Receipt | A reviewer's result for one commit: clean, or a list of findings. |
| Sendback | A note that returns a change to its author with the findings to fix. |
| Verdict | A builder's result for one commit: pass, fail or not run. |
| Gate | The checks made before any merge: the forge's own, and one status from the lander for the rest. |
| Train | The ordered line of approved changes, each built on those ahead of it. |
| Recipe | A repository's list of build and test steps. |
