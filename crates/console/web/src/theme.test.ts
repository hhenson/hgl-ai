import { expect, it } from "vitest";
import {
  applyTheme, normalizePreference, readPreference, resolveTheme, THEME_KEY, writePreference,
} from "./theme";

function storage(initial: Record<string, string> = {}) {
  const values = new Map(Object.entries(initial));
  return {
    getItem: (key: string) => values.get(key) ?? null,
    setItem: (key: string, value: string) => void values.set(key, value),
    value: (key: string) => values.get(key),
  };
}

it("keeps Light and Dark, and treats anything else as System", () => {
  expect(normalizePreference("light")).toBe("light");
  expect(normalizePreference("dark")).toBe("dark");
  expect(normalizePreference("system")).toBe("system");
  expect(normalizePreference(null)).toBe("system");
  expect(normalizePreference("sepia")).toBe("system");
});

it("System follows the OS; an explicit choice does not", () => {
  expect(resolveTheme("system", true)).toBe("dark");
  expect(resolveTheme("system", false)).toBe("light");
  expect(resolveTheme("light", true)).toBe("light");
  expect(resolveTheme("dark", false)).toBe("dark");
});

it("reads and writes the preference, falling back when storage is blocked", () => {
  const s = storage();
  expect(readPreference(s)).toBe("system");
  writePreference("dark", s);
  expect(s.value(THEME_KEY)).toBe("dark");
  expect(readPreference(s)).toBe("dark");
  const blocked = {
    getItem: () => { throw new Error("blocked"); },
    setItem: () => { throw new Error("blocked"); },
  };
  expect(readPreference(blocked)).toBe("system");
  expect(() => writePreference("light", blocked)).not.toThrow();
});

it("stamps the resolved theme on the root element", () => {
  const root = { dataset: {} as Record<string, string> };
  applyTheme("dark", root);
  expect(root.dataset.theme).toBe("dark");
  applyTheme("light", root);
  expect(root.dataset.theme).toBe("light");
});
