// Live polling lists (hgl-ai#728 phase 6): decisions and turns poll every 15 s while
// the tab is visible. When new rows arrive and the reader is scrolled down, the list
// holds still and a "new entries" pill offers them; at the top the new rows appear at
// once. The list never jumps.

import { useEffect, useRef, useState, type ReactNode } from "react";

/** How many leading keys of `newestFirst` are newer than `seen`. Keys compare
 *  numerically when both are numbers (a decision ordinal), else as strings (a turn
 *  stamp). Records are immutable and append-only, so an equal newest key means
 *  nothing changed. */
export function newerCount(newestFirst: readonly (string | number)[], seen: string | number | null): number {
  if (seen === null) return 0;
  let n = 0;
  for (const key of newestFirst) {
    const after = typeof key === "number" && typeof seen === "number" ? key > seen : String(key) > String(seen);
    if (!after) break;
    n += 1;
  }
  return n;
}

/** The shown rows and the pill, driven by scroll position. `entries` are newest
 *  first; `keyOf` names each entry newest-first (a turn stamp or a decision
 *  ordinal), defaulting to its `id`. Remount (`key`) on a filter or page change,
 *  and disable on an older page, where new rows never arrive at the top. */
export function LiveList<T>({ entries, children, keyOf, enabled = true }: {
  entries: readonly T[];
  children: (shown: readonly T[]) => ReactNode;
  keyOf?: (entry: T) => string | number;
  enabled?: boolean;
}) {
  const keyRef = useRef(keyOf);
  keyRef.current = keyOf;
  const key = (e: T) =>
    keyRef.current ? keyRef.current(e) : String((e as { id?: string | number }).id ?? "");
  const [shown, setShown] = useState(entries);
  const [pending, setPending] = useState(0);
  const seen = useRef<string | number | null>(null);
  const atTop = useRef(true);
  const sentinel = useRef<HTMLDivElement | null>(null);
  const latest = useRef(entries);
  latest.current = entries;

  const reveal = () => {
    seen.current = latest.current.length ? key(latest.current[0]) : null;
    setPending(0);
    setShown(latest.current);
  };

  // The sentinel sits at the very top of the list: scrolling up to it (or clicking
  // the pill, which scrolls to it) reveals the rows held back.
  useEffect(() => {
    if (!enabled) return;
    const node = sentinel.current;
    if (!node || typeof IntersectionObserver === "undefined") return;
    const io = new IntersectionObserver(([entry]) => {
      atTop.current = entry.isIntersecting;
      if (entry.isIntersecting) reveal();
    });
    io.observe(node);
    return () => io.disconnect();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [enabled]);

  useEffect(() => {
    if (!enabled) {
      setShown(entries);
      return;
    }
    if (!entries.length) {
      setShown(entries);
      return;
    }
    const newest = key(entries[0]);
    if (seen.current === null) {
      seen.current = newest;
      setShown(entries);
      return;
    }
    const n = newerCount(entries.map(key), seen.current);
    if (n === 0) return; // Same newest: nothing changed, keep the rows (and their DOM).
    if (atTop.current) {
      seen.current = newest;
      setShown(entries);
    } else {
      // The count is measured from the last reveal, so it replaces, never adds:
      // two polls bringing 2 then 1 more row show 3, not 5.
      setPending(n);
    }
  }, [entries, enabled]);

  return (
    <>
      <div ref={sentinel} aria-hidden="true" className="sr-only" />
      {pending > 0 ? (
        <p className="new-entries">
          <span className="sr-only" role="status">
            {pending} new {pending === 1 ? "entry" : "entries"}
          </span>
          <button
            type="button"
            className="new-entries-pill"
            onClick={() => sentinel.current?.scrollIntoView({ block: "start" })}
          >
            {pending} new {pending === 1 ? "entry" : "entries"} ↑
          </button>
        </p>
      ) : null}
      {children(shown)}
    </>
  );
}
