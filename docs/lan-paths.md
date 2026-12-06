# Direct LAN paths between fleet hosts

hgl-ai#1159: the per-peer path resolver (crate `hgl-ai-lan`, slice 1) and the builder's
remote connections (slice 2). Provider endpoints (slice 3) adopt it later. The console,
NATS and the forge stay on Tailscale.

## Resolution

A peer is named by its Tailscale name. Candidates, in preference order:

1. `[[lan.peer]] endpoints`, as listed.
2. Tailscale's direct endpoint (`tailscale ping` "via"), when it is a LAN address
   (RFC 1918, link-local, IPv6 unique-local). A public or relayed path is not a candidate.

The peer's DNS or mDNS name is never a candidate. On a host with wired and Wi-Fi NICs it
may resolve to Wi-Fi. List the wired address first; set `via = false` if Tailscale's
endpoint may be the Wi-Fi one.

The resolver chooses the first candidate that passes both checks:

- **Probe:** the candidate accepts a TCP connection within `probe_ms`.
- **Identity:**
  - ssh: a host key from `ssh-keyscan` matches one pinned in `known_hosts` for the
    Tailscale name (`[name]:port` off port 22). An unpinned name is not verified.
  - TLS: the certificate verifies for the Tailscale name. Name TLS peers by their full
    name.

Otherwise the resolver uses Tailscale. A failed identity check logs a warning; an
unverified endpoint and the chosen path log at `info`. `hgl-ai lan resolve` reports every
candidate's outcome.

## Cache and connections in flight

- The resolver caches a path per peer and service, in the process.
- A LAN path is cached for 10 minutes. A Tailscale fallback is cached for 60 seconds, so
  a LAN path that returns is found soon.
- A path is chosen at connect time. A connection keeps its path for its life and never
  migrates. A path change applies to the next connection.
- If a LAN connection fails, the caller calls `forget` and reconnects. The next
  resolution probes again. If a LAN endpoint stops answering between probe and connect,
  the connection goes over Tailscale.
- The ssh ProxyCommand runs once per connection, so it probes every time (about one
  `tailscale ping` and one key scan). No path is kept on disk: a stale path could name a
  host that has moved.

## Configuration

`[lan]` in the host configuration. `hgl-ai lan` reads this table alone. No file or no
table means the defaults.

```toml
[lan]
probe_ms = 800            # each step: connect, then identity check

[[lan.peer]]
name = "<tailscale-name>"
endpoints = ["<wired-address>", "<wifi-address>"]   # preferred first
via = false               # skip Tailscale's endpoint for this peer
```

## Builder remotes

A proxy builder's master connection to a `[[builder.remote]]` (docs/build.md §2a) carries
the remote's git commands, its step output and its artifacts. The builder resolves the
path before each master it starts:

- The remote's Tailscale name is the `HostName` that `ssh -G ALIAS` reports. Its pin is
  the one ssh checks: `HostName`, or `[HostName]:port` off port 22.
- A LAN path: the master dials the endpoint with `HostName=<address>` and
  `HostKeyAlias=<pin name>`, so ssh still checks the key pinned to the Tailscale name.
- A LAN master that does not come up (refused, timed out, another key): a warning, the path
  is forgotten, and the alias is dialled as configured (Tailscale).
- The alias is used as configured, unprobed, when the ssh configuration picks its own route
  (`ProxyCommand`, `ProxyJump`, `HostKeyAlias`) or `HostName` is an address.
- Each connect logs `connected: <path>` at `info`; the default log filter includes it
  (`hgl_ai_build::exec::route`).
- A master keeps its path until it drops; the reconnect resolves again.

Git fetch and push go to the forge over HTTPS. The forge listens on the tailnet only, so
they stay on Tailscale until a LAN listener is decided.

## Commands

- `hgl-ai lan resolve PEER [--tls] [--port N] [--json]`: the chosen path and every
  candidate's outcome.
- `hgl-ai lan ssh-proxy HOST PORT`: an ssh ProxyCommand. This replaces the operator's
  interim `lan-first` script:

  ```
  Host <tailscale-name>
      ProxyCommand hgl-ai lan ssh-proxy %h %p
  ```

  ssh still checks the host key against the name it was given. If an endpoint changes
  hands after the probe, the connection fails and does not fall back. Set
  `HGL_AI_LOG=hgl_ai_lan=info` to see the chosen path.
