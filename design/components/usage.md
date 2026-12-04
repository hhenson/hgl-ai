# Usage

**Purpose.** Know what each subscription has left, and what the work costs.

**Leans on.** Each vendor CLI's own usage report. The hub's events.

**Ours.** The usage service: one record for each account, the forecast, and the cost of a
landed change.

The usage service is the one part that counts. Seats, roles and hosts only publish what
happened.

## Required features

1. **Every account in one table.** For each login: the share used, and when it resets.
   Whichever host holds the login publishes a `usage` event for it, and the usage service
   builds the table. An `allowance-spent` event shows its account as spent until it
   returns. Finding out costs no model turn. (O1, O5)
2. **Running out is forecast.** The rate of use so far is set against the time to the reset.
   An account on course to run out is flagged before it does. (O1, O2)
3. **The cost of a landed change.** Seats publish a `run` event for each run. From `run`,
   `receipt` and `merged` events the usage service counts tokens and runs by seat, by role
   and by task, with the rounds of review each change took. The owner sees where the
   tokens go and whether the trend is down. (O1, O5)
4. **Limits steer the work.** The owner sets which accounts are preferred for which work,
   and when: peak or off-peak. Routing follows that. On an `allowance-spent` event the
   controller moves that seat's work to a fallback. It never picks a family that would
   break a review's independence. With no fallback the work waits until the allowance
   returns, and the owner can see why. (O1, O2, O3)

## Never

- An allowance that runs out with no warning.
- A cost that cannot be traced to a seat and a task.
- A count kept anywhere but the usage service.

## Example

```text
account           used   resets in   forecast
Claude, host A    80%    2d          runs out in 1d
GPT, host A       25%    6d          ok
Gemini, host B    40%    3d          ok
```
