import { describe, expect, it } from "vitest";
import { counts, diffLines, hunks, MAX_DIFF_LINES } from "./textdiff";

describe("textdiff", () => {
  it("marks added, removed and unchanged lines", () => {
    const lines = diffLines("one\ntwo\nthree\n", "one\nTWO\nthree\n");
    expect(lines).toEqual([
      { kind: "same", text: "one" },
      { kind: "del", text: "two" },
      { kind: "add", text: "TWO" },
      { kind: "same", text: "three" },
      { kind: "same", text: "" },
    ]);
    expect(counts(lines!)).toEqual({ added: 1, removed: 1 });
  });

  it("keeps a changed line and removes only what changed", () => {
    const lines = diffLines("- a\n- b\n- c", "- a\n- c\n+ d");
    expect(lines?.filter((l) => l.kind === "del").map((l) => l.text)).toEqual(["- b"]);
    expect(lines?.filter((l) => l.kind === "add").map((l) => l.text)).toEqual(["+ d"]);
    expect(diffLines("same", "same")?.every((l) => l.kind === "same")).toBe(true);
  });

  it("groups changes into hunks with context", () => {
    const before = Array.from({ length: 20 }, (_, i) => `line ${i}`).join("\n");
    const after = before.replace("line 2", "LINE 2").replace("line 17", "LINE 17");
    const lines = diffLines(before, after)!;
    const parts = hunks(lines, 1);
    expect(parts.length).toBe(2);
    expect(parts[0].map((l) => l.text)).toEqual(["line 1", "line 2", "LINE 2", "line 3"]);
    expect(parts[1].map((l) => l.text)).toEqual(["line 16", "line 17", "LINE 17", "line 18"]);
    expect(hunks(diffLines("a\nb", "a\nb")!, 2)).toEqual([]);
  });

  it("refuses a diff too large to compute, rather than freezing the page", () => {
    const big = `${"x\n".repeat(MAX_DIFF_LINES)}x`;
    expect(diffLines(big, "small")).toBeNull();
    expect(diffLines("small", big)).toBeNull();
  });
});
