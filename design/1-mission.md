# Mission

hgl-ai lets one owner run a fleet of AI coding agents, from several vendors and on several
machines, that builds and maintains software without being watched. It was made to build the
HGL language and its tools. It builds itself the same way.

Agents left to themselves waste tokens and repeat mistakes. They do by hand what a tool does
better. They review the same change many times. They break `main` in ways nobody sees until
later. They ask the owner what was already decided.

hgl-ai exists to stop that. It takes the routine work away from the agents: passing messages,
checking branches out and in, building, testing, choosing a reviewer, merging. It does each
of these one consistent way, with tools. Models are used only where thinking is needed:
design, code, review and exceptions. The owner is asked only for decisions.

In the owner's words: **the point of the tooling is to reduce tokens and make the process
reliable.**

hgl-ai is the glue, not the machinery. Messaging, the forge, version control, service
management and the agents themselves are established tools. hgl-ai joins them and adds only
what none of them does.
