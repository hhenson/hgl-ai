# Objectives

Each objective has a test the owner can apply by looking, not by reading code.

## O1. Fewer tokens for each landed change

The fleet spends as few model tokens as it can for each change that reaches `main`.

- **Met when:** the cost of a landed change is measured and falls. An idle seat costs
  nothing. Routing, building and merging use no model. A typical change lands after one or
  two reviews.
- **Broken when:** a model does what a rule or a tool could do. A change is reviewed again
  though its code did not change.

## O2. Runs unattended, reliably

The fleet works for days with nobody watching, and the same mistake does not happen twice.

- **Met when:** a restart, a crash or a spent allowance loses no work and repeats none.
  Anything stuck raises an alert. A mistake or manual step that recurs becomes a check or
  an automation.
- **Broken when:** something waits in silence. A person has to nudge the normal flow.

## O3. `main` stays good

Nothing lands that was not built, tested and reviewed to the depth its risk needs.

- **Met when:** every `main` builds and passes its tests on each platform it supports. Each
  change was built on the `main` it landed on and reviewed as far as its risk requires.
  Defects that escape are counted.
- **Broken when:** a change lands on a review or a build of some other commit. A review
  comes from the model family that wrote the change, unless the review policy says so.

## O4. The owner decides

Decisions and the right to merge stay with the owner, and cost the owner little effort.

- **Met when:** a question arrives with options and a suggestion, and one tap answers it.
  The answer is recorded where the work is. The owner can stop the fleet, change its
  priorities or merge anything at any time.
- **Broken when:** an agent settles a question that was the owner's. Anything speaks or
  merges as the owner. A ruling the owner gave is lost, or asked for again.

## O5. The owner can see

At any moment the owner can see what the fleet is doing and why, without asking an agent.

- **Met when:** one place shows every seat, task, pull request, build, waiting merge and
  usage figure, live. Each waiting item says what it waits for.
- **Broken when:** finding out the state takes a model turn or a shell.

## O6. Generic

hgl-ai is a tool for any project's fleet. HGL's needs decide what is built next. Nothing is
tied to them.

- **Met when:** another owner, with other repositories, hosts, models and forge, runs a
  fleet by configuration alone.
- **Broken when:** a repository, host, account, path, model or service is fixed in the code.
  An interface names a means, such as one vendor's API, instead of the result needed.

## O7. Established tools first

Where an established tool does a job, hgl-ai uses it. Our own code is only for what no tool
does.

- **Met when:** each component names the tools it leans on and the gap it fills. New work
  starts by asking what already exists. Tools stay on their current stable versions.
- **Broken when:** we build and maintain what a standard tool provides. A tool that fights
  the design is kept anyway.

## O8. Simple enough to review and trust

The owner reviews what AI writes, so rules, commands and code read one way only.

- **Met when:** a rule states an outcome, not a mechanism. A name, a command or a setting
  means one thing. What the tooling decides is repeatable and comes with its reason. A
  change to hgl-ai lands as easily as a change to any other repository.
- **Broken when:** a design takes many rounds of review to get right. Two rules, settings
  or commands disagree about one matter.
