import { describe, expect, it } from "vitest";
import { age, ownerClock, ownerDay, parseBacklog, parseLanded, realStamp, parsePrs, parseTasks, parseTrees, relative, span, stampMs, stage, when } from "./parse";
import { runOut, severity, windowMinutes } from "./tables";

describe("parsers", () => {
  it("reads the prs table", () => {
    const t = parsePrs(
      "# read 20260105T120000Z\n# cost 13 remaining 4945 resetAt x\n" +
        "alpha\t11\t1111111111\topen\tfindings\t2\tpass\t20260105T120000Z\n" +
        "# pr\talpha\t11\t2\t3\n" +
        "alpha\t14\t4444444444\tdraft\tnone\t0\tnone\t20260105T120000Z\n# pr\talpha\t14\t-\t-\n" +
        "# pr\tbeta\t1\t1\t1\n# taskpr\talpha\t552\t11\n# taskpr\tbad/repo\t1\t2\n# taskpr\talpha\t0\t11\nbroken line\n",
    );
    expect(t.read).toBe("20260105T120000Z");
    expect(t.taskPrs).toEqual([{ repo: "alpha", issue: 552, pr: 11 }]);
    expect(t.rows).toEqual([
      { repo: "alpha", number: 11, head: "1111111111", draft: false, bot: "findings", unresolved: 2, checks: "pass", passed: 2, total: 3 },
      { repo: "alpha", number: 14, head: "4444444444", draft: true, bot: "none", unresolved: 0, checks: "none", passed: null, total: null },
    ]);
    // A table from before the `# pr` lines: no counts. A later field (a title) is skipped.
    expect(parsePrs("alpha\t11\t1\topen\tclean\t0\tpass\tx\n").rows[0]).toMatchObject({ total: null });
    const later = parsePrs("alpha\t11\t1\topen\tclean\t0\tpass\tx\n# pr\talpha\t11\t1\t1\tA title\n").rows[0];
    expect(later).toMatchObject({ passed: 1, total: 1 });
    expect(JSON.stringify(later)).not.toContain("A title");
  });

  it("reads the backlog, labels with spaces too", () => {
    const b = parseBacklog(
      "# read 20260105T120000Z\n# open alpha 9\n# label alpha good first issue 2\n# label beta codex 2\n# priority beta alpha\n" +
        "alpha\t105\tcodex-priority\t20260103T080000Z\tPriority work\n",
    );
    expect(b.read).toBe("20260105T120000Z");
    expect(b.labels).toEqual([
      { repo: "alpha", label: "good first issue", open: 2 },
      { repo: "beta", label: "codex", open: 2 },
    ]);
    expect(b.priority).toEqual(["beta", "alpha"]);
    expect([...b.open]).toEqual([["alpha", 9]]);
    expect(b.queue).toEqual([
      { repo: "alpha", number: 105, class: "priority", created: "20260103T080000Z", title: "Priority work" },
    ]);
  });

  it("reads landings newest first and tasks by issue", () => {
    const l = parseLanded("20261127T040000Z alpha #5 0123abcd\n20261128T010000Z beta #9 abcdef01\n", ["alpha", "beta"]);
    expect(l.map((x) => [x.repo, x.pr, x.sha])).toEqual([["beta", "#9", "abcdef01"], ["alpha", "#5", "0123abcd"]]);
    // Only the four documented fields: a fifth (a title, a path) is never kept, and a line
    // without them is skipped (r5 on #230).
    const odd = parseLanded(
      "20261127T040000Z alpha #5 0123abcd Bluebird title /home/bluebird\n" +
        "not a landing at all\n20261127T040000Z alpha 5 0123abcd\n20261127T040000Z alpha #6 /home/bluebird\n" +
        "yesterday alpha #7 0123abcd\n20261127T040000Z ../x #8 0123abcd\n" +
        // Not a configured repository, no pull request 0, no February 31 or hour 24 (#232).
        "20261127T040000Z .. #5 0123abcd\n20261127T040000Z . #5 0123abcd\n20261127T040000Z gamma #5 0123abcd\n" +
        "20261127T040000Z alpha #0 0123abcd\n20261127T040000Z alpha #05 0123abcd\n" +
        "20260231T040000Z alpha #5 0123abcd\n20261127T240000Z alpha #5 0123abcd\n20261127T046000Z alpha #5 0123abcd\n",
      ["alpha", "beta"],
    );
    expect(odd).toEqual([{ at: "20261127T040000Z", repo: "alpha", pr: "#5", sha: "0123abcd", line: "20261127T040000Z alpha #5 0123abcd" }]);
    // A case-only rename of a configured repository keeps its history, under the configured
    // name; only ASCII case folds (the Kelvin sign is not k) (r6 on #235).
    const cased = parseLanded("20261127T040000Z Alpha #5 0123abcd\n20261128T010000Z ALPHA #6 abcdef01\n20261128T020000Z \u212Aappa #7 abcdef01\n", ["alpha", "kappa"]);
    expect(cased.map((x) => [x.repo, x.pr, x.line])).toEqual([
      ["alpha", "#6", "20261128T010000Z ALPHA #6 abcdef01"],
      ["alpha", "#5", "20261127T040000Z Alpha #5 0123abcd"],
    ]);
    expect(parseLanded("20261127T040000Z alpha #5 0123abcd\n", ["Alpha"]).map((x) => x.repo)).toEqual(["Alpha"]);
    // No repositories known yet: no landings.
    expect(parseLanded("20261127T040000Z alpha #5 0123abcd\n", [])).toEqual([]);
    expect([realStamp("20240229T235959Z"), realStamp("20250229T000000Z"), realStamp("20261131T000000Z")]).toEqual([true, false, false]);
    const text = "alpha\t7\tsendback\tcontroller\tw1\t20261128T000000Z\nnot a line\n# tree\tshort\n";
    const t = parseTasks(text);
    expect(t.get("alpha#7")).toEqual({ kind: "sendback", sender: "controller", recipient: "w1", at: "20261128T000000Z" });
    expect(t.size).toBe(1);
    const trees = parseTrees(
      "# tree\tlab1\tr1\talpha\t7\treview\t20261128T000000Z\treview\tcontroller\tr1\t20261128T010000Z\n" +
        "# tree\tlab1\tw1\talpha\t7\timplement\t20261128T000000Z\t-\t-\t-\t-\n# tree\tshort\n",
    );
    expect(trees).toEqual([
      { id: "lab1.r1.alpha-7-review", host: "lab1", seat: "r1", repo: "alpha", issue: 7, review: true, created: "20261128T000000Z",
        last: { kind: "review", sender: "controller", recipient: "r1", at: "20261128T010000Z" } },
      { id: "lab1.w1.alpha-7", host: "lab1", seat: "w1", repo: "alpha", issue: 7, review: false, created: "20261128T000000Z", last: undefined },
    ]);
  });

  it("names stages and ages as the console does", () => {
    expect(stage({ kind: "assign", sender: "c", recipient: "w1", at: "" }, false)).toBe("assigned");
    expect(stage({ kind: "receipt", sender: "r", recipient: "c", at: "" }, false)).toBe("in review");
    expect(stage({ kind: "sendback", sender: "c", recipient: "w1", at: "" }, false)).toBe("sent back");
    for (const kind of ["done", "landed", "closed"]) {
      expect(stage({ kind, sender: "c", recipient: "w1", at: "" }, false)).toBe("done");
      expect(stage({ kind, sender: "c", recipient: "all", at: "" }, true), "a review tree kept after the end").toBe("done");
    }
    expect(stage(undefined, true)).toBe("in review");
    expect(stage(undefined, false)).toBe("in progress");
    const now = Date.UTC(2026, 10, 28, 12, 0, 0);
    expect([relative(now - 30_000, now), relative(now - 5 * 60_000, now), relative(now + 190 * 60_000, now)]).toEqual([
      "just now",
      "5m ago",
      "in 3h 10m",
    ]);
    expect([span(45), span(120), span(1440 * 2 + 240), span(1440)]).toEqual(["45m", "2h", "2d 4h", "1d"]);
    expect([age(5), age(125), age(3 * 1440 + 7), age(-3)]).toEqual(["5m", "2h", "3d", "0m"]);
  });

  it("shows the owner's zone across midnight and daylight saving", () => {
    const stamp = "20261129T234059Z";
    expect(when(stamp, "Asia/Dubai")).toBe("2026-11-30 03:40 +04:00");
    expect(when(stamp)).toBe("2026-11-29 23:40 UTC");
    expect(when(stamp, "Mars/Olympus")).toBe("2026-11-29 23:40 UTC");
    expect(when(stamp, "America/New_York")).toBe("2026-11-29 18:40 -05:00");
    expect(when("20260629T234059Z", "America/New_York")).toBe("2026-06-29 19:40 -04:00");
    expect(when("soon", "Asia/Dubai")).toBe("soon");
  });

  it("judges a limit's run-out risk by its burn rate so far", () => {
    const H = 3_600_000;
    const now = Date.UTC(2026, 10, 28, 12, 0, 0);
    expect([windowMinutes("5h"), windowMinutes("week"), windowMinutes("90m"), windowMinutes("x")]).toEqual([300, 10080, 90, null]);
    // 5h window, 4h left: 1h in, 30% used: on pace for 150%, out in 1h 20m, 2h 40m before the reset.
    const out = runOut(30, now + 4 * H, "5h", now, now);
    expect(out).toMatchObject({ level: "out", projected: 150 });
    expect(out.outAt).toBe(now + (70 / 30) * H);
    expect(out.text).toBe("on pace for 150%: runs out in about 2h 20m, 1h 40m before the reset");
    // 3h in, 50% used: 83% by the reset; watch.
    expect(runOut(50, now + 2 * H, "5h", now, now)).toMatchObject({ level: "watch", projected: 83 });
    expect(runOut(10, now + 2 * H, "5h", now, now)).toMatchObject({ level: "ok", projected: 17 });
    // Decided before rounding (r5 on #230): 20.09% a fifth into a week is on pace for 100.45%,
    // over the limit, so it runs out before the reset; it shows as 100.5%, not 100%.
    const week = 7 * 24 * H;
    const over = runOut(20.09, now + 0.8 * week, "week", now, now);
    expect(over).toMatchObject({ level: "out", projected: 100.5 });
    expect(over.outAt).not.toBeNull();
    expect(over.text).toContain("runs out");
    // Just under 80, unrounded: 79.6 is ok, though it would show as 80.
    expect(runOut(15.92, now + 0.8 * week, "week", now, now)).toMatchObject({ level: "ok", projected: 80 });
    // Reaching 100% at the reset itself is not out (#232): 5.2% 15m 36s into a 5h window
    // projects to 100.00000000000001 in floating point, and runs out exactly at the reset.
    const atReset = runOut(5.2, now + 5 * H - 936_000, "5h", now, now);
    expect(atReset).toMatchObject({ level: "watch", projected: 100, outAt: null, text: "on pace for 100% by the reset" });
    expect(severity(5.2, atReset.level)).toBe("warn");
    // A second less into the window, a faster rate: out before the reset.
    expect(runOut(5.2, now + 5 * H - 935_000, "5h", now, now)).toMatchObject({ level: "out", projected: 100.2 });
    // The record's own time counts, not the page's: observed an hour ago.
    expect(runOut(30, now + 3 * H, "5h", now - H, now).outAt).toBe(now - H + (70 / 30) * H);
    expect(runOut(100, now + H, "5h", now, now).level).toBe("out");
    // A full window that has since reset: no longer "limit reached".
    expect(runOut(100, now - H, "5h", now - 2 * H, now)).toMatchObject({ level: "reset", projected: null });
    expect(severity(100, "reset")).toBe("reset");
    // Classified before rounding: 89.96 is not 90.
    expect(severity(89.96, "ok")).toBe("warn");
    expect(severity(90, "ok")).toBe("crit");
    // No forecast is its own word, not "on track"; near the limit it is still a risk.
    expect(severity(10, "unknown")).toBe("none");
    expect(severity(95, "unknown")).toBe("crit");
    expect(severity(10, "ok")).toBe("ok");
    expect(runOut(5, now + 299 * 60_000, "5h", now, now).level).toBe("unknown");
    expect(runOut(5, null, "5h", now, now).level).toBe("unknown");
  });
});

describe("owner time labels", () => {
  it("shows the clock and the day in the owner's zone", () => {
    const at = stampMs("20261130T210000Z")!;
    expect(ownerClock(at, "Asia/Dubai")).toBe("01:00");
    expect(ownerDay(at, "Asia/Dubai")).toBe("1 Dec 2026");
    expect(ownerClock(at, "UTC")).toBe("21:00");
    expect(ownerDay(at, "Mars/Olympus")).toBe("30 Nov 2026");
  });
});
