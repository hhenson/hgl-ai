# The hub's store

A full store of the hub refuses every write, so every unit stops at once (hgl-ai#8402).

## Where the figures come from

The watcher reads the hub's monitor port: `GET /jsz?streams=true&config=true`.
One answer has the use and the limit of the file store (`storage`, `config.max_storage`) and of the memory store (`memory`, `config.max_memory`).
It also has the name, the size (`state.bytes`) and the kind (`config.storage`) of each stream, and a bucket is the stream `KV_<bucket>`.
This was seen on a scratch `nats-server` 2.15.3 with a stream of each kind.

The port needs no key, and no new right on the hub is needed.
It is on the hub's loopback address, and the watcher runs on the hub's host.
Install writes the address as `[hub_store] monitor` into the host file there.

The other ways fall short:

- `$JS.API.INFO` needs a new right, the `account-info` row in `contracts/watcher/hub.toml`, and names no stream.
- `doc.bridge.load.v1` needs a new read right, and has the total of the file store alone.

## When there is an alarm

| Level | From | Default |
| --- | --- | --- |
| `high` | a share of the limit | 70 % |
| `critical` | a second share, or fewer hours left than a limit | 90 %, 6 hours |

Growth is measured from the newest look that is at least 30 minutes old, so there is none in the first 30 minutes.
The looks are kept over a restart.
The two levels are two incidents for each store: the first alarm is not repeated when the urgent one comes or ends.
`critical` can come below the first share, where the store grows fast.

## State of the work

`src/hub_store.rs` reads the port, measures and decides.
Nothing calls it yet: `evt.watcher.stall` has no kind for this alarm, and `doc.rules.v2` has no rows for its limits.
In order, before the watcher can report:

1. The contract (hgl-ai#8414), after v8 of the stall (hgl-ai#8122), and the watcher's card (hgl-ai#8417).
2. State and the notifier read it (hgl-ai#8415), and the rules have an `urgent` row (hgl-ai#8416).
3. The watcher reads the limits and the address, keeps the looks in its ledger and publishes (hgl-ai#8402).
