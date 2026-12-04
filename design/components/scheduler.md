# Scheduler

**Purpose.** Say when each timed job is due, and do none of the work.

**Leans on.** The hub, to publish ticks and to keep its state.

**Ours.** The scheduler: the registered schedules and their ticks.

The scheduler is a service of its own. It uses the hub and is not part of it. It keeps its
state on the hub, as every service does.

## Required features

1. **Every timer is a registered schedule.** The digest, the status report, the watcher's
   round and anything else that runs on a timer is registered with the scheduler. No part
   keeps a timer of its own. (O2, O8)
2. **A schedule only publishes a tick.** When a schedule is due, the scheduler publishes a
   `tick` event that names it. The parts that subscribe do the work. (O6, O8)
3. **Seen and triggered.** The owner and the controller can see when each schedule last
   ran and when it runs next, and can trigger one. A schedule that did not run is a stall,
   which the [watcher](coordinator.md#the-watcher) publishes. (O2, O5)

## Never

- A part with a timer of its own.
- A schedule that does work itself.

## Example

```text
schedule   every   last ran   next
digest     1h      14:00      15:00
report     4h      12:00      16:00
watch      5m      14:55      15:00
```

At 15:00 the scheduler publishes two ticks, `digest` and `watch`. The notifier sends the
digest. The watcher reads the shared picture.
