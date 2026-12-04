# Install

**Purpose.** Put a fleet on a new set of machines, check it, and keep it current, with one
command on each host.

**Leans on.** Homebrew to distribute. systemd and launchd to run services. A private network
between hosts. OS accounts and sandboxes to keep secrets apart.

**Ours.** The installer, `doctor` and the upgrade.

## Required features

1. **One program.** One `hgl-ai` binary is the services, the bridge with its roles and
   seats, the builder, the console and the command agents use. (O6, O8)
2. **One command for each host.** One installs the hub host, with the hub and the forge;
   one installs each work host.
   Each shows its privileged steps before it runs them. (O2, O6)
3. **Everything particular is configuration.** Repositories, hosts, seats, models, the
   forge, labels, gates and release targets. (O6)
4. **A rule is set once.** The coordinator, the gate and every seat read the same setting.
   They cannot drift apart. (O2, O8)
5. **`doctor` says what is wrong.** One command checks the configuration, the hub, the
   forge, the agent CLIs, the services, the disk and the boundaries between users. It
   names the fix. (O2, O5)
6. **Secrets are held apart.** The hub services, the seats, the builders and the landing
   step run as separate users or in sandboxes. An agent cannot read a credential that is
   not its own. (O3, O4)
7. **An upgrade loses no work.** It goes host by host. Running turns finish first. The
   previous version is kept, and a failed check brings it back. (O2)
8. **Nothing is set up by hand twice.** A step someone took by hand to make the fleet work
   becomes part of the installer, so a new fleet comes up the same as this one. (O2, O6)
9. **The fleet can work on itself.** hgl-ai's own changes go through the fleet like any
   other repository's. Their tests use a private hub and never touch the running one. A
   landed change is live only once it is deployed. (O2, O3)

## Never

- A setting that exists in two places with two values.
- A host, account or address of this fleet written into the code.
