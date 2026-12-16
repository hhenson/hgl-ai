import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import type { BuildersSnapshot, PowerObservation } from "./api";
import type { Transaction } from "./diff";
import { columnDefs, LinkedText } from "./Grid";
import { type Entry, follow } from "./hub";
import { Store } from "./store";
import { SCHEDULED, TABLES } from "./tables";

const NOW = Date.UTC(2026, 10, 28, 10, 0, 0);
const LINKS = {
  alpha: { owner: "o", web_base: "https://forge.example" },
  beta: { owner: "o", web_base: "https://forge.example" },
};

function store() {
  const s = new Store({ staleAfterMs: 3 * 86_400_000, hostsTtlMs: 120_000 }, () => NOW, 1);
  const seen: Record<string, Transaction[]> = {};
  for (const t of TABLES) s.subscribe(t.id, (tx) => (seen[t.id] ??= []).push(tx));
  return { s, seen };
}

/** A `# tree` line of `tasks`, with the seat's last note (`KIND\tSENDER\tRECIPIENT\tAT`). */
const tree = (seat: string, issue: number, review = false, last = "-\t-\t-\t-") =>
  `# tree\tlab1\t${seat}\talpha\t${issue}\t${review ? "review" : "implement"}\t20261128T080000Z\t${last}\n`;

describe("Store", () => {
  it("links a task's issue and pull request separately", () => {
    const html = renderToStaticMarkup(createElement(LinkedText, {
      text: "alpha #552", url: "https://forge.example/o/alpha/issues/552",
      secondary: "PR #554", secondaryUrl: "https://forge.example/o/alpha/issues/554",
    }));
    expect(html).toContain('href="https://forge.example/o/alpha/issues/552"');
    expect(html).toContain('href="https://forge.example/o/alpha/issues/554"');
    expect(html).toContain("alpha #552");
    expect(html).toContain("PR #554");
    expect(html).toContain("→");
  });

  it("links a review seat and tree through its implementor task", () => {
    const { s } = store();
    s.put("HGL_HOSTS", "lab1", JSON.stringify({
      host: "lab1", memcap_gb: 64, work_root_free_gb: 500, updated_at: "x",
      seats: [{ seat: "r1", role: "reviewer", runtime: "codex", family: "gpt", model: "g", turn: {
        task: { repo: "alpha", issue: 12 }, review: true, started_at: "20261128T095900Z",
      } }],
    }));
    s.put("HGL_STATE", "tasks", tree("r1", 12, true));
    s.put("HGL_STATE", "prs", "# taskpr\talpha\t7\t12\n");
    s.setContext({ forgeLinks: LINKS });
    s.flush();
    expect(s.rows("hosts")[0]).toMatchObject({
      doing: "alpha #7 (review)", doing_url: "https://forge.example/o/alpha/issues/7",
      doing_pr: "PR #12", doing_pr_url: "https://forge.example/o/alpha/issues/12",
    });
    expect(s.rows("tasks")[0]).toMatchObject({
      task: "alpha #7", task_url: "https://forge.example/o/alpha/issues/7",
      task_pr: "PR #12", task_pr_url: "https://forge.example/o/alpha/issues/12",
    });
  });

  it("shows idle implementors and unassigned issues from coordinator snapshots", () => {
    const { s } = store();
    s.setContext({ forgeLinks: LINKS, workLabels: { alpha: { ready: "Up next" } } });
    s.put("HGL_STATE", "backlog", "# unassigned alpha 12\n# unassigned bad/repo 13\nalpha\t14\tcodex\t20261128T080000Z\tClaimable\n");
    s.put("HGL_STATE", "dispatch.idle", JSON.stringify({
      seats: { w2: { since: "20261128T090000Z" }, "bad/seat": { since: "20261128T080000Z" }, w3: { since: 42 } },
    }));
    s.flush();
    expect(s.rows("unassigned")).toEqual([
      { id: "alpha#12", issue: "alpha #12", issue_url: "https://forge.example/o/alpha/issues/12" },
    ]);
    expect(s.rows("queue")).toMatchObject([{ id: "alpha#14", class: "Up next" }]);
    expect(s.rows("idle_implementors")).toEqual([{ id: "w2", seat: "w2", since: "20261128T090000Z" }]);
    s.put("HGL_STATE", "dispatch.idle", '{"seats":{}}');
    s.flush();
    expect(s.rows("idle_implementors")).toEqual([]);
  });

  it("shows the preferred train order and rejects malformed rows", () => {
    const { s } = store();
    s.put("HGL_STATE", "prs", "# train\talpha\t7\t1\tready\n# train\talpha\t9\t2\tauthor-working\n# train\tbad/repo\t1\t3\tready\n");
    s.flush();
    expect(s.rows("train").map((row) => [row.id, row.position, row.state])).toEqual([
      ["alpha#7", 1, "ready"], ["alpha#9", 2, "author working"],
    ]);
  });
  it("shows what is scheduled to land, and a build job as its run record has it", () => {
    const { s } = store();
    const car = (pr: number, position: number, more: object) =>
      `# car\t${JSON.stringify({ repo: "alpha", pr, position, head: "1111", base: "aaaa", state: "waiting for build", since: "20261128T090000Z", ...more })}\n`;
    s.put("HGL_STATE", "prs",
      "# read 20261128T095500Z\n# pipeline 20261128T095600Z\n" +
      car(9, 1, { car: true, tier: 2, why: "macos queued", bot: "clean", builds: [
        { platform: "linux", state: "pass", builder: "lin1", job: "b-1" },
        { platform: "macos", state: "queued", builder: "mac1", job: "b-2" },
      ] }) +
      car(8, 2, { car: true, state: "would merge" }) +
      car(7, 3, { state: "held", preference: 1, receipt: "r1 (gpt): clean" }) +
      car(3, 1, { repo: "beta", car: true, state: "would merge" }) +
      "# taskpr\talpha\t552\t9\n# car\tnot json\n# car\t{\"repo\":\"bad/repo\",\"pr\":1}\n");
    s.setContext({ forgeLinks: LINKS });
    s.flush();
    // Each repository's own order, and the cars told from those waiting to enter.
    expect(s.rows("scheduled").map((r) => [r.pr, r.position, r.rides, r.state, r.eta])).toEqual([
      ["alpha #552", 1, "main", "waiting for build", "Unknown"],
      ["alpha #8", 2, "main + #9", "would merge", "Unknown"],
      ["beta #3", 1, "main", "would merge", "Builds complete"],
    ]);
    expect(s.rows("admission")).toMatchObject([{ pr: "alpha #7", position: 1, preference: 1, state: "held" }]);
    const sorted = columnDefs(SCHEDULED, [], "UTC").filter((c) => c.sort).map((c) => [c.field, c.sort, c.sortIndex]);
    expect(sorted).toEqual([["repo", "asc", 0], ["position", "asc", 1]]);
    expect(s.rows("scheduled")[0]).toMatchObject({
      pr_url: "https://forge.example/o/alpha/issues/552", task_pr: "PR #9", task_pr_url: "https://forge.example/o/alpha/issues/9",
    });
    const taskFilter = columnDefs(SCHEDULED, [], "UTC").find((c) => c.field === "pr")!.filterValueGetter;
    if (typeof taskFilter !== "function") throw new Error("task column has no filter text");
    expect(taskFilter({ data: s.rows("scheduled")[0] } as never)).toBe("alpha #552 → PR #9");
    expect(s.rows("prs")).toEqual([]);
    expect(s.getMeta().notes.landings.readAt).toBe(Date.UTC(2026, 10, 28, 9, 56));

    // The job starts: the run record says so before the coordinator reads again.
    const built = () => s.rows("scheduled")[0].builds;
    s.put("HGL_BUILD", "run.last", JSON.stringify({ repo: "alpha", platform: "macos", status: "pass", wall_ms: 10 * 60000 }));
    s.put("HGL_BUILD", "run.other", JSON.stringify({ repo: "beta", platform: "macos", status: "pass", wall_ms: 60 * 60000 }));
    s.put("HGL_BUILD", "run.b-2", JSON.stringify({ id: "b-2", repo: "alpha", base: "aaaa", platform: "macos", host: "mac1", head: "1111", status: "running", started_at: "20261128T095800Z" }));
    s.flush();
    expect(built()).toBe("linux: pass; macos: building on mac1");
    expect(s.rows("scheduled")[0]).toMatchObject({ state: "building on macos", eta: "~8m" });
    expect(s.rows("scheduled")[1].eta).toBe("~8m");
    s.put("HGL_STATE", "power", JSON.stringify([{ builder: { label: "mac1", power: { state: "asleep" } } }]));
    s.flush();
    expect(s.rows("scheduled")[0]).toMatchObject({ state: "build paused on macos", eta: "Unknown" });
    expect(s.rows("runs").find((r) => r.run === "b-2")?.status).toBe("paused");
    for (const [status, step] of [["fail", "build failed on macos"], ["pass", "waiting for gate"]]) {
      s.put("HGL_BUILD", "run.b-2", JSON.stringify({ id: "b-2", repo: "alpha", base: "aaaa", platform: "macos", head: "1111", status }));
      s.flush();
      expect(s.rows("scheduled")[0].state).toBe(step);
    }
    s.put("HGL_STATE", "power", null);
    s.put("HGL_BUILD", "run.b-2", JSON.stringify({ id: "b-2", repo: "alpha", base: "bbbb", platform: "macos", head: "1111", status: "fail" }));
    s.flush();
    expect(built()).toBe("linux: pass; macos: queued on mac1");
    // A run of another head says nothing of this one.
    s.put("HGL_BUILD", "run.b-2", JSON.stringify({ id: "b-2", repo: "alpha", base: "aaaa", platform: "macos", head: "2222", status: "fail" }));
    s.flush();
    expect(built()).toBe("linux: pass; macos: queued on mac1");
    // The next published sequence moves #8 to the front in the existing grid.
    s.put("HGL_STATE", "prs", car(8, 1, { car: true }) + car(9, 2, { car: true }));
    s.flush();
    expect(s.rows("scheduled").map((r) => [r.pr, r.position, r.rides])).toEqual([
      ["alpha #8", 1, "main"], ["alpha #9", 2, "main + #8"],
    ]);
  });

  it("tracks a projected follower's build between pipeline snapshots", () => {
    const { s } = store();
    const car = (pr: number, position: number, state: string, more = {}) =>
      `# car\t${JSON.stringify({ repo: "alpha", car: true, head: "2222", base: "bbbb", since: "20261128T090000Z", pr, position, state, ...more })}\n`;
    s.put("HGL_STATE", "prs", car(7, 1, "would merge") +
      car(8, 2, "building ahead", { why: "macos queued", builds: [{ platform: "macos", state: "queued", builder: "mac1", job: "b-8" }] }) +
      car(9, 3, "would merge"));
    s.put("HGL_BUILD", "run.last", JSON.stringify({ repo: "alpha", platform: "macos", status: "pass", wall_ms: 10 * 60000 }));
    const run = (status: string) => s.put("HGL_BUILD", "run.b-8", JSON.stringify({
      id: "b-8", repo: "alpha", platform: "macos", host: "mac1", head: "2222", base: "bbbb", started_at: "20261128T095800Z", status,
    }));
    const check = (state: string, eta: string, why: string | null = null) => {
      s.flush();
      expect(s.rows("scheduled")[1]).toMatchObject({ state, eta, why });
      expect(s.rows("scheduled")[2].eta).toBe(eta);
    };
    check("building ahead", "~10m", "macos queued");
    run("running");
    check("building on macos", "~8m");
    s.put("HGL_STATE", "power", JSON.stringify([{ builder: { label: "mac1", power: { state: "asleep" } } }]));
    check("build paused on macos", "Unknown");
    run("fail");
    check("build failed on macos", "Unknown");
    run("not-run");
    check("build did not run on macos", "Unknown");
    run("pass");
    check("waiting for gate", "Builds complete");
  });

  it("turns a put or delete into one transaction of the rows that changed", () => {
    const { s, seen } = store();
    s.put("HGL_STATE", "tasks", "alpha\t7\tassign\tcontroller\tw1\t20261128T081500Z\n" + tree("w1", 7, false, "assign\tcontroller\tw1\t20261128T081500Z"));
    s.put("HGL_STATE", "prs", "# read 20261128T095500Z\nalpha\t12\t2222\topen\tclean\t0\tpending\tx\n");
    s.flush();
    expect(seen.tasks[0].add).toEqual([
      {
        id: "lab1.w1.alpha-7",
        task: "alpha #7",
        task_url: null,
        task_pr: null,
        task_pr_url: null,
        seat: "w1",
        work: "implement",
        stage: "assigned",
        turn: "idle",
        turn_since: null,
        last: "assign, controller to w1",
        last_at: "20261128T081500Z",
        host: "lab1",
        age: 120,
        stale: null,
      },
    ]);
    expect(seen.prs[0].add.map((r) => r.id)).toEqual(["alpha#12"]);
    expect(s.getMeta().counts).toEqual({ tasks: 1, prs: 1, queue: 0 });
    expect(s.getMeta().notes.prs.readAt).toBe(Date.UTC(2026, 10, 28, 9, 55));

    // One value changes: only the rows it changes move, in that table only.
    s.put("HGL_STATE", "prs", "# read 20261128T095500Z\nalpha\t12\t2222\topen\tclean\t0\tpass\tx\nalpha\t14\t4444\tdraft\tnone\t0\tnone\tx\n");
    s.flush();
    expect(seen.prs[1].update.map((r) => [r.id, r.checks])).toEqual([["alpha#12", "✓ pass"]]);
    expect(seen.prs[1].add.map((r) => r.id)).toEqual(["alpha#14"]);
    expect(seen.tasks.length).toBe(1);

    // A key deleted is a row removed; the stage follows the coordinator's summary.
    s.put("HGL_STATE", "tasks", tree("w1", 7, false, "ready\tw1\tcontroller\t20261128T090000Z"));
    s.flush();
    expect(seen.tasks[1].update[0].stage).toBe("ready");
    s.put("HGL_STATE", "tasks", null);
    s.flush();
    expect(seen.tasks[2].remove.map((r) => r.id)).toEqual(["lab1.w1.alpha-7"]);
    expect(s.getMeta().counts.tasks).toBe(0);
  });

  it("shows a paused turn after its heartbeat expires, and flags a main laptop", () => {
    const { s } = store();
    s.put("HGL_STATE", "tasks", tree("w1", 7));
    s.put("HGL_HOSTS", "bridge.primary.a", JSON.stringify({ host: "primary", bridge: { id: "a" }, seats: [] }), NOW, false, 1);
    s.put("HGL_STATE", "power", JSON.stringify([
      { bridge: { host: "lab1", seats: [{ seat: "w1", turn: { task: { repo: "alpha", issue: 7 } } }], power: { state: "presumed-asleep" } } },
      { bridge: { host: "primary", main_node: true, portable: true, seats: [] } }
    ]));
    s.flush();
    expect(s.rows("tasks")[0].turn).toBe("paused");
    expect(s.rows("hosts").map((r) => r.power).sort()).toEqual(["main node (laptop: must stay awake)", "presumed-asleep"]);
  });

  it("resynchronises a bucket after its watch restarts", () => {
    const { s, seen } = store();
    const host = (h: string) => JSON.stringify({ host: h, seats: [], memcap_gb: 1, work_root_free_gb: 1, updated_at: "x" });
    s.put("HGL_HOSTS", "a", host("a"));
    s.put("HGL_HOSTS", "b", host("b"));
    s.flush();
    // The watch starts again and delivers only `b`: `a` went while it was away.
    s.resync({ bucket: "HGL_HOSTS" });
    s.put("HGL_HOSTS", "b", host("b"));
    s.synced({ bucket: "HGL_HOSTS" });
    s.flush();
    expect(seen.hosts[1]).toEqual({ add: [], update: [], remove: [expect.objectContaining({ id: "a" })] });
  });

  it("shows a train's published step without a snapshot refresh, marked with each source's age", () => {
    const { s } = store();
    s.setContext({ forgeLinks: LINKS, githubRepos: ["alpha"] });
    const head = "a".repeat(40);
    const row = (state: string) => ({
      repo: "alpha", pr: 7, position: 1, car: true, head, state, since: "20261128T095800Z",
      builds: [{ platform: "linux", state: "building", builder: "lin1", job: "b-7" }],
    });
    const train = (rows: object[]) => JSON.stringify({
      cars: [{ pr: 7, head }], pending: null, left: [], view: { rows },
    });
    // The coordinator's row for the same pull request, five minutes older: it carries
    // the tier and author the train's read does not.
    s.put("HGL_STATE", "prs",
      "# pipeline 20261128T095500Z\n# car\t" +
      JSON.stringify({ repo: "alpha", pr: 7, position: 1, car: true, head, state: "would merge", since: "20261128T095000Z", tier: 2, author: "w1 (gpt)" }) + "\n");
    s.put("HGL_STATE", "train.alpha", train([row("building")]), NOW - 60_000);
    s.flush();
    expect(s.rows("scheduled")).toMatchObject([{
      pr: "alpha #7", state: "building", tier: 2, author: "w1 (gpt)",
      source: "train, read 1m ago + coordinator, read 5m ago",
    }]);
    // The train publishes a new step; nothing else changes.
    s.put("HGL_STATE", "train.alpha", train([row("would merge")]));
    s.flush();
    expect(s.rows("scheduled")[0]).toMatchObject({ state: "would merge", source: expect.stringContaining("train") });
    // A row only the coordinator has keeps its age.
    s.put("HGL_STATE", "prs",
      "# pipeline 20261128T095500Z\n# car\t" +
      JSON.stringify({ repo: "alpha", pr: 8, position: 2, car: false, head, state: "not entered", since: "20261128T095000Z" }) + "\n");
    s.flush();
    expect(s.rows("admission")).toMatchObject([{ pr: "alpha #8", source: "coordinator, read 5m ago" }]);
  });

  it("removes a train's car as soon as landed.log names it", () => {
    const { s } = store();
    s.setContext({ forgeLinks: LINKS, githubRepos: ["alpha"] });
    const head = "a".repeat(40);
    s.put("HGL_STATE", "train.alpha", JSON.stringify({
      cars: [{ pr: 7, head }], pending: null, left: [],
      view: { rows: [{ repo: "alpha", pr: 7, position: 1, car: true, head, state: "would merge", since: "20261128T095800Z" }] },
    }));
    s.flush();
    expect(s.rows("scheduled").map((r) => r.pr)).toEqual(["alpha #7"]);
    // The train's next pass has not run: the key still lists the car, but the log line
    // lands it now.
    s.put("HGL_STATE", "landed.log", "20261128T095900Z alpha #7 0123abcd\n");
    s.flush();
    expect(s.rows("scheduled")).toEqual([]);
    expect(s.rows("landings").map((r) => [r.pr, r.merge])).toEqual([["alpha #7", "0123abcd"]]);
  });

  it("resynchronises the train keys after their watch restarts", () => {
    const { s } = store();
    const head = "a".repeat(40);
    const train = (pr: number) => JSON.stringify({
      cars: [{ pr, head }], pending: null, left: [],
      view: { rows: [{ repo: "alpha", pr, position: 1, car: true, head, state: "would merge", since: "20261128T095800Z" }] },
    });
    s.put("HGL_STATE", "train.alpha", train(7));
    s.put("HGL_STATE", "train.beta", train(8));
    s.setContext({ githubRepos: ["alpha", "beta"] });
    s.flush();
    expect(s.rows("scheduled").map((r) => r.repo).sort()).toEqual(["alpha", "beta"]);
    // The watch starts again and delivers only beta: alpha's train went.
    const trainBeta = s.rows("scheduled").find((r) => r.repo === "beta");
    expect(trainBeta).toBeDefined();
    s.resync({ bucket: "HGL_STATE", key: "train.*" });
    s.put("HGL_STATE", "train.beta", train(8));
    s.synced({ bucket: "HGL_STATE", key: "train.*" });
    s.flush();
    expect(s.rows("scheduled").map((r) => r.repo)).toEqual(["beta"]);
  });

  it("resynchronises one key of HGL_STATE without touching the others", () => {
    const { s } = store();
    s.put("HGL_STATE", "mode", "drain");
    s.put("HGL_STATE", "hold", "landing");
    s.flush();
    // `hold`'s watch starts again and delivers nothing: `hold` went; `mode` stays.
    s.resync({ bucket: "HGL_STATE", key: "hold" });
    s.synced({ bucket: "HGL_STATE", key: "hold" });
    s.flush();
    const fleet = Object.fromEntries(s.rows("fleet").map((r) => [r.id, r.value]));
    expect(fleet).toMatchObject({ mode: "drain", hold: "none" });
  });

  it("watches HGL_STATE key by key, the keys the hub's viewer may read", async () => {
    const { SOURCES, STATE_KEYS } = await import("./tables");
    expect(SOURCES.filter((x) => x.bucket === "HGL_STATE").map((x) => x.key)).toEqual([...STATE_KEYS]);
    expect(SOURCES.filter((x) => x.bucket !== "HGL_STATE").every((x) => x.key === undefined)).toBe(true);
  });

  it("shows what each seat does now, and links as repo #N without titles", () => {
    const { s } = store();
    const turn = { task: { repo: "alpha", issue: 7 }, started_at: "20261128T094000Z" };
    s.put("HGL_HOSTS", "lab1", JSON.stringify({
      host: "lab1",
      seats: [
        { seat: "w1", role: "implementor", runtime: "claude", profile: "example", family: "vendor", model: "m", effort: "high", turn },
        { seat: "w2", role: "implementor", runtime: "codex", family: "gpt", model: "g" },
        { seat: "r1", role: "reviewer", runtime: "codex", family: "gpt", model: "g", turn: { started_at: "20261128T095900Z" } },
      ],
      memcap_gb: 64, work_root_free_gb: 500, updated_at: "x",
    }));
    s.put("HGL_STATE", "tasks",
      "alpha\t7\tsendback\tcontroller\tw1\t20261128T093000Z\nalpha\t8\tlanded\tcontroller\tall\t20261128T090000Z\n" +
      tree("w1", 7, false, "sendback\tcontroller\tw1\t20261128T093000Z") +
      // Handed off from w1 to w2: each tree its own seat's note.
      tree("w1", 8, false, "blocked\tw1\tcontroller\t20261128T080000Z") +
      tree("w2", 8, false, "landed\tcontroller\tall\t20261128T090000Z") +
      tree("r1", 7, true, "review\tcontroller\tr1\t20261128T091000Z") +
      // A retained review tree of a landed task, and a task whose notes aged out.
      tree("r1", 8, true, "landed\tcontroller\tall\t20261128T090000Z") +
      tree("w2", 9));
    s.put("HGL_STATE", "prs", "# read 20261128T095500Z\nalpha\t12\t2222\topen\tfindings\t1\tfail\tx\n# pr\talpha\t12\t2\t3\n# taskpr\talpha\t7\t12\n");
    s.put("HGL_STATE", "landed.log", "20261127T040000Z alpha #5 0123abcd\n");
    s.put("HGL_STATE", "backlog", "# read 20261128T094500Z\n# priority beta\nalpha\t9\tcodex\t20261101T000000Z\tNine\nalpha\t7\tcodex\t20261101T000000Z\tNine\n");
    s.setContext({ forgeLinks: LINKS, githubRepos: ["alpha", "beta"] });
    s.flush();
    expect(s.rows("hosts").find((r) => r.seat === "w1")?.runtime).toBe("claude@example");
    expect(s.rows("hosts").map((r) => [r.seat, r.doing, r.doing_url, r.since])).toEqual([
      ["w1", "alpha #7", "https://forge.example/o/alpha/issues/7", "20261128T094000Z"],
      ["w2", "waiting: turn", "https://forge.example/o/alpha/issues/9", null],
      ["r1", "inbox: notes outside a task", null, "20261128T095900Z"],
    ]);
    expect(s.rows("hosts").map((r) => [r.doing_pr, r.doing_pr_url])).toEqual([
      ["PR #12", "https://forge.example/o/alpha/issues/12"], [null, null], [null, null],
    ]);
    expect(s.rows("hosts").map((r) => r.effort)).toEqual(["high", null, null]);
    const tasks = Object.fromEntries(s.rows("tasks").map((r) => [r.id, [r.task, r.stage, r.turn]]));
    expect(tasks).toEqual({
      "lab1.w1.alpha-7": ["alpha #7", "sent back", "running"],
      "lab1.w1.alpha-8": ["alpha #8", "blocked", "idle"],
      "lab1.w2.alpha-8": ["alpha #8", "done", "idle"],
      // The reviewer's turn is in its inbox, not in the review tree.
      "lab1.r1.alpha-7-review": ["alpha #7", "in review", "idle"],
      "lab1.r1.alpha-8-review": ["alpha #8", "done", "idle"],
      "lab1.w2.alpha-9": ["alpha #9", "in progress", "idle"],
    });
    expect(s.rows("tasks").find((r) => r.id === "lab1.w1.alpha-7")).toMatchObject({
      task: "alpha #7", task_url: "https://forge.example/o/alpha/issues/7",
      task_pr: "PR #12", task_pr_url: "https://forge.example/o/alpha/issues/12",
    });
    expect(s.rows("tasks").find((r) => r.id === "lab1.w2.alpha-9")).toMatchObject({ task_pr: null, task_pr_url: null });
    // The queue's title (as on main) reaches no other table.
    for (const t of ["hosts", "tasks", "prs", "landings"]) expect(JSON.stringify(s.rows(t))).not.toContain("Nine");
    expect(s.rows("prs")[0]).toMatchObject({
      pr: "alpha #12", pr_url: "https://forge.example/o/alpha/issues/12", bot: "⚠ findings", checks: "✗ 2 of 3", head: "2222",
    });
    expect(s.rows("landings")[0]).toMatchObject({
      pr: "alpha #5", pr_url: "https://forge.example/o/alpha/issues/5",
      merge: "0123abcd", merge_url: "https://forge.example/o/alpha/commit/0123abcd",
    });
    expect(s.rows("queue")[0]).toMatchObject({ issue: "alpha #9", issue_url: "https://forge.example/o/alpha/issues/9", class: "ready", title: "Nine" });
    expect(s.getMeta().notes.queue.prefix).toContain("Within each class, beta comes first, followed by the other repositories. Ties go to the oldest issue.");
    expect(s.openByRepo().size).toBe(0);
    expect(s.forgeLinks()).toEqual(LINKS);
  });

  it("derives every table with unique ids", () => {
    const { s } = store();
    s.put("HGL_HOSTS", "lab1", JSON.stringify({ host: "lab1", seats: [{ seat: "w1", role: "implementor", runtime: "claude", family: "claude", model: "m" }], memcap_gb: 64, work_root_free_gb: 500, updated_at: "x" }));
    s.put("HGL_HOSTS", "builder.lab1", JSON.stringify({ label: "lab1", platform: "linux", arch: "x86_64", executor: "local", reachable: true, state: "idle", slots: 2, busy: 0, toolchains: { cargo: "1.98" }, updated_at: "20261128T090000Z" }));
    s.put("HGL_BUILD", "run.20261128-050000-3fa9c1", JSON.stringify({ id: "20261128-050000-3fa9c1", repo: "alpha", head: "8a5c3d264c2e", host: "lab1", reoffered_from: "lab2", platform: "linux", status: "pass", started_at: "20261128T050000Z", wall_ms: 75000, errors_total: 0, tests: { passed: 120, failed: 0 } }));
    s.put("HGL_BUILD", "recipe.alpha", "not a run");
    s.put("HGL_USAGE", "claude.0123456789ab", JSON.stringify({ runtime: "claude", account: "0123456789ab", host: "lab1", observed_at: "20261128T090000Z", buckets: [{ scope: "all", window: "week", used_pct: 41.25 }, { scope: "all", window: "5h", used_pct: 60, resets_at: "20261128T110000Z" }, { scope: "fable", window: "5h", used_pct: 100, resets_at: "20261128T093000Z" }], limit_reached: "fable" }));
    s.put("HGL_USAGE", "label.0123456789ab", JSON.stringify({ label: "team", set_at: "x" }));
    s.put("HGL_METRICS", "alpha.20261127", JSON.stringify({ repo: "alpha", date: "20261127", open: 10, opened: 1, closed: 3 }));
    s.put("HGL_STATE", "landed.log", "20261127T040000Z alpha #5 0123abcd\n20261127T040000Z alpha #5 0123abcd Bluebird /home/x\nbroken Bluebird\n");
    s.put("HGL_STATE", "hold", "20261128T120000Z gh allowance\n");
    s.setContext({ openQuestions: { p1: 1, p2: 0, p3: 2 }, githubRepos: ["alpha"] });
    s.flush();
    expect(s.rows("hosts").map((r) => r.id)).toEqual(["lab1/w1"]);
    expect(s.rows("builders")[0]).toMatchObject({ id: "builder.lab1", toolchains: "cargo 1.98", reachable: "yes" });
    expect(s.rows("runs")).toHaveLength(1);
    expect(s.rows("runs")[0].placement).toBe("Re-offered from lab2 for free capacity");
    expect(s.rows("usage")[0]).toMatchObject({ id: "claude.0123456789ab/all/week", login: "team", used_pct: 41.3, level: "unknown" });
    // 5h window resetting at 11:00, observed at 09:00: 3h in, 60% used, 100% right at the reset.
    expect(s.rows("usage")[1]).toMatchObject({ level: "watch", severity: "warn", projected: 100, limit: "fable" });
    // Full, but its window reset at 09:30: neither "limit reached" nor at risk now.
    expect(s.rows("usage")[2]).toMatchObject({ level: "reset", severity: "reset", limit: null, used_pct: 100 });
    expect(s.rows("usage")[0]).toMatchObject({ severity: "none" });
    // The detail and the row id hold the four fields only; a malformed line is no row.
    expect(JSON.stringify(s.rows("landings"))).not.toContain("Bluebird");
    expect(s.rows("landings")).toHaveLength(2);
    expect(s.rows("burndown")[0]).toMatchObject({ day: "2026-11-27", net: -2 });
    expect(s.rows("landings").map((r) => [r.id, r.when, r.order])).toEqual([
      ["20261127T040000Z alpha #5 0123abcd", "20261127T040000Z", 1],
      ["20261127T040000Z alpha #5 0123abcd (2)", "20261127T040000Z", 0],
    ]);
    // Fifty newer malformed lines never displace a valid landing (#232).
    const bad = ["..", ".", "gamma"].flatMap((r) => Array.from({ length: 50 }, (_, i) => `20261128T0100${String(i).padStart(2, "0")}Z ${r} #5 0123abcd\n`));
    s.put("HGL_STATE", "landed.log", "20261127T040000Z alpha #5 0123abcd\n" + bad.join("") + "20261128T010000Z alpha #0 0123abcd\n".repeat(50) + "20260231T010000Z alpha #6 0123abcd\n".repeat(50));
    s.flush();
    expect(s.rows("landings").map((r) => r.id)).toEqual(["20261127T040000Z alpha #5 0123abcd"]);
    s.put("HGL_STATE", "landed.log", "20261127T040000Z alpha #5 0123abcd\n20261127T040000Z alpha #5 0123abcd Bluebird /home/x\nbroken Bluebird\n");
    s.flush();
    expect(Object.fromEntries(s.rows("fleet").map((r) => [r.id, r.value]))).toEqual({
      mode: "normal",
      hold: "20261128T120000Z gh allowance",
      stale: "0",
      p1: "1",
      p2: "0",
      p3: "2",
    });
    for (const t of TABLES) {
      const ids = s.rows(t.id).map((r) => r.id);
      expect(new Set(ids).size, t.id).toBe(ids.length);
    }
  });
});

describe("timestamps", () => {
  it("shows relative grid times with local and UTC values on hover", async () => {
    const { columnDefs } = await import("./Grid");
    const table = TABLES.find((t) => t.id === "landings")!;
    const stamp = columnDefs(table, [], "Asia/Dubai").find((c) => c.field === "when")!;
    const format = stamp.valueFormatter;
    if (typeof format !== "function") throw new Error("missing stamp formatter");
    const tooltip = stamp.tooltipValueGetter!;
    const cell = { value: "20261128T095950Z" };
    const clock = vi.spyOn(Date, "now").mockReturnValue(NOW);
    try {
      expect(format(cell as Parameters<typeof format>[0])).toBe("just now");
      clock.mockReturnValue(NOW + 60_000);
      expect(format(cell as Parameters<typeof format>[0])).toBe("1m ago");
      expect(tooltip(cell as Parameters<typeof tooltip>[0])).toBe("2026-11-28 13:59 +04:00 (2026-11-28T09:59:50.000Z)");
    } finally {
      clock.mockRestore();
    }
  });

  it("sort to the second, and a tie by the log's order", async () => {
    const { byStamp } = await import("./Grid");
    // Two landings in one minute: the later second is the newer.
    expect(byStamp("20261128T101005Z", "20261128T101050Z")).toBeLessThan(0);
    // The same second: the later line in landed.log is the newer.
    expect(byStamp("20261128T101005Z", "20261128T101005Z", { id: "a", order: 3 }, { id: "b", order: 4 })).toBeLessThan(0);
    expect(byStamp(null, "20261128T101005Z")).toBeLessThan(0);
  });
});

describe("host records", () => {
  const host = (h: string) => JSON.stringify({ host: h, seats: [], memcap_gb: 1, work_root_free_gb: 1, updated_at: "x" });

  it("shows both bridge processes while seats move on one host", () => {
    const { s } = store();
    s.put("HGL_HOSTS", "bridge.lab1.a", JSON.stringify({
      host: "lab1", bridge: { pid: 12, upgrading: true }, seats: [{ seat: "w1", turn: {} }],
    }));
    s.put("HGL_HOSTS", "bridge.lab1.b", JSON.stringify({
      host: "lab1", bridge: { pid: 34, upgrading: false }, seats: [{ seat: "r1" }],
    }));
    s.flush();
    expect(s.rows("hosts").map((r) => [r.seat, r.bridge, r.handover])).toEqual([
      ["w1", 12, "Upgrading: 1 turns left"], ["r1", 34, null],
    ]);
  });

  it("uses the latest heartbeat for a seat and clears a dead bridge's running turn", () => {
    const { s } = store();
    s.put("HGL_STATE", "tasks", tree("w1", 7));
    s.put("HGL_HOSTS", "bridge.lab1.z", JSON.stringify({
      host: "lab1", bridge: { pid: 12 },
      seats: [{ seat: "w1", turn: { task: { repo: "alpha", issue: 7 } } }],
    }), NOW, false, 10);
    s.flush();
    expect(s.rows("tasks")[0].turn).toBe("running");
    s.put("HGL_HOSTS", "bridge.lab1.a", JSON.stringify({
      host: "lab1", bridge: { pid: 34 }, seats: [{ seat: "w1" }],
    }), NOW, false, 11);
    s.flush();
    expect(s.rows("hosts").map((r) => [r.id, r.bridge, r.doing])).toEqual([["lab1/w1", 34, "waiting: turn"]]);
    expect(s.rows("tasks")[0].turn).not.toBe("running");
  });

  it("go when their heartbeat lapses, though expiry sends no delete", () => {
    let now = NOW;
    const s = new Store({ staleAfterMs: 86_400_000, hostsTtlMs: 120_000 }, () => now, 1);
    s.put("HGL_HOSTS", "lab1", host("lab1"), NOW - 10_000);
    s.put("HGL_HOSTS", "lab2", host("lab2"), NOW - 200_000);
    s.flush();
    expect(s.rows("hosts").map((r) => r.id)).toEqual(["lab1"]);
    now = NOW + 115_000; // lab1's last heartbeat is now 125 s old
    s.flush();
    expect(s.rows("hosts")).toEqual([]);
    s.put("HGL_HOSTS", "lab1", host("lab1"), now, true); // a heartbeat
    s.flush();
    expect(s.rows("hosts").map((r) => r.id)).toEqual(["lab1"]);
  });

  it("are aged on the hub's clock, not the page's", () => {
    // The page's clock is 300 s ahead of the hub's: a live write shows it.
    const s = new Store({ staleAfterMs: 86_400_000, hostsTtlMs: 120_000 }, () => NOW, 1);
    s.put("HGL_HOSTS", "lab1", host("lab1"), NOW - 300_000 - 10_000);
    s.put("HGL_STATE", "mode", "normal", NOW - 300_000, true);
    s.flush();
    expect(s.rows("hosts").map((r) => r.id)).toEqual(["lab1"]);
  });
});

describe("builders and seat waiting telemetry", () => {
  it("shows an expected restart during the outage and the boot after recovery", () => {
    const { s } = store();
    const lane = { label: "win1", state: "draining", updated_at: "20261128T095900Z" };
    s.put("HGL_HOSTS", "builder.win1", JSON.stringify({
      ...lane, reachable: false, reason: "ssh timeout",
      restart_window: { starts_at: "2026-11-28T09:58:00Z", ends_at: "2026-11-28T10:28:00Z" },
    }));
    s.flush();
    expect(s.rows("builders")[0]).toMatchObject({ state: "expected restart", reachable: "no" });
    s.put("HGL_HOSTS", "builder.win1", JSON.stringify({
      ...lane, reachable: true, state: "active",
      remote_boot: { at: "2026-11-28T09:59:00Z", previous_at: "2026-11-27T02:04:00Z" },
    }));
    s.flush();
    expect(s.rows("builders")[0]).toMatchObject({
      state: "active", remote_boot: "2026-11-28T09:59:00Z", remote_reboot: true,
    });
  });

  it("pauses foreground work on a sleeping bridge without a builder lane", () => {
    const { s } = store();
    s.put("HGL_STATE", "power", JSON.stringify([{ bridge: { host: "lab1", power: { state: "sleeping" } } }]));
    const run = { id: "job", repo: "alpha", host: "lab1", platform: "linux", status: "running" };
    s.put("HGL_BUILD", "run.job", JSON.stringify(run), NOW, false, 7);
    s.flush();
    expect(s.rows("builders")).toEqual([]);
    expect(s.rows("runs")[0].status).toBe("paused");
    s.put("HGL_BUILD", "run.job", JSON.stringify({ ...run, builder_job: true }), NOW, true, 8);
    s.flush();
    expect(s.rows("runs")[0].status).toBe("running");
  });

  const job = {
    id: "job", repo: "alpha", host: "lab1", platform: "linux", head: "abcd", base: "main",
    builder_job: true, started_at: "20261127T095500Z",
  };
  const expired = {
    ...job, status: "stale", revision: 11, issue: null, pr: 42, title: null,
    requester: null, current_step: "test", step_index: 1, total_steps: 2,
  };
  const snapshot = { builders: [], queued: [], stale_runs: [expired] };
  const progressSnapshot = (revision: number, current_step: string, sleeping = false) => ({
    queued: [], builders: [{
      label: "lab1", platform: "linux", arch: "x86_64", executor: "local", proxy: null,
      state: "active", advertised_state: "active", reachable: true, power: sleeping ? "sleeping" : "awake", reason: null,
      busy: 1, slots: 1, queue_depth: 0, free_gb: null, toolchains: {}, updated_at: job.started_at,
      running: [{ ...expired, revision, current_step, status: sleeping ? "paused" : "running" }],
    }],
  });

  function withTrain() {
    const { s } = store();
    s.put("HGL_STATE", "prs", `# car\t${JSON.stringify({
      repo: "alpha", pr: 42, position: 1, car: true, head: "abcd", base: "main", state: "waiting for build", since: job.started_at,
      builds: [{ platform: "linux", state: "building", builder: "lab1", job: "job" }],
    })}\n`);
    return s;
  }

  function expectJob(s: Store, status: "stale" | "running" | "paused") {
    s.flush();
    const state = { stale: "build stale", running: "building", paused: "build paused" }[status];
    expect(s.rows("builders")[0].running).toMatchObject(status === "stale" ? [] : [{ id: job.id, status }]);
    expect(s.rows("runs")[0].status).toBe(status);
    expect(s.rows("scheduled")[0].state).toBe(`${state} on linux`);
  }

  function powerFixture(kind: string) {
    const s = withTrain();
    const updated_at = "20261128T085812Z";
    const lane = kind === "builder";
    const run = { ...job, builder_job: lane, status: "running" };
    s.put("HGL_BUILD", "run.job", JSON.stringify(run), NOW, false, 12);
    const key = lane ? `builder.${job.host}` : job.host;
    const member = (state: string) => ({ updated_at, power: { state }, ...(lane ? { label: job.host } : { host: job.host }) });
    const hosts = (state: string | null, revision: number, live = true) =>
      s.put("HGL_HOSTS", key, state === null ? null : JSON.stringify(member(state)), NOW, live, revision);
    const durable = (state: string | null, revision: number, power_observation?: PowerObservation, other = "awake", live = true) => {
      s.put("HGL_STATE", "power", JSON.stringify([
        ...(state === null ? [] : [{ [kind]: { ...member(state), power_observation } }]),
        { builder: { label: "other", power: { state: other } } },
      ]), NOW, live, revision);
    };
    const capture = (power: string, power_observation?: PowerObservation): { buildersSnapshot: BuildersSnapshot } => {
      const builder = progressSnapshot(12, "test").builders[0];
      builder.updated_at = updated_at;
      builder.power = lane ? power : "awake";
      builder.running[0].builder_job = lane;
      builder.running[0].status = power === "awake" ? "running" : "paused";
      return { buildersSnapshot: {
        queued: [], builders: [{ ...builder, power_observation: lane ? power_observation : undefined }],
        bridge_power: lane ? {} : { lab1: { host: job.host, power, updated_at, power_observation } },
      } };
    };
    const check = (power: string) => {
      expectJob(s, power === "awake" ? "running" : "paused");
      expect(s.rows(lane ? "builders" : "hosts")[0].power).toBe(power);
    };
    return { s, hosts, durable, capture, check, key, member };
  }

  const reservation = (revision: number, effective_at = 1000): PowerObservation => ({ source: "power", revision, effective_at });

  it.each([
    ["hosts", "active", "active", "draining"],
    ["hosts", "retired", "retired", "active"],
    ["hosts", "active", "draining", "active"],
    ["power", "active", "retired", "active"],
  ] as const)("keeps the %s watch in state %s advertised as %s over an older %s row", (source, state, advertised, older) => {
    const { s, capture, key, member, check } = powerFixture("builder");
    const request = s.beginBuildersRequest();
    const updated_at = "20261128T095002Z";
    const live = { ...member("awake"), state, updated_at, reachable: true, busy: 1, slots: 2 };
    if (source === "hosts") s.put("HGL_HOSTS", key, JSON.stringify(live), NOW, true, 12);
    else s.put("HGL_STATE", "power", JSON.stringify([{ builder: { ...live, power_observation: reservation(12) } }]), NOW, true, 13);
    const { buildersSnapshot } = capture("awake", source === "hosts" ? { source, revision: 12 } : reservation(12));
    const matching = buildersSnapshot.builders[0];
    matching.updated_at = updated_at;
    matching.state = matching.advertised_state = advertised;
    buildersSnapshot.builders.push({
      ...matching, updated_at: "20261128T095001Z",
      power_observation: source === "hosts" ? reservation(7) : { source: "hosts", revision: 7 },
      state: older, advertised_state: older, running: [],
      restart_window: older === "draining" ? { starts_at: "2026-11-28T09:58:00Z", ends_at: "2026-11-28T10:28:00Z" } : undefined,
    });
    s.setContext({ buildersSnapshot }, request);
    check("awake");
    expect(s.rows("builders")[0]).toMatchObject({ state: advertised, updated: updated_at, busy_slots: "1/2" });
  });

  it.each(["hosts", "power"] as const)("keeps the other HTTP bridge source after removing %s", primary => {
    const { s, capture, hosts, durable, key } = powerFixture("bridge");
    const direct = { source: "hosts", revision: 12 } as const;
    const { buildersSnapshot } = capture("awake", primary === "hosts" ? direct : reservation(12));
    const bridge = buildersSnapshot.bridge_power![key];
    bridge.alternate = {
      ...bridge, power: "sleeping", updated_at: "20261128T085811Z",
      power_observation: primary === "hosts" ? reservation(12) : direct,
    };
    s.setContext({ buildersSnapshot });
    expectJob(s, "running");
    hosts("awake", 10, false);
    durable("awake", 21, reservation(10), "awake", false);
    expectJob(s, "running");
    // Each removal fences only its own source, even with no watched row left.
    if (primary === "hosts") hosts(null, 13);
    else durable(null, 22);
    expectJob(s, "paused");
    if (primary === "hosts") durable(null, 22);
    else hosts(null, 13);
    expectJob(s, "running");
  });

  it.each(["power", "hosts"] as const)("resolves %s revisions across feeds before comparing lane heartbeats", source => {
    const { s, capture, member, key, check } = powerFixture("builder");
    const observed = (revision: number): PowerObservation => source === "power" ? reservation(revision) : { source, revision };
    const { buildersSnapshot } = capture("awake", observed(12));
    const other = capture("awake", source === "power" ? { source: "hosts", revision: 7 } : reservation(7)).buildersSnapshot.builders[0];
    buildersSnapshot.builders[0].updated_at = "20261128T095001Z";
    other.updated_at = "20261128T095002Z";
    other.running = buildersSnapshot.builders[0].running.splice(0);
    buildersSnapshot.builders.push(other);
    s.setContext({ buildersSnapshot });
    check("awake");

    const watch = (revision: number, live: boolean) => {
      const sleep = { ...member("sleeping"), updated_at: "20261128T095003Z" };
      if (source === "power") {
        s.put("HGL_STATE", "power", JSON.stringify([{ builder: { ...sleep, power_observation: observed(revision) } }]), NOW, live, revision + 10);
      } else s.put("HGL_HOSTS", key, JSON.stringify(sleep), NOW, live, revision);
    };
    watch(10, false);
    check("awake");
    expect(s.rows("builders")[0].updated).toBe(other.updated_at);
    watch(13, true);
    check("sleeping");
    const refresh = (revision: number) => s.setContext({ buildersSnapshot: {
      ...buildersSnapshot, builders: [{ ...buildersSnapshot.builders[0], power_observation: observed(revision) }, other],
    } });
    // Aggregate 23 covers 20. A wake at 14 would already have been
    // included in that scan, even though the sleeping member is only r13.
    refresh(14);
    check(source === "power" ? "sleeping" : "awake");
    refresh(24);
    check("awake");
    expect(s.rows("builders")[0].updated).toBe(other.updated_at);
  });

  it.each([true, false])("keeps both HTTP sources eligible until fenced (direct first: %s)", directFirst => {
    const { s, hosts, capture, durable, check } = powerFixture("builder");
    const { buildersSnapshot } = capture("awake", { source: "hosts", revision: 12 });
    const direct = buildersSnapshot.builders[0];
    const older = capture("sleeping", reservation(40)).buildersSnapshot.builders[0];
    older.updated_at = "20261128T085811Z";
    older.running = [];
    buildersSnapshot.builders = directFirst ? [direct, older] : [older, direct];
    s.setContext({ buildersSnapshot });
    check("awake");
    hosts(null, 13);
    check("sleeping");
    durable("awake", 43, reservation(42));
    check("awake");
  });

  it.each([
    ["bridge", "sleeping", "power"],
    ["builder", "sleeping", "power"],
    ["builder", "presumed-asleep", "power"],
    ["bridge", "presumed-asleep", "hosts"],
    ["builder", "sleeping", "hosts"],
  ])("orders %s %s and wake against the %s watch at one timestamp and run revision", (kind, sleep, source) => {
    const { s, hosts, durable, capture, check } = powerFixture(kind);
    const watch = (state: string, revision: number) => source === "power"
      ? durable(state, revision, reservation(revision - 1)) : hosts(state, revision);
    const project = (state: string) => s.setContext(capture(state));
    watch("awake", 20);
    project(sleep);
    check(sleep);
    watch("awake", 20); // catch-up replays the old observation
    check(sleep);
    watch(sleep, 21);
    project("awake");
    check("awake");
    watch(sleep, 22);
    check(sleep);
    watch("awake", 23);
    check("awake");
    watch(sleep, 21);
    check("awake");
  });

  describe.each(["bridge", "builder"])("%s source ordering", kind => {
    it.each(["cached", "delayed"])("retires %s sleep covered by a scan that retains an older reservation", timing => {
      const { s, member, capture, check } = powerFixture(kind);
      const older = { [kind]: { ...member("awake"), reachable: true, state: "active", power_observation: reservation(7) } };
      const released = { [kind]: { ...member("sleeping"), power_observation: reservation(12) } };
      const scan = (revision: number, rows: object[]) =>
        s.put("HGL_STATE", "power", JSON.stringify(rows), NOW, true, revision);
      const { buildersSnapshot } = capture("awake", reservation(7));
      const [run] = buildersSnapshot.builders[0].running.splice(0);
      s.setContext({ buildersSnapshot: { ...buildersSnapshot, stale_runs: [{ ...run, status: "stale" }] } });
      expectJob(s, "stale");
      scan(14, [older, released]);
      check("sleeping");
      const request = s.beginBuildersRequest();
      const asleep = capture("sleeping", reservation(12));
      if (kind === "builder") {
        const lane = asleep.buildersSnapshot.builders[0];
        lane.advertised_state = lane.state = "draining";
        asleep.buildersSnapshot.builders.push(buildersSnapshot.builders[0]);
      }
      if (timing === "cached") s.setContext(asleep, request);
      scan(16, [older]);
      if (timing === "delayed") s.setContext(asleep, request);
      expectJob(s, "stale");
      expect(s.rows(kind === "builder" ? "builders" : "hosts")[0].power).toBe("awake");
      if (kind === "builder") expect(s.rows("builders")[0].state).toBe("active");

      // The scan published at 16 could have missed a replacement at 15.
      // Only the following scan can establish its absence.
      s.setContext(capture("sleeping", reservation(15)));
      check("sleeping");
      scan(18, [older]);
      expectJob(s, "stale");
    });

    it.each([["sleeping", "awake"], ["awake", "sleeping"]])("keeps a tied %s reservation through a matching %s watch and refresh", (power, directPower) => {
      const { s, hosts, durable, capture, check, key } = powerFixture(kind);
      const request = s.beginBuildersRequest();
      hosts(directPower, 15);
      const { buildersSnapshot } = capture(power, reservation(12));
      const direct = capture(directPower, { source: "hosts", revision: 15 }).buildersSnapshot;
      if (kind === "builder") buildersSnapshot.builders.push({ ...direct.builders[0], running: [] });
      else buildersSnapshot.bridge_power![key].alternate = direct.bridge_power![key];
      s.setContext({ buildersSnapshot }, request);
      check(power);
      s.setContext({ buildersSnapshot }, s.beginBuildersRequest());
      check(power);
      durable(power, 14, reservation(12));
      hosts(null, 16);
      check(power);
      durable(null, 17);
      expectJob(s, "running");
    });

    it("keeps the direct watch eligible when HTTP supersedes a replayed reservation", () => {
      const { s, member, key, capture, check } = powerFixture(kind);
      s.setContext(capture("awake", reservation(12)));
      s.put("HGL_HOSTS", key, JSON.stringify({ ...member("sleeping"), updated_at: "20261128T085813Z" }), NOW, false, 7);
      check("sleeping");
      s.put("HGL_STATE", "power", JSON.stringify([{ [kind]: {
        ...member("awake"), updated_at: "20261128T085814Z", power_observation: reservation(10),
      } }]), NOW, false, 20);
      check("sleeping");
    });

    it.each([true, false])("selects repeated members before applying power (newest first: %s)", newestFirst => {
      const { s, member, check, capture } = powerFixture(kind);
      if (kind === "bridge") s.setContext(capture("awake"));
      const aggregate = (revision: number, current: object, prior: object) => {
        const rows = newestFirst ? [current, prior] : [prior, current];
        s.put("HGL_STATE", "power", JSON.stringify(rows.map(row => ({ [kind]: row }))), NOW, true, revision);
      };
      aggregate(20, member("awake"), { ...member("sleeping"), updated_at: "20261128T085811Z" });
      check("awake");
      aggregate(22, { ...member("sleeping"), power_observation: reservation(21) },
        { ...member("awake"), power_observation: reservation(19) });
      check("sleeping");
      aggregate(24, { ...member("awake"), power_observation: reservation(23) },
        { ...member("sleeping"), power_observation: reservation(21) });
      check("awake");
    });

    describe.each(["hosts", "power"] as const)("%s reconnect and removal", source => {
      const feed = source === "hosts" ? { bucket: "HGL_HOSTS" as const } : { bucket: "HGL_STATE" as const, key: "power" };
      const observed = (revision: number): PowerObservation => source === "hosts" ? { source, revision } : reservation(revision);
      function fixture() {
        const f = powerFixture(kind);
        const watch = (state: string | null, revision: number, live = true) => {
          if (source === "hosts") f.hosts(state, revision, live);
          else f.durable(state, revision + 10, reservation(revision), "awake", live);
        };
        const reconnect = () => {
          f.s.resync(feed);
          f.s.synced(feed);
        };
        return { ...f, watch, reconnect };
      }

      it("restores the highest PUT after a quiet catch-up without promoting the replay", () => {
        const { s, watch, reconnect, check, capture } = fixture();
        s.setContext(capture("awake", observed(19)));
        watch("sleeping", 20);
        check("sleeping");
        reconnect();
        watch("awake", 19, false);
        watch("sleeping", 20, false);
        check("sleeping");
        s.setContext(capture("awake"));
        reconnect();
        watch("sleeping", 20, false);
        check("awake");
      });

      it.each(["cached", "delayed"])("fences %s HTTP sleep after removal and accepts a newer sample", timing => {
        const { s, watch, reconnect, capture } = fixture();
        const asleep = capture("sleeping", observed(20));
        watch("sleeping", 20);
        if (timing === "cached") {
          s.setContext(asleep);
          expectJob(s, "paused");
        }
        watch(null, 21);
        if (timing === "delayed") s.setContext(asleep);
        expectJob(s, "running");
        reconnect();
        watch("sleeping", 20, false);
        expectJob(s, "running");
        s.setContext(capture("sleeping", observed(32)));
        expectJob(s, "paused");
      });

      it("keeps legacy HTTP sleep on a tied initial replay until a live wake", () => {
        const { s, watch, capture, check } = fixture();
        s.setContext(capture("sleeping"));
        s.resync(feed);
        watch("awake", 20, false);
        s.synced(feed);
        check("sleeping");
        watch("awake", 21);
        check("awake");
      });

      it("treats the pinned client's last initial entry as replay, then accepts a live wake", async () => {
        const { s, key, member, capture, check } = powerFixture(kind);
        s.setContext(capture("sleeping"));
        s.resync(feed);
        const put = (revision: number): Entry => ({
          key: source === "hosts" ? key : "power", operation: "PUT", revision, created: new Date(NOW), isUpdate: true,
          string: () => JSON.stringify(source === "hosts" ? member("awake") :
            [{ [kind]: { ...member("awake"), power_observation: reservation(revision - 1) } }]),
        });
        async function* entries() {
          yield put(20);
          check("sleeping");
          yield put(21);
        }
        await follow(entries(), s, feed, () => false, () => {});
        check("awake");
      });

      it("takes a first write after an empty watch starts as live", async () => {
        const { s, key, member, capture, check } = powerFixture(kind);
        s.setContext(capture("sleeping"));
        s.resync(feed);
        async function* entries(): AsyncGenerator<Entry> {
          yield {
            key: source === "hosts" ? key : "power", operation: "PUT", revision: 21, created: new Date(NOW), isUpdate: true,
            string: () => JSON.stringify(source === "hosts" ? member("awake") : [{ [kind]: member("awake") }]),
          };
        }
        await follow(entries(), s, feed, () => false, () => {}, 20);
        check("awake");
      });

      it("retires cached legacy power on a removal within catch-up", async () => {
        const { s, key, capture, hosts, durable } = powerFixture(kind);
        if (source === "hosts") hosts("sleeping", 19);
        else durable("sleeping", 19, reservation(18));
        s.setContext(capture("sleeping"));
        expectJob(s, "paused");
        s.resync(feed);
        async function* entries(): AsyncGenerator<Entry> {
          if (source === "hosts") {
            yield { key, operation: "PURGE", revision: 20, created: new Date(NOW), isUpdate: false, string: () => "" };
            yield { key: "other", operation: "PUT", revision: 21, created: new Date(NOW), isUpdate: true, string: () => '{"host":"other"}' };
          } else {
            yield { key: "power", operation: "PUT", revision: 20, created: new Date(NOW), isUpdate: true, string: () => "[]" };
          }
        }
        await follow(entries(), s, feed, () => false, () => {});
        expectJob(s, "running");
        s.setContext(capture("sleeping"));
        expectJob(s, "paused");
      });

      it("preserves a live PUT's original order when restored", () => {
        const { s, watch, reconnect, capture, check } = fixture();
        s.setContext(capture("sleeping"));
        watch("awake", 20);
        check("awake");
        reconnect();
        watch("awake", 20, false);
        check("awake");
      });

      it("keeps a delayed older sleep out of the quiet gap before replay", () => {
        const { s, watch, reconnect, capture, check } = fixture();
        const delayed = capture("sleeping", observed(19));
        watch("awake", 20);
        reconnect();
        s.setContext(delayed);
        expectJob(s, "running");
        watch("awake", 20, false);
        check("awake");
      });

      it("accepts a newer source revision on initial replay and reveals expiry on removal", () => {
        const { s, watch, capture, check } = fixture();
        const { buildersSnapshot } = capture("awake", observed(19));
        const [run] = buildersSnapshot.builders[0].running.splice(0);
        s.setContext({ buildersSnapshot: { ...buildersSnapshot, stale_runs: [{ ...run, status: "stale" }] } });
        expectJob(s, "stale");
        watch("sleeping", 20, false);
        check("sleeping");
        s.setContext(capture("sleeping", observed(20)));
        watch(null, 21);
        expectJob(s, "stale");
      });

      it("orders a legacy removal against request start without suppressing a fresh read", () => {
        const { s, watch, capture } = fixture();
        watch("sleeping", 20);
        const before = s.beginBuildersRequest();
        watch(null, 21);
        s.setContext(capture("sleeping"), before);
        expectJob(s, "running");
        s.setContext(capture("sleeping"), s.beginBuildersRequest());
        expectJob(s, "paused");
      });

      it("does not use a removal to order another bucket's HTTP revision", () => {
        const { s, watch, capture } = fixture();
        watch("awake", 20);
        watch(null, 21);
        s.setContext(capture("sleeping", source === "hosts" ? reservation(10) : { source: "hosts", revision: 10 }));
        expectJob(s, "paused");
      });
    });

    it.each(["cached", "delayed"])("keeps a %s reservation created between the scan and publication", timing => {
      const { s, durable, capture } = powerFixture(kind);
      durable("sleeping", 2, reservation(1));
      // The coordinator reads aggregate 2, scans after release 3 and misses
      // the replacement at 4. Its omission is published at 5.
      const fresh = capture("sleeping", reservation(4));
      if (timing === "cached") s.setContext(fresh);
      durable(null, 5);
      if (timing === "delayed") s.setContext(fresh);
      expectJob(s, "paused");
      // A later scan started after publication 5 and can retire revision 4.
      durable(null, 7, undefined, "sleeping");
      expectJob(s, "running");
    });

    it("ignores a delayed pre-wake HTTP observation from either bucket", () => {
      for (const source of ["hosts", "power"] as const) {
        const { s, hosts, durable, capture, check } = powerFixture(kind);
        const beforeWake = capture("sleeping", source === "hosts" ? { source, revision: 20 } : reservation(20));
        if (source === "hosts") hosts("awake", 21);
        else durable("awake", 32, reservation(21));
        s.setContext(beforeWake);
        check("awake");
      }
    });

    it("does not promote unchanged sleep when another member changes", () => {
      const { s, durable, capture, check } = powerFixture(kind);
      durable("sleeping", 30);
      s.setContext(capture("awake"));
      check("awake");
      durable("sleeping", 31, undefined, "sleeping");
      check("awake");
    });

    it("keeps the original observation when remount submits cached HTTP again", () => {
      const { s, hosts, capture, check } = powerFixture(kind);
      const cached = capture("sleeping");
      s.setContext(cached);
      hosts("awake", 21);
      check("awake");
      s.setContext(cached);
      check("awake");
    });

    it("orders legacy HTTP at request start and remembers the request across remounts", () => {
      const { s, hosts, capture, check } = powerFixture(kind);
      const order = s.beginBuildersRequest();
      hosts("awake", 21);
      s.setContext(capture("sleeping"), order);
      check("awake");
      const refresh = s.beginBuildersRequest();
      s.setContext(capture("sleeping"), refresh);
      check("sleeping");
      hosts("awake", 22);
      s.setContext(capture("sleeping"), refresh);
      check("awake");
    });

    it("fences delayed PUTs through purge and empty reconnect", () => {
      const { s, hosts, capture, check } = powerFixture(kind);
      hosts("sleeping", 20);
      hosts(null, 21);
      s.resync({ bucket: "HGL_HOSTS" });
      s.synced({ bucket: "HGL_HOSTS" });
      s.setContext(capture("awake"));
      hosts("sleeping", 20);
      expectJob(s, "running");
      hosts("awake", 22);
      check("awake");
      s.resync({ bucket: "HGL_HOSTS" });
      s.synced({ bucket: "HGL_HOSTS" });
      hosts("sleeping", 20);
      expectJob(s, "running");
    });

    it("orders presumed sleep by its effective time until a new reservation write", () => {
      const { s, durable, capture, check } = powerFixture(kind);
      durable("awake", 30, reservation(20));
      s.setContext(capture("presumed-asleep", reservation(20, 1120)));
      check("presumed-asleep");
      durable("awake", 31, reservation(20), "sleeping");
      check("presumed-asleep");
      durable("presumed-asleep", 32, reservation(20, 1120));
      s.setContext(capture("awake", reservation(20)));
      check("presumed-asleep");
      s.setContext(capture("awake", reservation(33, 1121)));
      check("awake");
    });
  });

  it("uses the builder row's newest power evidence for expiry in every view", () => {
    const s = withTrain();
    const sleep = (updated_at: string) => s.put("HGL_STATE", "power", JSON.stringify([
      { builder: { label: job.host, updated_at, power: { state: "sleeping" } } },
    ]));
    const builder = progressSnapshot(12, "test").builders[0];
    const stale = {
      builders: [{ ...builder, updated_at: "20261128T095501Z", running: [] }],
      queued: [], stale_runs: [{ ...expired, revision: 12 }],
    };
    sleep("20261128T095450Z");
    s.setContext({ buildersSnapshot: stale });
    expectJob(s, "stale");
    expect(s.rows("builders")[0].power).toBe("awake");
    sleep("20261128T095502Z");
    s.setContext({ buildersSnapshot: stale });
    expectJob(s, "paused");
    expect(s.rows("builders")[0].power).toBe("sleeping");
    s.put("HGL_HOSTS", "builder.lab1", JSON.stringify({ label: job.host, updated_at: "20261128T095503Z" }));
    expectJob(s, "stale");
  });

  it("lets a foreground bridge wake supersede an HTTP pause at the same run revision", () => {
    const s = withTrain();
    const live = { ...job, builder_job: false, status: "running" };
    s.put("HGL_BUILD", "run.job", JSON.stringify(live), NOW, false, 12);
    const bridge = (state: string, updated_at: string) => s.put("HGL_STATE", "power", JSON.stringify([
      { bridge: { host: job.host, updated_at, power: { state } } },
    ]));
    const asleep = progressSnapshot(12, "test");
    const builder = asleep.builders[0];
    builder.updated_at = "20261128T095501Z";
    builder.running[0].builder_job = false;
    builder.running[0].status = "paused";
    bridge("sleeping", "20261128T095500Z");
    s.setContext({ buildersSnapshot: asleep });
    expectJob(s, "paused");
    bridge("awake", "20261128T095502Z");
    expectJob(s, "running");
  });

  it("keeps foreground expiry underneath a temporary HTTP sleep while the bridge watch lags", () => {
    const s = withTrain();
    const builder = progressSnapshot(12, "test").builders[0];
    const run = { ...builder.running[0], builder_job: false };
    const stale = { queued: [], builders: [{ ...builder, running: [] }], stale_runs: [{ ...run, status: "stale" }] };
    s.setContext({ buildersSnapshot: stale });
    expectJob(s, "stale");
    s.setContext({ buildersSnapshot: { queued: [], builders: [{ ...builder, running: [{ ...run, status: "paused" }] }] } });
    expectJob(s, "paused");
    s.setContext({ buildersSnapshot: stale });
    expectJob(s, "stale");
  });

  it("orders bridge power independently of the lane heartbeat and the run revision", () => {
    const s = withTrain();
    const builder = progressSnapshot(12, "test").builders[0];
    builder.updated_at = "20261128T095510Z";
    const run = { ...builder.running[0], builder_job: false };
    const watch = (state: string, updated_at: string) => s.put("HGL_STATE", "power", JSON.stringify([
      { bridge: { host: job.host, bridge: { id: "a" }, updated_at, power: { state } } },
    ]));
    const project = (power: string, updated_at: string, stale: boolean) => {
      const running = stale ? [] : [{ ...run, status: power === "awake" ? "running" : "paused" }];
      s.setContext({ buildersSnapshot: {
        queued: [], builders: [{ ...builder, running }],
        stale_runs: stale ? [{ ...run, status: "stale" }] : [],
        bridge_power: { "bridge.lab1.a": { host: job.host, power, updated_at } },
      } });
    };
    watch("awake", "20261128T095500Z");
    project("sleeping", "20261128T095501Z", false);
    expectJob(s, "paused");
    watch("awake", "20261128T095502Z");
    expectJob(s, "running");
    watch("sleeping", "20261128T095503Z");
    project("awake", "20261128T095504Z", true);
    expectJob(s, "stale");
    project("sleeping", "20261128T095505Z", false);
    expectJob(s, "paused");
    watch("awake", "20261128T095506Z");
    expectJob(s, "stale");
  });

  it("accepts newer HTTP progress after watch catch-up and ignores an older HTTP replay", () => {
    const { s } = store();
    s.setContext({ buildersSnapshot: snapshot });
    s.put("HGL_BUILD", "run.job", JSON.stringify({
      ...job, status: "running", steps: [{ name: "compile", status: "running" }],
    }), NOW, true, 12);
    s.setContext({ buildersSnapshot: progressSnapshot(13, "link") });
    s.flush();
    expect(s.rows("builders")[0].running).toMatchObject([{ step_text: "link 1/2" }]);
    s.setContext({ buildersSnapshot: progressSnapshot(12, "compile") });
    s.flush();
    expect(s.rows("builders")[0].running).toMatchObject([{ step_text: "link 1/2" }]);
  });

  it("orders the first active HTTP response ahead of older expiry and watch events", () => {
    const { s } = store();
    s.put("HGL_HOSTS", "builder.lab1", JSON.stringify({ label: "lab1", platform: "linux" }));
    s.setContext({ buildersSnapshot: progressSnapshot(12, "link") });
    s.setContext({ buildersSnapshot: snapshot });
    s.put("HGL_BUILD", "run.job", JSON.stringify({ ...job, status: "queued" }), NOW, false, 10);
    s.flush();
    expect(s.rows("runs")[0].status).toBe("running");
    expect(s.rows("builders")[0]).toMatchObject({ running: [{ step_text: "link 1/2" }], queue_depth: 0 });
  });

  it.each(["HTTP", "watch"])("keeps terminal revision through empty catch-up before a late %s value", (source) => {
    const { s } = store();
    s.put("HGL_BUILD", "run.job", JSON.stringify({ ...job, status: "fail" }), NOW, true, 12);
    s.resync({ bucket: "HGL_BUILD" });
    s.synced({ bucket: "HGL_BUILD" });
    if (source === "HTTP") s.setContext({ buildersSnapshot: snapshot });
    else s.put("HGL_BUILD", "run.job", JSON.stringify({ ...job, status: "running" }), NOW, false, 11);
    s.flush();
    expect(s.rows("runs")).toEqual([]);
    s.put("HGL_BUILD", "run.job", JSON.stringify({ ...job, status: "fail" }), NOW, false, 12);
    s.flush();
    expect(s.rows("runs")[0].status).toBe("fail");
  });

  it("prevents an older active snapshot from reviving a purged run", () => {
    const { s } = store();
    s.setContext({ buildersSnapshot: progressSnapshot(12, "link") });
    s.put("HGL_BUILD", "run.job", null, NOW, true, 13);
    s.flush();
    expect(s.rows("builders")[0].running).toEqual([]);
    s.setContext({ buildersSnapshot: progressSnapshot(12, "link") });
    s.flush();
    expect(s.rows("builders")[0].running).toEqual([]);
    expect(s.rows("runs")).toEqual([]);
    s.setContext({ buildersSnapshot: progressSnapshot(14, "retry") });
    s.flush();
    expect(s.rows("builders")[0].running).toMatchObject([{ step_text: "retry 1/2" }]);
    expect(s.rows("runs")[0].status).toBe("running");
  });

  it("drops an HTTP pause on error so the awake watch can show the same run revision", () => {
    const { s } = store();
    const builder = { label: "lab1", platform: "linux" };
    s.put("HGL_HOSTS", "builder.lab1", JSON.stringify({ ...builder, power: { state: "sleeping" } }));
    s.put("HGL_BUILD", "run.job", JSON.stringify({
      ...job, status: "running", wall_ms: 7000, steps: [{ name: "link", status: "running" }],
    }), NOW, false, 12);
    s.setContext({ buildersSnapshot: progressSnapshot(12, "link", true) });
    s.flush();
    expect(s.rows("builders")[0].running).toMatchObject([{ status: "paused" }]);
    expect(s.rows("runs")[0]).toMatchObject({ status: "paused", wall_s: 7 });

    s.setContext({ buildersSnapshot: null });
    s.put("HGL_HOSTS", "builder.lab1", JSON.stringify({ ...builder, power: { state: "awake" } }));
    s.flush();
    expect(s.rows("builders")[0].running).toMatchObject([{ status: "running" }]);
    expect(s.rows("runs")[0]).toMatchObject({ status: "running", wall_s: 7 });
  });

  it.each([
    { result: "error", buildersSnapshot: null },
    { result: "empty refresh", buildersSnapshot: { builders: [], queued: [] } },
  ])("retires HTTP activity after empty watch catch-up and $result", ({ buildersSnapshot }) => {
    const { s } = store();
    s.put("HGL_HOSTS", "builder.lab1", JSON.stringify({ label: "lab1", platform: "linux" }));
    s.setContext({ buildersSnapshot: progressSnapshot(12, "link") });
    s.resync({ bucket: "HGL_BUILD" });
    s.synced({ bucket: "HGL_BUILD" });
    s.setContext({ openQuestions: null });
    s.flush();
    expect(s.rows("runs")[0].status).toBe("running");

    s.setContext({ buildersSnapshot });
    s.flush();
    expect(s.rows("builders")[0].running).toEqual([]);
    expect(s.rows("runs")).toEqual([]);
    s.put("HGL_BUILD", "run.job", JSON.stringify({ ...job, status: "running" }), NOW, false, 11);
    s.flush();
    expect(s.rows("runs")).toEqual([]);
  });

  it("refreshes sleep and wake projections without requiring a new run revision", () => {
    const { s } = store();
    s.setContext({ buildersSnapshot: snapshot });
    s.setContext({ buildersSnapshot: progressSnapshot(12, "link", true) });
    s.flush();
    expect(s.rows("runs")[0].status).toBe("paused");
    s.setContext({ buildersSnapshot: progressSnapshot(12, "link") });
    s.flush();
    expect(s.rows("runs")[0].status).toBe("running");
    expect(s.rows("builders")[0].running).toMatchObject([{ status: "running" }]);
  });

  it("keeps an expired step out of all active views across refresh and watch catch-up", () => {
    const { s } = store();
    s.put("HGL_HOSTS", "builder.lab1", JSON.stringify({ label: "lab1", platform: "linux" }));
    const run = { ...job, status: "running", wall_ms: 7000, steps: [{ name: "test", status: "running" }] };
    const car = (base: string) => `# car\t${JSON.stringify({
      repo: "alpha", pr: 42, position: 1, car: true, head: "abcd", base, state: "waiting for build", since: run.started_at,
      builds: [{ platform: "linux", state: "building", builder: "lab1", job: "job" }],
    })}\n`;
    const expectStale = () => {
      s.flush();
      expect(s.rows("builders")[0]).toMatchObject({ running: [], queue_depth: 0 });
      expect(s.rows("runs")[0].status).toBe("stale");
      expect(s.rows("scheduled")[0].state).toBe("build stale on linux");
    };
    s.put("HGL_STATE", "prs", car("another-base"));
    s.setContext({ buildersSnapshot: snapshot });
    s.flush();
    expect(s.rows("scheduled")[0].state).toBe("building on linux");
    s.put("HGL_STATE", "prs", car("main"));
    expectStale(); // no watch event yet
    s.put("HGL_BUILD", "run.job", JSON.stringify({ ...run, status: "queued" }), NOW, false, 10);
    expectStale();
    s.put("HGL_BUILD", "run.job", JSON.stringify(run), NOW - 300_000, false, 11);
    s.setContext({ buildersSnapshot: null });
    expectStale();
    s.setContext({ buildersSnapshot: { builders: [], queued: [], stale_runs: [] } });
    expectStale(); // the terminal write is still in flight
    expect(s.rows("runs")[0].wall_s).toBe(7);
    s.resync({ bucket: "HGL_BUILD" });
    s.synced({ bucket: "HGL_BUILD" });
    expectStale();

    const fresh = { ...expired, revision: 12, current_step: "next", status: "running" };
    s.setContext({ buildersSnapshot: progressSnapshot(12, "next") });
    s.setContext({ buildersSnapshot: snapshot }); // older HTTP replay
    s.flush();
    expect(s.rows("scheduled")[0].state).toBe("building on linux");
    expect(s.rows("builders")[0].running).toMatchObject([{ step_text: expect.stringContaining("next") }]);
    const progress = { ...run, wall_ms: 9000, steps: [{ name: "next", status: "running" }] };
    s.put("HGL_BUILD", "run.job", JSON.stringify(progress), NOW, true, 12);
    s.resync({ bucket: "HGL_BUILD" });
    s.put("HGL_BUILD", "run.job", JSON.stringify(run), NOW - 300_000, false, 11);
    s.synced({ bucket: "HGL_BUILD" });
    s.setContext({ buildersSnapshot: snapshot });
    s.flush();
    expect(s.rows("builders")[0].running).toMatchObject([{ id: "job", status: "running", step_text: expect.stringContaining("next") }]);
    expect(s.rows("runs")[0]).toMatchObject({ status: "running", wall_s: 9 });
    expect(s.rows("scheduled")[0].state).toBe("building on linux");

    s.setContext({ buildersSnapshot: { ...snapshot, stale_runs: [{ ...fresh, status: "stale" }] } });
    expectStale();
    s.setContext({ buildersSnapshot: { builders: [], queued: [] } });
    expectStale();
    const timeout = { ...run, status: "fail", steps: [{ name: "next", status: "fail", limit: "time" }] };
    s.put("HGL_BUILD", "run.job", JSON.stringify(timeout), NOW, true, 13);
    s.put("HGL_BUILD", "run.job", JSON.stringify(progress), NOW, false, 12);
    s.flush();
    expect(s.rows("builders")[0].running).toEqual([]);
    expect(s.rows("runs")[0].status).toBe("fail");
    expect(s.rows("scheduled")[0].state).toBe("build failed on linux");
  });

  it("projects builders with nested running builds, queue depth and legacy compatibility", () => {
    const { s } = store();
    s.setContext({
      forgeLinks: LINKS,
      buildersSnapshot: {
        builders: [
          {
            label: "linux192",
            platform: "linux",
            arch: "x86_64",
            executor: "local",
            proxy: null,
            state: "active",
            advertised_state: "active",
            reachable: true,
            reason: null,
            power: "awake",
            busy: 1,
            slots: 7,
            queue_depth: 2,
            free_gb: 500,
            toolchains: { cargo: "1.98" },
            updated_at: "20261128T095900Z",
            running: [
              {
                id: "20261128-171823-a2aad9",
                repo: "alpha",
                issue: 23,
                pr: 1389,
                title: null,
                head: "abcdef1234567890",
                base: null,
                host: "linux192",
                platform: "linux",
                status: "running",
                started_at: "20261128T095500Z",
                requester: "w20",
                current_step: "fmt",
                step_index: 1,
                total_steps: 59,
              },
            ],
          },
          {
            label: "mac192",
            platform: "macos",
            arch: "arm64",
            executor: "ssh",
            proxy: "linux192",
            state: "draining",
            advertised_state: "draining",
            reachable: true,
            reason: null,
            power: "awake",
            busy: 0,
            slots: 4,
            queue_depth: 1,
            free_gb: 200,
            toolchains: {},
            updated_at: "20261128T095900Z",
            running: [],
          },
          {
            label: "win1",
            platform: "windows",
            arch: "x86_64",
            executor: "ssh",
            proxy: "linux192",
            state: "unreachable",
            advertised_state: "active",
            reachable: false,
            reason: "ssh timeout",
            power: "awake",
            busy: 0,
            slots: 2,
            queue_depth: 0,
            free_gb: null,
            toolchains: {},
            updated_at: "20261128T095000Z",
            running: [],
          },
        ],
        queued: ["linux192", "linux192", "mac192"].map((host, i) => ({
          id: `20261128-171900-abcde${i}`, host, platform: i === 2 ? "macos" : "linux",
          repo: "alpha", status: "queued", started_at: "20261128T095900Z",
          issue: null, pr: null, title: null, head: null, base: null, requester: null,
          current_step: null, step_index: null, total_steps: null,
        })),
      },
    });
    // Live progress supersedes the snapshot; a later step has already finished.
    s.put("HGL_BUILD", "run.20261128-171823-a2aad9", JSON.stringify({
      v: 1,
      id: "20261128-171823-a2aad9",
      repo: "alpha",
      head: "abcdef1234567890",
      host: "linux192",
      platform: "linux",
      executor: "local",
      requester: "w20",
      status: "running",
      started_at: "20261128T095500Z",
      steps: [
        ...Array.from({ length: 8 }, (_, i) => ({ name: `s${i + 1}`, status: "pass" })),
        { name: "test", status: "running", index: 12 },
        { name: "lint", status: "running" },
        { name: "docs", status: "pass" },
      ],
    }));
    // Legacy running build without issue or total_steps, matched via # car job id.
    s.put("HGL_BUILD", "run.20261128-171900-legacy", JSON.stringify({
      v: 1,
      id: "20261128-171900-legacy",
      repo: "alpha",
      head: "1111222233334444",
      host: "linux192",
      platform: "linux",
      executor: "local",
      requester: "controller",
      status: "running",
      started_at: "20261128T095600Z",
      steps: [{ name: "clippy", status: "running" }],
    }));
    s.put("HGL_STATE", "prs",
      `# car\t${JSON.stringify({ repo: "alpha", pr: 42, position: 1, car: true, head: "1111222233334444", base: "main", state: "waiting for build", since: "20261128T095600Z", builds: [{ platform: "linux", state: "building", builder: "linux192", job: "20261128-171900-legacy" }] })}\n`);
    s.flush();

    const builders = s.rows("builders");
    expect(builders.map((b) => [b.builder, b.state, b.busy_slots, b.queue_depth])).toEqual([
      ["linux192", "active", "1/7", 2],
      ["mac192", "draining", "0/4", 1],
      ["win1", "unreachable", "0/2", 0],
    ]);
    expect(builders[0].running).toEqual([
      {
        id: "20261128-171823-a2aad9",
        short_id: "171823-a2aad9",
        repo: "alpha",
        issue: 23,
        pr: 1389,
        title: null,
        label: "alpha#1389",
        url: "https://forge.example/o/alpha/issues/1389",
        head_short: "abcdef12",
        head_url: "https://forge.example/o/alpha/commit/abcdef1234567890",
        step_text: "test +1 12/59",
        started_at: "20261128T095500Z",
        requester: "w20",
        status: "running",
      },
      {
        id: "20261128-171900-legacy",
        short_id: "171900-legacy",
        repo: "alpha",
        issue: null,
        pr: 42,
        title: null,
        label: "alpha#42",
        url: "https://forge.example/o/alpha/issues/42",
        head_short: "11112222",
        head_url: "https://forge.example/o/alpha/commit/1111222233334444",
        step_text: "clippy #1",
        started_at: "20261128T095600Z",
        requester: "controller",
        status: "running",
      },
    ]);
  });

  it("shows waiting-on states for task-holding seats not in a turn", () => {
    const { s } = store();
    s.setContext({ forgeLinks: LINKS });
    s.put("HGL_HOSTS", "lab1", JSON.stringify({
      host: "lab1",
      memcap_gb: 64,
      work_root_free_gb: 500,
      updated_at: "20261128T095900Z",
      seats: [
        { seat: "w1", role: "implementor", runtime: "agy", family: "gemini", model: "m", turn: { task: { repo: "alpha", issue: 10 }, started_at: "20261128T095500Z" } },
        { seat: "w2", role: "implementor", runtime: "agy", family: "gemini", model: "m" },
        { seat: "w3", role: "implementor", runtime: "agy", family: "gemini", model: "m" },
        { seat: "w4", role: "implementor", runtime: "agy", family: "gemini", model: "m" },
        { seat: "w5", role: "implementor", runtime: "agy", family: "gemini", model: "m" },
        { seat: "w6", role: "implementor", runtime: "agy", family: "gemini", model: "m" },
        { seat: "r13", role: "reviewer", runtime: "kimi", family: "kimi", model: "k" },
      ],
    }));
    s.put("HGL_STATE", "tasks",
      tree("w1", 10, false, "assign\tcontroller\tw1\t20261128T095000Z") +
      tree("w2", 23, false, "assign\tcontroller\tw2\t20261128T095000Z") +
      tree("w3", 30, false, "ready\tw3\tcontroller\t20261128T095100Z") +
      tree("r13", 300, true, "review\tcontroller\tr13\t20261128T095200Z") +
      tree("w5", 50, false, "-\t-\t-\t-") +
      tree("w6", 60, false, "review\tcontroller\tr13\t20261128T095200Z") +
      tree("w4", 40, false, "landed\tcontroller\tall\t20261128T090000Z"));
    s.put("HGL_STATE", "prs", "# taskpr\talpha\t23\t230\n# taskpr\talpha\t30\t300\n# taskpr\talpha\t60\t600\n");
    s.put("HGL_BUILD", "run.20261128-171823-a2aad9", JSON.stringify({
      v: 1,
      id: "20261128-171823-a2aad9",
      repo: "alpha",
      head: "abcdef12",
      host: "linux192",
      platform: "linux",
      executor: "local",
      requester: "w2",
      issue: 23,
      status: "running",
      started_at: "20261128T095500Z",
      steps: [{ name: "test", status: "running" }],
      total_steps: 59,
    }));
    s.put("HGL_BUILD", "run.20261128-171900-bbbbbb", JSON.stringify({
      id: "20261128-171900-bbbbbb", repo: "alpha", issue: 600, base: "main",
      host: "mac", status: "queued", requester: "controller", steps: [],
    }));
    s.flush();

    const bySeat = Object.fromEntries(s.rows("hosts").map((r) => [r.seat, r]));
    expect(bySeat.w1).toMatchObject({ state: "in a turn", doing: "alpha #10" });
    expect(bySeat.w2).toMatchObject({
      state: "waiting",
      doing: "waiting: build 171823-a2aad9 (linux192)",
      doing_url: "https://forge.example/o/alpha/issues/23",
      doing_pr: "PR #230",
    });
    expect(bySeat.w3).toMatchObject({
      state: "waiting",
      doing: "waiting: review r13",
      doing_url: "https://forge.example/o/alpha/issues/30",
      doing_pr: "PR #300",
    });
    expect(bySeat.r13).toMatchObject({ state: "waiting", doing: "waiting: turn" });
    expect(bySeat.w4).toMatchObject({ state: "idle", doing: "idle" });
    expect(bySeat.w5).toMatchObject({ state: "waiting", doing: "waiting: turn" });
    expect(bySeat.w6).toMatchObject({ state: "waiting", doing: "waiting: build 171900-bbbbbb (mac, queued)" });
  });
});
