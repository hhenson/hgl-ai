import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { expect, it } from "vitest";
import { OwnerTimeZone } from "./OwnerTime";
import { heartbeatBadge, SchedulesTable } from "./Schedules";
import type { ScheduleRow, SchedulerHeartbeat } from "./api";

const SAMPLE: ScheduleRow[] = [
  {
    name: "watch",
    schedule: "every 5m",
    source: "config",
    last_ran: "20261206T145500Z",
    last_due: "20261206T145500Z",
    last_manual: null,
    next: "20261206T150000Z",
    seq: 12,
    misses: 0,
    grace_secs: 300,
    not_after_secs: 300,
    overdue: false,
    pending: false,
  },
  {
    name: "custom",
    schedule: "cron 0 * * * * UTC",
    source: "dynamic",
    last_ran: null,
    last_due: null,
    last_manual: null,
    next: "20261206T140000Z",
    seq: 0,
    misses: 2,
    grace_secs: 60,
    not_after_secs: 60,
    overdue: true,
    pending: false,
  },
];

it("renders schedule rows with trigger on all and remove only on dynamic", () => {
  const html = renderToStaticMarkup(
    createElement(
      OwnerTimeZone.Provider,
      { value: "UTC" },
      createElement(SchedulesTable, {
        schedules: SAMPLE,
        busy: null,
        onTrigger: () => {},
        onRemove: () => {},
      }),
    ),
  );
  expect(html).toContain("watch");
  expect(html).toContain("every 5m");
  expect(html).toContain("custom");
  expect(html).toContain("overdue");
  expect(html).toContain("Trigger");
  expect(html).toContain("Remove");
  // Remove appears once (for dynamic `custom`), Trigger appears twice.
  expect(html.match(/>Trigger</g)?.length).toBe(2);
  expect(html.match(/>Remove</g)?.length).toBe(1);
});

it("renders heartbeat status badges for missing, stale, overdue and healthy", () => {
  expect(renderToStaticMarkup(heartbeatBadge(null))).toContain("Scheduler not running");
  const base: SchedulerHeartbeat = {
    instance: "hub-1:7",
    lease: 1,
    at: "20261206T150000Z",
    stale: false,
    schedules: 2,
    armed: 2,
    overdue: 0,
  };
  expect(renderToStaticMarkup(heartbeatBadge(base))).toContain("Running");
  expect(renderToStaticMarkup(heartbeatBadge({ ...base, overdue: 1 }))).toContain("1 overdue");
  expect(renderToStaticMarkup(heartbeatBadge({ ...base, stale: true }))).toContain("Heartbeat stale");
});
