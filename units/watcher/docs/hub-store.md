# The hub's store

A full store of the hub refuses every write, so every unit stops at once (hgl-ai#8402).
The watcher reports `hub_store` well before that, for the file store and the memory store
each. The levels, the limits and their defaults are in
[the contract](../../../contracts/README.md#the-hubs-store-as-a-whole).

## Where the figures come from

On each tick of its schedule the watcher reads the hub's monitor port:
`GET /jsz?streams=true&config=true`.
One answer has the use and the limit of the file store (`storage`, `config.max_storage`) and of the memory store (`memory`, `config.max_memory`).
It also has the name, the size (`state.bytes`) and the kind (`config.storage`) of each stream, and a bucket is the stream `KV_<bucket>`.
The integration test reads them from a real `nats-server`.

The port needs no key, and no right on the hub is needed.
It is on the hub's loopback address, and the watcher runs on the hub's host.
Install writes the address as `[hub_store] monitor` into the host file there.
The service reads the address at its start, and the port on each tick and for each answer on its health.

The other ways fall short:

- `$JS.API.INFO` needs a new right, the `account-info` row in `contracts/watcher/hub.toml`, and names no stream.
- `doc.bridge.load.v1` needs a new read right, and has the total of the file store alone.

## Growth

Each look goes into the ledger, and looks that no later one needs are dropped.
Growth is measured from the newest look that is at least `hub_store_growth_over` old.
So there is none for the first 30 minutes.
A look more than twice as old does not count: after a longer stop the growth is measured anew.
So the watcher's schedule must not be slower than `hub_store_growth_over`.

## When figures are missing

| What is missing | Alarms | Shown by |
| --- | --- | --- |
| The port gives no answer in 5 seconds, or a wrong one | None begins and none ends | `hub-store` of health warns, `watcher check` fails as incomplete |
| The host file has no address | The same | `hub-store` of health warns, `watcher check` says so and passes |
| The command runs through a relay | The same | As above, with the relay as the reason |
| The growth is not measured yet | The time left begins no alarm, and ends none that is open | The alarm's text |
| A store has no limit | It is not judged | `hub-store` of health |
